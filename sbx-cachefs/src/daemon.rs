use std::{
	collections::{BTreeMap, HashMap},
	fs::{self, File, Permissions},
	io,
	os::unix::fs::PermissionsExt,
	path::{Path, PathBuf},
	process,
	sync::{
		Arc, Mutex,
		atomic::{AtomicBool, AtomicU64, Ordering},
		mpsc,
	},
	thread,
	time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use fuser::{BackgroundSession, Config, MountOption};
use goodlog_progress::SpanExt;
use rustix::{
	event::{PollFd, PollFlags, poll},
	fs::{AtFlags, CWD, StatxAttributes, StatxFlags, statx},
	io::Errno,
	process::{Resource, Rlimit, getrlimit, setrlimit},
};
use sbx_cache::Cache;
use signal_hook::{
	consts::{SIGINT, SIGTERM},
	iterator::Signals,
};
use tokio::{net::UnixListener, runtime, sync::watch};
use tracing::{Span, error, field::Empty, info, info_span, warn};

use crate::{
	error::{Error, FailedFlushes, Result},
	fs::{CacheFs, Writers},
	protocol::{Collected, LiveMount, Mounted, StoreUsage, Usage, WorkspaceUsage, Written},
	server, write_back,
};

const TICK: Duration = Duration::from_secs(1);
const PAUSE: Duration = Duration::from_secs(5);
const HARD_LIMIT: u64 = 8;
const LOW_DISK: u64 = 20 << 30;
const LOW_LIMIT: u64 = 256 << 20;
const RETRY: Duration = Duration::from_secs(5);
const MAX_RETRY: Duration = Duration::from_secs(300);
const HANDOVER: Duration = Duration::from_secs(60);
const POLL: Duration = Duration::from_millis(20);
const OWNER_WRITE: u32 = 0o200;
const BUSY: Duration = Duration::from_secs(2);

pub struct Options {
	pub upper_limit: u64,
	pub idle: Duration,
	pub threads: usize,
	pub attached: bool,
}

struct Mount {
	id: String,
	dir: PathBuf,
	device: (u32, u32),
	writers: Arc<Writers>,
	session: BackgroundSession,
}

pub struct Daemon {
	state: PathBuf,
	options: Options,
	cache: Cache,
	mounts: Mutex<BTreeMap<String, Mount>>,
	dirs: Mutex<BTreeMap<String, PathBuf>>,
	live: watch::Sender<Vec<LiveMount>>,
	stopping: AtomicBool,
}

pub fn socket(state: &Path) -> PathBuf {
	state.join("socket")
}

fn fusermount(args: &[&str], dir: &Path) -> Result<()> {
	let out = process::Command::new("fusermount3")
		.args(args)
		.arg("--")
		.arg(dir)
		.output()
		.map_err(Error::StartFusermount)?;
	if !out.status.success() {
		let said = String::from_utf8_lossy(&out.stderr);
		return Err(Error::Fusermount(said.trim().to_owned()));
	}
	Ok(())
}

fn find_fusermount() -> Result<()> {
	let mut command = process::Command::new("fusermount3");
	command.arg("-V").output().map_err(Error::StartFusermount)?;
	Ok(())
}

fn device(dir: &Path) -> io::Result<(u32, u32)> {
	let found = statx(CWD, dir, AtFlags::STATX_DONT_SYNC, StatxFlags::empty())?;
	Ok((found.stx_dev_major, found.stx_dev_minor))
}

fn is_mounted(dir: &Path) -> io::Result<bool> {
	let found = statx(CWD, dir, AtFlags::STATX_DONT_SYNC, StatxFlags::empty())?;
	Ok(found.stx_attributes.contains(StatxAttributes::MOUNT_ROOT))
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

fn give_back(dir: &Path) {
	let given = match is_mounted(dir) {
		Ok(true) => Ok(()),
		Ok(false) => File::open(dir).and_then(|dir| set_writable(&dir, true)),
		Err(e) => Err(e),
	};
	match given {
		Err(e) if e.kind() != io::ErrorKind::NotFound => {
			warn!("{} may still be read-only: {e}", dir.display());
		}
		_ => {}
	}
}

fn clear_dead(dir: &Path) -> Result<()> {
	let served = rustix::fs::statfs(dir);
	if matches!(served, Err(Errno::NOTCONN | Errno::CONNABORTED)) {
		fusermount(&["-u", "-z"], dir)?;
	}
	Ok(())
}

fn made(dir: &Path) -> Result<PathBuf> {
	if !dir.is_absolute() {
		return Err(Error::NotAbsolute(dir.to_owned()));
	}
	clear_dead(dir)?;
	let made = fs::create_dir_all(dir).and_then(|()| dir.canonicalize());
	made.map_err(|error| Error::Create {
		dir: dir.to_owned(),
		error,
	})
}

impl Mount {
	fn is_live(&self) -> bool {
		device(&self.dir).is_ok_and(|device| device == self.device)
	}
}

fn unmount(dir: &Path) -> Result<()> {
	let started = Instant::now();
	loop {
		match fusermount(&["-u"], dir) {
			Err(_) if started.elapsed() < BUSY => thread::sleep(BUSY / 20),
			unmounted => return unmounted,
		}
	}
}

fn traced<T>(span: &Span, work: impl FnOnce() -> Result<T>) -> Result<T> {
	let done = span.in_scope(work);
	if let Err(e) = &done {
		span.record("error", format!("{e}"));
	}
	done
}

fn text(path: &Path) -> String {
	path.to_string_lossy().into_owned()
}

fn end(mounted: Mount) {
	thread::spawn(move || {
		if let Err(e) = mounted.session.join() {
			warn!("a mount ended with an error: {e}");
		}
	});
}

impl Daemon {
	fn record(&self, name: &str, dir: Option<&Path>) -> Result<Option<PathBuf>> {
		let mut dirs = self.dirs.lock().unwrap();
		let mut next = dirs.clone();
		let before = match dir {
			Some(dir) => next.insert(name.to_owned(), dir.to_owned()),
			None => next.remove(name),
		};
		let path = self.state.join("mounts.json");
		let new = self.state.join("mounts.json.new");
		fs::write(&new, serde_json::to_vec(&next)?)?;
		fs::rename(new, path)?;
		*dirs = next;
		Ok(before)
	}

	fn forget(&self, name: &str) {
		if let Err(e) = self.record(name, None) {
			warn!("the list of mounts was not updated: {e}");
		}
	}

	fn mountpoint(&self, mounts: &BTreeMap<String, Mount>, dir: &Path) -> Result<()> {
		if dir.starts_with(&self.state) || self.state.starts_with(dir) {
			return Err(Error::Overlaps(dir.to_owned()));
		}
		if let Some((name, m)) = mounts.iter().find(|(_, m)| dir.starts_with(&m.dir)) {
			return Err(Error::AlreadyMounted {
				name: name.to_string(),
				dir: m.dir.clone(),
			});
		}
		clear_dead(dir)?;
		let failed = |error| Error::Read {
			dir: dir.to_owned(),
			error,
		};
		if is_mounted(dir).map_err(failed)? {
			return Err(Error::Occupied(dir.to_owned()));
		}
		let entries = fs::read_dir(dir).map_err(failed)?;
		if entries.into_iter().next().is_some() {
			return Err(Error::NotEmpty(dir.to_owned()));
		}
		Ok(())
	}

	fn mount(&self, name: &str, dir: &Path) -> Result<Mounted> {
		let span = info_span!("mounting", name, dir = %dir.display(), error = Empty);
		traced(&span, || self.try_mount(name, dir))
	}

	fn try_mount(&self, name: &str, dir: &Path) -> Result<Mounted> {
		let mut mounts = self.mounts.lock().unwrap();
		if let Some(m) = mounts.get(name) {
			if m.is_live() {
				return Err(Error::AlreadyMounted {
					name: name.to_string(),
					dir: m.dir.clone(),
				});
			}
			warn!("the mount on {} was detached", m.dir.display());
			if let Some(old) = mounts.remove(name) {
				end(old);
			}
		}
		self.mountpoint(&mounts, dir)?;
		let recorded = self.record(name, Some(dir));
		let before = recorded.map_err(|e| Error::Record(Box::new(e)))?;
		if let Some(before) = before.as_deref().filter(|before| *before != dir) {
			give_back(before);
		}
		let mounted = self.attach(name, dir);
		if mounted.is_err() && before.is_none() {
			self.forget(name);
		}
		mounts.insert(name.to_owned(), mounted?);
		info!("mounted");
		Ok(Mounted {
			name: name.to_owned(),
			dir: Some(text(dir)),
		})
	}

	fn attach(&self, name: &str, dir: &Path) -> Result<Mount> {
		let space = self.cache.workspace(name)?;
		let writers = Arc::new(Writers::default());
		let filesystem = CacheFs::new(space, writers.clone(), self.state.clone());
		let mut config = Config::default();
		config.mount_options = vec![
			MountOption::FSName("sbx-cachefs".into()),
			MountOption::Subtype("sbx-cachefs".into()),
			MountOption::DefaultPermissions,
			MountOption::NoAtime,
		];
		config.n_threads = Some(self.options.threads);
		config.clone_fd = true;
		let failed = |error| Error::Mount {
			dir: dir.to_owned(),
			error,
		};
		find_fusermount()?;
		let under = File::open(dir).map_err(failed)?;
		let before = under.metadata().map_err(failed)?.permissions();
		set_writable(&under, true).map_err(failed)?;
		let placed = fuser::spawn_mount(filesystem, dir, &config)
			.and_then(|session| Ok((device(dir)?, session)))
			.and_then(|placed| set_writable(&under, false).map(|()| placed));
		let (device, session) = match placed {
			Ok(placed) => placed,
			Err(e) => {
				under.set_permissions(before)?;
				return Err(failed(e));
			}
		};
		let since = SystemTime::now().duration_since(UNIX_EPOCH)?;
		Ok(Mount {
			id: since.as_nanos().to_string(),
			dir: dir.to_owned(),
			device,
			writers,
			session,
		})
	}

	pub fn unmount(&self, name: &str, used: bool) -> Result<()> {
		let span = info_span!("unmounting", name, error = Empty);
		traced(&span, || self.try_unmount(name, used))
	}

	fn try_unmount(&self, name: &str, used: bool) -> Result<()> {
		let mut mounts = self.mounts.lock().unwrap();
		let Some(mounted) = mounts.get(name) else {
			let recorded = self.dirs.lock().unwrap().get(name).cloned();
			let dir = recorded.ok_or_else(|| Error::NotMounted(name.to_owned()))?;
			self.forget(name);
			give_back(&dir);
			return Ok(());
		};
		if !mounted.is_live() {
			warn!("the mount on {} was detached", mounted.dir.display());
		} else if used {
			fusermount(&["-u", "-z"], &mounted.dir)?;
		} else {
			unmount(&mounted.dir)?;
		}
		let mounted = mounts.remove(name).unwrap();
		self.forget(name);
		give_back(&mounted.dir);
		drop(mounts);
		end(mounted);
		Ok(())
	}

	fn write_back(&self, name: &str) -> Result<()> {
		let (dir, inodes) = match self.mounts.lock().unwrap().get(name) {
			Some(m) => (m.dir.clone(), m.writers.inodes()),
			None => return Ok(()),
		};
		let mut paths = self.cache.workspace(name)?.paths(&inodes);
		for path in &mut paths {
			*path = dir.join(&*path);
		}
		Ok(write_back::spawn(&paths)?)
	}

	fn flush(&self, name: &str) -> Result<bool> {
		match self.try_flush(name) {
			Err(_) if self.cache.workspace(name).is_err() => Ok(false),
			flushed => flushed,
		}
	}

	pub fn try_flush(&self, name: &str) -> Result<bool> {
		let span = info_span!("flushing", name, unit = "bytes", error = Empty);
		traced(&span, || {
			self.write_back(name)?;
			let bytes = AtomicU64::new(0);
			let flushed = self.cache.flush_with(name, &|moved, total| {
				bytes.store(total, Ordering::Relaxed);
				span.pb_set_length(total);
				span.pb_set_position(moved);
			})?;
			if flushed {
				info!(bytes = bytes.into_inner(), "flushed");
			}
			Ok(flushed)
		})
	}

	pub fn fork(self: &Arc<Self>, parent: &str, name: &str, dir: Option<&Path>) -> Result<Mounted> {
		let span = info_span!("forking", name, from = parent, error = Empty);
		traced(&span, || self.try_fork(parent, name, dir))
	}

	fn try_fork(self: &Arc<Self>, parent: &str, name: &str, dir: Option<&Path>) -> Result<Mounted> {
		let dir = dir.map(made).transpose()?;
		if let Some(dir) = &dir {
			self.mountpoint(&self.mounts.lock().unwrap(), dir)?;
		}
		let dir = dir.as_deref();
		self.write_back(parent)?;
		self.cache.fork(parent, name)?;
		info!("forked");
		let mounted = match dir {
			Some(dir) => self.mount(name, dir),
			None => Ok(Mounted {
				name: name.to_owned(),
				dir: None,
			}),
		};
		if mounted.is_err() {
			self.cache.remove(name)?;
			return mounted;
		}
		let this = self.clone();
		let names = [parent.to_owned(), name.to_owned()];
		thread::spawn(move || {
			for name in names {
				if let Err(e) = this.flush(&name) {
					error!(name, "flush failed: {e}");
				}
			}
		});
		mounted
	}

	pub fn check_running(&self) -> Result<()> {
		if self.stopping.load(Ordering::SeqCst) {
			return Err(Error::Stopping);
		}
		Ok(())
	}

	pub fn create_and_mount(&self, name: &str, dir: &Path) -> Result<Mounted> {
		let dir = &made(dir)?;
		let created = match self.cache.create(name) {
			Ok(_) => true,
			Err(e) if e.kind() == io::ErrorKind::AlreadyExists => false,
			Err(e) => return Err(e.into()),
		};
		let mounted = self.mount(name, dir);
		if mounted.is_err() && created {
			self.cache.remove(name)?;
		}
		mounted
	}

	pub fn remove(&self, name: &str) -> Result<()> {
		match self.unmount(name, true) {
			Ok(()) | Err(Error::NotMounted(_)) => {}
			Err(e) => return Err(e),
		}
		self.cache.remove(name)?;
		Ok(())
	}

	pub fn flush_all(&self) -> Result<bool> {
		let mut flushed = false;
		let mut failed = Vec::new();
		for space in self.cache.workspaces() {
			match self.flush(&space.name) {
				Ok(done) => flushed |= done,
				Err(e) => failed.push((space.name.clone(), e)),
			}
		}
		if !failed.is_empty() {
			return Err(Error::Flush(FailedFlushes(failed)));
		}
		Ok(flushed)
	}

	pub fn collect(&self) -> Result<Collected> {
		let span = info_span!("collecting", error = Empty);
		let r = traced(&span, || {
			let r = self.cache.collect()?;
			info!(
				freed_bytes = r.freed,
				chunks = r.removed_chunks,
				"collected"
			);
			Ok(r)
		})?;
		Ok(Collected {
			removed_chunks: r.removed_chunks as u64,
			removed_packs: r.removed_packs as u64,
			rewritten_packs: r.rewritten_packs as u64,
			freed_bytes: r.freed,
		})
	}

	pub fn usage(&self) -> Usage {
		let mounts = self.mounts.lock().unwrap();
		let live = |name: &str| mounts.get(name).filter(|m| m.is_live());
		let workspaces = self
			.cache
			.workspaces()
			.iter()
			.map(|space| {
				let u = space.usage();
				WorkspaceUsage {
					name: space.name.clone(),
					dir: live(&space.name).map(|m| text(&m.dir)),
					mount: live(&space.name).map(|m| m.id.clone()),
					inodes: u.inodes,
					logical_bytes: u.logical,
					upper_bytes: u.upper,
					pending: space.pending(),
				}
			})
			.collect();
		let s = self.cache.usage();
		Usage {
			pid: process::id().into(),
			workspaces,
			store: StoreUsage {
				chunks: s.chunks as u64,
				packs: s.packs as u64,
				pack_bytes: s.pack_bytes,
			},
			since_start: Written {
				upper_written_bytes: s.object_written,
				upper_write_millis: s.object_write_nanos / 1_000_000,
				log_written_bytes: s.log_written,
				pack_written_bytes: s.pack_written,
			},
		}
	}

	pub fn live(&self) -> watch::Receiver<Vec<LiveMount>> {
		self.live.subscribe()
	}

	fn publish_live(&self) {
		let mounts = self.mounts.lock().unwrap();
		let live: Vec<_> = mounts
			.iter()
			.filter(|(_, m)| m.is_live())
			.map(|(name, m)| LiveMount {
				name: name.clone(),
				dir: text(&m.dir),
				mount: m.id.clone(),
			})
			.collect();
		self.live.send_if_modified(|old| {
			let changed = *old != live;
			*old = live;
			changed
		});
	}

	fn watch_mounts(&self, table: &File) {
		loop {
			match poll(&mut [PollFd::new(table, PollFlags::PRI)], None) {
				Ok(_) => self.publish_live(),
				Err(Errno::INTR) => {}
				Err(e) => {
					error!("mounts are no longer watched: {e}");
					return;
				}
			}
		}
	}

	fn low(&self) -> bool {
		rustix::fs::statvfs(&self.state).is_ok_and(|s| s.f_bavail * s.f_frsize < LOW_DISK)
	}

	fn due(&self, upper: u64, quiet: Duration) -> bool {
		let limit = if self.low() {
			self.options.upper_limit.min(LOW_LIMIT)
		} else {
			self.options.upper_limit
		};
		quiet >= self.options.idle
			|| upper >= limit && quiet >= PAUSE
			|| upper >= limit.saturating_mul(HARD_LIMIT)
	}

	fn watch_uppers(&self) {
		let mut watched: HashMap<String, Watched> = HashMap::new();
		loop {
			thread::sleep(TICK);
			let now = Instant::now();
			for space in self.cache.workspaces() {
				let upper = space.upper();
				let w = watched.entry(space.name.clone()).or_insert(Watched {
					upper,
					since: now,
					failures: 0,
					retry: now,
				});
				if w.upper != upper {
					w.upper = upper;
					w.since = now;
				}
				if now < w.retry || !self.due(upper, now - w.since) || !space.pending() {
					continue;
				}
				match self.flush(&space.name) {
					Ok(_) => w.failures = 0,
					Err(e) => {
						let wait = (RETRY * 2u32.pow(w.failures.min(6))).min(MAX_RETRY);
						w.failures += 1;
						w.retry = Instant::now() + wait;
						error!(
							name = space.name,
							retry_secs = wait.as_secs(),
							"flush failed: {e}"
						);
					}
				}
			}
		}
	}

	fn stop(&self) -> Result<()> {
		for space in self.cache.workspaces() {
			if let Err(e) = self.flush(&space.name) {
				warn!(name = space.name, "flush failed: {e}");
			}
		}
		let mounts = self.mounts.lock().unwrap();
		for (name, m) in mounts.iter().filter(|(_, m)| m.is_live()) {
			let unmounted =
				fusermount(&["-u"], &m.dir).or_else(|_| fusermount(&["-u", "-z"], &m.dir));
			if let Err(e) = unmounted {
				error!(name, "unmount failed: {e}");
			}
		}
		let mut failed = Vec::new();
		for space in self.cache.workspaces() {
			if let Err(e) = self.cache.flush(&space.name) {
				failed.push((space.name.clone(), e.into()));
			}
		}
		if !failed.is_empty() {
			return Err(Error::Lost(FailedFlushes(failed)));
		}
		Ok(())
	}
}

struct Watched {
	upper: u64,
	since: Instant,
	failures: u32,
	retry: Instant,
}

fn recorded(state: &Path) -> Result<BTreeMap<String, PathBuf>> {
	match fs::read(state.join("mounts.json")) {
		Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
		Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(BTreeMap::new()),
		Err(e) => Err(e.into()),
	}
}

fn remount(daemon: &Daemon) {
	let dirs = daemon.dirs.lock().unwrap().clone();
	for (name, dir) in dirs {
		if let Err(e) = daemon.mount(&name, &dir) {
			error!(name, "mount failed: {e}");
		}
	}
}

pub fn run(state: &Path, options: Options) -> Result<()> {
	let limit = getrlimit(Resource::Nofile);
	setrlimit(
		Resource::Nofile,
		Rlimit {
			current: limit.maximum,
			maximum: limit.maximum,
		},
	)
	.map_err(io::Error::from)?;
	fs::create_dir_all(state)?;
	fs::set_permissions(state, Permissions::from_mode(0o700))?;
	let state = state.canonicalize()?;
	let (stop, stopped) = mpsc::channel();
	if options.attached {
		let stop = stop.clone();
		thread::spawn(move || {
			let _ = io::copy(&mut io::stdin(), &mut io::sink());
			let _ = stop.send("the program that started this daemon is gone");
		});
	}
	let started = Instant::now();
	let opened = loop {
		match Cache::open(&state) {
			Err(e) if e.kind() == io::ErrorKind::WouldBlock && started.elapsed() < HANDOVER => {
				if stopped.recv_timeout(POLL).is_ok() {
					return Ok(());
				}
			}
			opened => break opened,
		}
	};
	let (cache, lost) = opened.map_err(|error| Error::Open {
		state: state.clone(),
		error,
	})?;
	for (name, reason) in lost {
		warn!(name, "lost files: {reason}");
	}
	let mut signals = Signals::new([SIGTERM, SIGINT])?;
	let recorded = recorded(&state)?;
	let daemon = Arc::new(Daemon {
		state,
		options,
		cache,
		mounts: Mutex::default(),
		dirs: Mutex::new(recorded),
		live: watch::Sender::default(),
		stopping: AtomicBool::new(false),
	});
	let table = File::open("/proc/self/mountinfo")?;
	remount(&daemon);
	daemon.publish_live();

	let socket = socket(&daemon.state);
	match fs::remove_file(&socket) {
		Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
		_ => {}
	}
	let runtime = runtime::Builder::new_current_thread()
		.enable_all()
		.build()?;
	let listener = {
		let _entered = runtime.enter();
		UnixListener::bind(&socket)?
	};
	let this = daemon.clone();
	thread::spawn(move || this.watch_uppers());
	let this = daemon.clone();
	thread::spawn(move || this.watch_mounts(&table));
	let this = daemon.clone();
	thread::spawn(move || runtime.block_on(server::serve(this, listener)));
	thread::spawn(move || {
		signals.forever().next();
		let _ = stop.send("asked by a signal");
	});
	if let Ok(reason) = stopped.recv() {
		info!("stopping: {reason}");
	}
	daemon.stopping.store(true, Ordering::SeqCst);
	if let Err(e) = fs::remove_file(&socket) {
		warn!("the socket stays: {e}");
	}
	let done = daemon.stop();
	if let Err(e) = &done {
		error!("{e}");
	}
	process::exit(done.is_err().into());
}
