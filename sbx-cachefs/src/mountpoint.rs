use std::{
	ffi::{OsStr, OsString},
	fs::{self, File, Permissions},
	io::{self, Read, Write},
	os::unix::fs::PermissionsExt,
	path::{Path, PathBuf},
	process::{Child, ChildStdin, ChildStdout, Command, Stdio},
	thread,
	time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use rustix::{
	fs::{
		AtFlags, CWD, FlockOperation, RenameFlags, StatxAttributes, StatxFlags, flock,
		renameat_with, statx,
	},
	io::Errno,
	mount::{MountPropagationFlags, mount_change},
	process::{getegid, geteuid},
	thread::{UnshareFlags, unshare_unsafe},
};
use tracing::warn;

use crate::{
	daemon::fusermount,
	error::{Error, Result},
};

pub const COMMAND: &str = "swap";

const MARKER: &str = ".sbx-cachefs";
const NEXT: &str = "next";
const DONE: [u8; 1] = *b"+";
const NOT_EMPTY: [u8; 1] = *b"-";
const NOTE: &str = "The contents of this directory are in a cache of sbx-cachefs, which is not \
mounted now. Nothing can be written here until it is mounted again, or given up.\n";
const OWNER_WRITE: u32 = 0o200;
const LOCKED: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(5);

pub fn is_mounted(dir: &Path) -> io::Result<bool> {
	let found = statx(CWD, dir, AtFlags::STATX_DONT_SYNC, StatxFlags::empty())?;
	Ok(found.stx_attributes.contains(StatxAttributes::MOUNT_ROOT))
}

pub fn is_marked(dir: &Path) -> bool {
	dir.join(MARKER).symlink_metadata().is_ok()
}

fn set_writable(dir: &File, writable: bool) -> io::Result<()> {
	let mode = dir.metadata()?.permissions().mode();
	let mode = if writable {
		mode | OWNER_WRITE
	} else {
		mode & !OWNER_WRITE
	};
	dir.set_permissions(Permissions::from_mode(mode))
}

fn unlock(dir: &Path) -> io::Result<()> {
	if is_mounted(dir)? {
		return Ok(());
	}
	set_writable(&File::open(dir)?, true)?;
	match fs::remove_file(dir.join(MARKER)) {
		Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
		_ => Ok(()),
	}
}

pub fn give_back(dir: &Path) {
	match unlock(dir) {
		Err(e) if e.kind() != io::ErrorKind::NotFound => {
			warn!("{} may still be read-only: {e}", dir.display());
		}
		_ => {}
	}
}

pub fn clear_dead(dir: &Path) -> Result<()> {
	let served = rustix::fs::statfs(dir);
	if matches!(served, Err(Errno::NOTCONN | Errno::CONNABORTED)) {
		fusermount(&["-u", "-z"], dir)?;
	}
	Ok(())
}

pub fn check_free(dir: &Path) -> Result<()> {
	clear_dead(dir)?;
	let failed = |error| Error::Read {
		dir: dir.to_owned(),
		error,
	};
	if is_mounted(dir).map_err(failed)? {
		return Err(Error::Occupied(dir.to_owned()));
	}
	for entry in fs::read_dir(dir).map_err(failed)? {
		if entry.map_err(failed)?.file_name() != MARKER {
			return Err(Error::NotEmpty(dir.to_owned()));
		}
	}
	Ok(())
}

fn remove_unused(dir: &Path) -> Result<()> {
	if is_marked(dir) {
		unlock(dir)?;
		fs::remove_dir_all(dir)?;
	} else {
		fs::remove_dir(dir)?;
	}
	Ok(())
}

fn remove_stage(stage: &Path) -> Result<()> {
	let next = stage.join(NEXT);
	clear_dead(&next)?;
	match is_mounted(&next) {
		Ok(true) => fusermount(&["-u", "-z"], &next)?,
		Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
		_ => {}
	}
	match remove_unused(&next) {
		Err(Error::Io(e)) if e.kind() == io::ErrorKind::NotFound => {}
		removed => removed?,
	}
	Ok(fs::remove_dir_all(stage)?)
}

fn sweep(parent: &Path, prefix: &OsStr) -> Result<()> {
	for entry in fs::read_dir(parent)? {
		let entry = entry?;
		let name = entry.file_name();
		if !name
			.as_encoded_bytes()
			.starts_with(prefix.as_encoded_bytes())
		{
			continue;
		}
		if let Err(e) = remove_stage(&entry.path()) {
			warn!("{} stays: {e}", entry.path().display());
		}
	}
	Ok(())
}

fn lock(parent: &Path) -> Result<File> {
	let file = File::open(parent)?;
	let started = Instant::now();
	loop {
		match flock(&file, FlockOperation::NonBlockingLockExclusive) {
			Err(Errno::WOULDBLOCK) if started.elapsed() < LOCKED => thread::sleep(POLL),
			Err(e) => return Err(io::Error::from(e).into()),
			Ok(()) => return Ok(file),
		}
	}
}

pub struct Stage {
	dir: PathBuf,
	stage: PathBuf,
	next: PathBuf,
	under: File,
	swapper: Swapper,
	_lock: File,
}

fn staged(stage: &Path, mode: u32) -> io::Result<File> {
	fs::create_dir(stage)?;
	fs::write(stage.join(".gitignore"), "*\n")?;
	let next = stage.join(NEXT);
	fs::create_dir(&next)?;
	let under = File::open(&next)?;
	under.set_permissions(Permissions::from_mode(mode | 0o700))?;
	fs::write(next.join(MARKER), NOTE)?;
	Ok(under)
}

impl Stage {
	pub fn new(dir: &Path) -> Result<Self> {
		let (Some(parent), Some(name)) = (dir.parent(), dir.file_name()) else {
			return Err(Error::Occupied(dir.to_owned()));
		};
		let lock = lock(parent)?;
		let mut name_of = OsString::from(".");
		name_of.push(name);
		name_of.push(".sbx-cachefs-");
		sweep(parent, &name_of)?;
		check_free(dir)?;
		let now = SystemTime::now().duration_since(UNIX_EPOCH)?;
		name_of.push(now.as_nanos().to_string());
		let stage = parent.join(name_of);
		let next = stage.join(NEXT);
		let swapper = Swapper::start(&next, dir)?;
		let mode = dir.metadata()?.permissions().mode();
		let under = staged(&stage, mode).inspect_err(|_| {
			let _ = remove_stage(&stage);
		})?;
		Ok(Self {
			dir: dir.to_owned(),
			stage,
			next,
			under,
			swapper,
			_lock: lock,
		})
	}

	pub fn path(&self) -> &Path {
		&self.next
	}

	pub fn swap(&mut self) -> Result<()> {
		set_writable(&self.under, false)?;
		if !self.swapper.swap()? {
			return Err(Error::NotEmpty(self.dir.clone()));
		}
		self.discard();
		Ok(())
	}

	pub fn discard(&self) {
		if let Err(e) = remove_stage(&self.stage) {
			warn!("{} stays: {e}", self.stage.display());
		}
	}
}

struct Swapper {
	child: Child,
	ask: Option<ChildStdin>,
	answer: ChildStdout,
}

impl Swapper {
	fn start(one: &Path, other: &Path) -> Result<Self> {
		let mut child = Command::new("/proc/self/exe")
			.arg(COMMAND)
			.args([one, other])
			.stdin(Stdio::piped())
			.stdout(Stdio::piped())
			.stderr(Stdio::piped())
			.spawn()?;
		let (ask, answer) = (child.stdin.take(), child.stdout.take());
		let answer = answer.ok_or(Errno::PIPE).map_err(io::Error::from)?;
		let mut started = Self { child, ask, answer };
		started.answered()?;
		Ok(started)
	}

	fn swap(&mut self) -> Result<bool> {
		if let Some(ask) = &mut self.ask {
			ask.write_all(b"\n")?;
		}
		self.answered()
	}

	fn answered(&mut self) -> Result<bool> {
		let mut answer = [0];
		if self.answer.read_exact(&mut answer).is_ok() {
			return Ok(answer == DONE);
		}
		let mut said = String::new();
		if let Some(errors) = &mut self.child.stderr {
			errors.read_to_string(&mut said)?;
		}
		Err(Error::Swap(said.trim().to_owned()))
	}
}

impl Drop for Swapper {
	fn drop(&mut self) {
		drop(self.ask.take());
		let _ = self.child.wait();
	}
}

fn retire(dir: &Path) -> io::Result<()> {
	let mut marked = false;
	for entry in fs::read_dir(dir)? {
		if entry?.file_name() != MARKER {
			return Err(io::ErrorKind::DirectoryNotEmpty.into());
		}
		marked = true;
	}
	if marked {
		fs::remove_file(dir.join(MARKER))?;
	}
	fs::remove_dir(dir)
}

/// The kernel refuses to rename a mountpoint only in a mount namespace that has the mount:
/// https://git.kernel.org/torvalds/c/8ed936b5671bfb33d89bc60bdcc7cf0470ba52fe
pub fn run(one: &Path, other: &Path) -> io::Result<()> {
	let (uid, gid) = (geteuid().as_raw(), getegid().as_raw());
	unsafe { unshare_unsafe(UnshareFlags::NEWUSER | UnshareFlags::NEWNS) }
		.map_err(|e| io::Error::other(format!("a user namespace is needed: {e}")))?;
	fs::write("/proc/self/setgroups", "deny")?;
	fs::write("/proc/self/uid_map", format!("0 {uid} 1"))?;
	fs::write("/proc/self/gid_map", format!("0 {gid} 1"))?;
	mount_change(
		"/",
		MountPropagationFlags::PRIVATE | MountPropagationFlags::REC,
	)?;
	let mut out = io::stdout();
	out.write_all(&DONE)?;
	out.flush()?;
	for asked in io::stdin().lock().bytes() {
		asked?;
		renameat_with(CWD, one, CWD, other, RenameFlags::EXCHANGE)?;
		let answer = match retire(one) {
			Ok(()) => DONE,
			Err(e) => {
				renameat_with(CWD, one, CWD, other, RenameFlags::EXCHANGE)?;
				if e.kind() != io::ErrorKind::DirectoryNotEmpty {
					return Err(e);
				}
				NOT_EMPTY
			}
		};
		out.write_all(&answer)?;
		out.flush()?;
	}
	Ok(())
}
