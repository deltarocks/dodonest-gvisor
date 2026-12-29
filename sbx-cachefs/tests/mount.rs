use std::{
	fs::{self, File, FileTimes, Permissions, TryLockError},
	io::{self, Read, Seek, SeekFrom, Write},
	os::unix::{
		fs::{FileExt, MetadataExt, PermissionsExt, symlink},
		process::CommandExt,
	},
	path::{Path, PathBuf},
	process::{Child, Command, Stdio},
	sync::atomic::{AtomicBool, AtomicUsize, Ordering},
	thread,
	time::{Duration, SystemTime},
};

use memmap2::MmapMut;
use rustix::{
	fs::{CWD, FlockOperation, RenameFlags, fcntl_lock, renameat_with},
	mount::{MountPropagationFlags, mount_change},
	process::{Pid, Signal, kill_process},
	thread::{UnshareFlags, unshare_unsafe},
};
use tempfile::TempDir;

struct Host {
	daemon: Child,
	dir: TempDir,
	mounts: Vec<PathBuf>,
}

impl Host {
	fn new() -> Self {
		let dir = tempfile::tempdir().unwrap();
		let daemon = start(dir.path());
		Self {
			daemon,
			dir,
			mounts: Vec::new(),
		}
	}

	fn call(&self, args: &[&str]) {
		assert!(self.command(args).status().unwrap().success(), "{args:?}");
	}

	fn command(&self, args: &[&str]) -> Command {
		let mut command = Command::new(env!("CARGO_BIN_EXE_sbx-cachefs"));
		command.arg("--state").arg(self.dir.path().join("state"));
		command.args(args).stdout(Stdio::null());
		command
	}

	fn answer(&self, args: &[&str]) -> String {
		let mut command = self.command(args);
		let out = command.stdout(Stdio::piped()).output().unwrap();
		assert!(out.status.success(), "{args:?}");
		String::from_utf8(out.stdout).unwrap()
	}

	fn packs(&self, mode: u32) {
		let packs = self.dir.path().join("state/packs");
		fs::set_permissions(packs, Permissions::from_mode(mode)).unwrap();
	}

	fn stop(&mut self) -> bool {
		let pid = Pid::from_child(&self.daemon);
		kill_process(pid, Signal::TERM).unwrap();
		self.daemon.wait().unwrap().success()
	}

	fn mounted(&mut self, args: &[&str], name: &str) -> PathBuf {
		let dir = self.dir.path().join(name);
		self.call(&[args, &[dir.to_str().unwrap()]].concat());
		self.mounts.push(dir.clone());
		dir
	}

	fn mount(&mut self, name: &str) -> PathBuf {
		self.mounted(&["mount", name], name)
	}

	fn fork(&mut self, parent: &str, name: &str) -> PathBuf {
		self.mounted(&["fork", parent, name], name)
	}

	fn crash(&mut self) {
		self.daemon.kill().unwrap();
		self.daemon.wait().unwrap();
	}

	fn restart(&mut self) {
		self.daemon = start(self.dir.path());
	}
}

impl Drop for Host {
	fn drop(&mut self) {
		let _ = self.daemon.kill();
		let _ = self.daemon.wait();
		for dir in &self.mounts {
			let _ = Command::new("fusermount3")
				.args(["-u", "-z"])
				.arg(dir)
				.stderr(Stdio::null())
				.status();
			let _ = fs::set_permissions(dir, Permissions::from_mode(0o700));
		}
	}
}

fn is_mounted(dir: &Path) -> bool {
	let mounts = fs::read_to_string("/proc/self/mounts").unwrap();
	mounts.contains(dir.to_str().unwrap())
}

fn start(dir: &Path) -> Child {
	launch(dir, &[], &[])
}

#[allow(clippy::zombie_processes)]
fn launch(dir: &Path, args: &[&str], envs: &[(&str, &str)]) -> Child {
	let state = dir.join("state");
	let _ = fs::remove_file(state.join("socket"));
	let daemon = Command::new(env!("CARGO_BIN_EXE_sbx-cachefs"))
		.arg("--state")
		.arg(&state)
		.args(["daemon", "--idle", "1"])
		.args(args)
		.envs(envs.iter().copied())
		.stdin(Stdio::piped())
		.spawn()
		.unwrap();
	for _ in 0..500 {
		if state.join("socket").exists() {
			return daemon;
		}
		thread::sleep(Duration::from_millis(10));
	}
	panic!("the daemon did not start");
}

fn noise(len: usize) -> Vec<u8> {
	let mut data = vec![0; len];
	File::open("/dev/urandom")
		.unwrap()
		.read_exact(&mut data)
		.unwrap();
	data
}

fn everywhere(host: &mut Host, name: &str, check: impl Fn(&Path)) {
	let dir = host.dir.path().join(name);
	check(&dir);
	host.crash();
	host.restart();
	check(&dir);
	host.call(&["flush", name]);
	check(&dir);
	check(&host.fork(name, &format!("{name}-fork")));
	host.crash();
	host.restart();
	check(&dir);
	host.call(&["unmount", name]);
	host.call(&["mount", name, dir.to_str().unwrap()]);
	check(&dir);
}

#[test]
#[ignore = "mounts with /dev/fuse and fusermount3"]
fn times_are_kept_to_the_nanosecond() {
	let mut host = Host::new();
	let dir = host.mount("w");
	let times = [
		(1, 1),
		(1_700_000_000, 123_456_789),
		(1_800_000_000, 999_999_999),
	];
	for (i, (secs, nanos)) in times.iter().enumerate() {
		for (kind, data) in [("small", noise(10)), ("large", noise(500_000))] {
			let file = File::create(dir.join(format!("{kind}{i}"))).unwrap();
			(&file).write_all(&data).unwrap();
			let time = SystemTime::UNIX_EPOCH + Duration::new(*secs, *nanos);
			let times = FileTimes::new().set_modified(time).set_accessed(time);
			file.set_times(times).unwrap();
		}
	}
	let unset = File::create(dir.join("unset")).unwrap();
	(&unset).write_all(&noise(100_000)).unwrap();
	fs::create_dir(dir.join("sub")).unwrap();
	let stamp = |path: &Path| {
		let m = path.metadata().unwrap();
		(m.mtime(), m.mtime_nsec())
	};
	let (made, sub) = (stamp(&dir.join("unset")), stamp(&dir.join("sub")));
	drop(unset);
	everywhere(&mut host, "w", |dir| {
		for (i, (secs, nanos)) in times.iter().enumerate() {
			for kind in ["small", "large"] {
				let m = dir.join(format!("{kind}{i}")).metadata().unwrap();
				assert_eq!((m.mtime(), m.mtime_nsec()), (*secs as i64, (*nanos).into()));
				assert_eq!((m.atime(), m.atime_nsec()), (*secs as i64, (*nanos).into()));
			}
		}
		assert_eq!(stamp(&dir.join("sub")), sub);
		let now = stamp(&dir.join("unset"));
		let drift = (now.0 - made.0) * 1_000_000_000 + now.1 - made.1;
		assert!(
			drift.abs() < 20_000_000,
			"an unset time moved by {drift} ns"
		);
	});
}

#[test]
#[ignore = "mounts with /dev/fuse and fusermount3"]
fn links_modes_and_attributes_survive() {
	let mut host = Host::new();
	let dir = host.mount("w");
	let data = noise(200_000);
	fs::create_dir(dir.join("deps")).unwrap();
	fs::write(dir.join("deps/lib"), &data).unwrap();
	fs::hard_link(dir.join("deps/lib"), dir.join("lib")).unwrap();
	fs::write(dir.join("tool"), "x").unwrap();
	fs::hard_link(dir.join("tool"), dir.join("tool2")).unwrap();
	fs::set_permissions(dir.join("tool"), Permissions::from_mode(0o751)).unwrap();
	symlink("deps/lib", dir.join("symbolic")).unwrap();
	rustix::fs::setxattr(
		dir.join("tool"),
		"user.k",
		b"v",
		rustix::fs::XattrFlags::empty(),
	)
	.unwrap();
	everywhere(&mut host, "w", |dir| {
		let (a, b) = (dir.join("deps/lib"), dir.join("lib"));
		assert_eq!(a.metadata().unwrap().ino(), b.metadata().unwrap().ino());
		assert_eq!(a.metadata().unwrap().nlink(), 2);
		assert!(fs::read(dir.join("symbolic")).unwrap() == data);
		let tool = dir.join("tool2").metadata().unwrap();
		assert_eq!((tool.nlink(), tool.mode() & 0o7777), (2, 0o751));
		let mut value = [0; 8];
		let len = rustix::fs::getxattr(dir.join("tool2"), "user.k", &mut value).unwrap();
		assert_eq!(&value[..len], b"v");
	});
	let fork = host.dir.path().join("w-fork");
	File::options()
		.write(true)
		.open(fork.join("lib"))
		.unwrap()
		.write_all(b"changed")
		.unwrap();
	assert_eq!(&fs::read(fork.join("deps/lib")).unwrap()[..7], b"changed");
	assert!(fs::read(dir.join("deps/lib")).unwrap() == data);
	fs::remove_file(dir.join("lib")).unwrap();
	assert_eq!(dir.join("deps/lib").metadata().unwrap().nlink(), 1);
	assert_eq!(fork.join("deps/lib").metadata().unwrap().nlink(), 2);
}

#[test]
#[ignore = "mounts with /dev/fuse and fusermount3"]
fn renames_replace_exchange_and_move_directories() {
	let mut host = Host::new();
	let dir = host.mount("w");
	let path = |p: &str| dir.join(p);
	fs::create_dir_all(path("a/b")).unwrap();
	fs::write(path("a/b/f"), "f").unwrap();
	fs::write(path("new"), "new").unwrap();
	fs::write(path("old"), "old").unwrap();
	let mut held = File::open(path("old")).unwrap();
	fs::rename(path("new"), path("old")).unwrap();
	let mut text = String::new();
	held.read_to_string(&mut text).unwrap();
	assert_eq!(text, "old");
	fs::rename(path("a/b"), path("c")).unwrap();
	fs::write(path("x"), "x").unwrap();
	let exists = renameat_with(CWD, path("x"), CWD, path("old"), RenameFlags::NOREPLACE);
	assert_eq!(exists, Err(rustix::io::Errno::EXIST));
	renameat_with(CWD, path("x"), CWD, path("c"), RenameFlags::EXCHANGE).unwrap();
	assert_eq!(
		fs::rename(path("a"), path("x")).unwrap_err().kind(),
		io::ErrorKind::DirectoryNotEmpty
	);
	everywhere(&mut host, "w", |dir| {
		assert_eq!(fs::read_to_string(dir.join("old")).unwrap(), "new");
		assert_eq!(fs::read_to_string(dir.join("c")).unwrap(), "x");
		assert_eq!(fs::read_to_string(dir.join("x/f")).unwrap(), "f");
		assert!(!dir.join("new").exists() && !dir.join("a/b").exists());
		assert_eq!(dir.join("a").metadata().unwrap().nlink(), 2);
	});
}

#[test]
#[ignore = "mounts with /dev/fuse and fusermount3"]
fn shared_mappings_reach_readers_and_forks() {
	let mut host = Host::new();
	let dir = host.mount("w");
	let len = 3 << 20;
	let open = |name: &str| {
		File::options()
			.read(true)
			.write(true)
			.create(true)
			.truncate(false)
			.open(dir.join(name))
			.unwrap()
	};
	let file = open("map");
	file.set_len(len as u64).unwrap();
	let mut map = unsafe { MmapMut::map_mut(&file).unwrap() };
	let first = noise(len);
	map.copy_from_slice(&first);
	assert!(fs::read(dir.join("map")).unwrap() == first);

	let fork = host.fork("w", "f1");
	assert!(fs::read(fork.join("map")).unwrap() == first);
	let second = noise(len);
	map.copy_from_slice(&second);
	assert!(fs::read(fork.join("map")).unwrap() == first);
	assert!(fs::read(dir.join("map")).unwrap() == second);
	host.call(&["flush", "w"]);
	map[5] ^= 1;
	map.flush().unwrap();
	let mut third = second;
	third[5] ^= 1;
	assert!(fs::read(dir.join("map")).unwrap() == third);
	drop((map, file));

	host.crash();
	host.restart();
	assert!(fs::read(dir.join("map")).unwrap() == third);
	assert!(fs::read(fork.join("map")).unwrap() == first);
	let mut private = unsafe { memmap2::MmapOptions::new().map_copy(&open("map")).unwrap() };
	private[0] ^= 1;
	assert!(fs::read(dir.join("map")).unwrap() == third);
}

#[test]
fn record_lock_from_another_process() {
	let Some(path) = std::env::var_os("LOCK_FILE") else {
		return;
	};
	let file = File::options().read(true).write(true).open(path).unwrap();
	fcntl_lock(&file, FlockOperation::NonBlockingLockExclusive).unwrap();
}

#[test]
#[ignore = "mounts with /dev/fuse and fusermount3"]
fn locks_hold_within_a_workspace_only() {
	let mut host = Host::new();
	let dir = host.mount("w");
	let open = |dir: &Path| {
		File::options()
			.read(true)
			.write(true)
			.create(true)
			.truncate(false)
			.open(dir.join("lock"))
			.unwrap()
	};
	let held = open(&dir);
	held.lock().unwrap();
	assert!(matches!(
		open(&dir).try_lock(),
		Err(TryLockError::WouldBlock)
	));
	let fork = host.fork("w", "f");
	open(&fork).try_lock().unwrap();
	host.call(&["flush", "w"]);
	assert!(matches!(
		open(&dir).try_lock(),
		Err(TryLockError::WouldBlock)
	));
	held.unlock().unwrap();
	open(&dir).try_lock().unwrap();

	fcntl_lock(&held, FlockOperation::NonBlockingLockExclusive).unwrap();
	let other = |dir: &Path| {
		Command::new(std::env::current_exe().unwrap())
			.args(["--exact", "record_lock_from_another_process"])
			.env("LOCK_FILE", dir.join("lock"))
			.stdout(Stdio::null())
			.stderr(Stdio::null())
			.status()
			.unwrap()
			.success()
	};
	assert!(!other(&dir));
	assert!(other(&fork));
	fcntl_lock(&held, FlockOperation::Unlock).unwrap();
	assert!(other(&dir));
}

#[test]
#[ignore = "mounts with /dev/fuse and fusermount3"]
fn files_in_use_outlive_removal_and_flushes() {
	let mut host = Host::new();
	let dir = host.mount("w");
	let mut file = File::options()
		.read(true)
		.write(true)
		.create_new(true)
		.open(dir.join("gone"))
		.unwrap();
	let mut data = noise(300_000);
	file.write_all(&data).unwrap();
	fs::remove_file(dir.join("gone")).unwrap();
	host.call(&["flush"]);
	host.call(&["gc"]);
	file.write_all_at(b"more", 100_000).unwrap();
	data[100_000..100_004].copy_from_slice(b"more");
	file.set_len(250_000).unwrap();
	data.truncate(250_000);
	file.seek(SeekFrom::Start(0)).unwrap();
	let mut read = Vec::new();
	file.read_to_end(&mut read).unwrap();
	assert!(read == data);

	let mut log = File::options()
		.append(true)
		.create(true)
		.open(dir.join("log"))
		.unwrap();
	for i in 0..3000 {
		log.write_all(format!("{i:07}\n").as_bytes()).unwrap();
	}
	let text = fs::read_to_string(dir.join("log")).unwrap();
	assert!(
		text.lines()
			.map(|l| l.parse::<usize>().unwrap())
			.eq(0..3000)
	);
}

#[test]
#[ignore = "mounts with /dev/fuse and fusermount3"]
fn a_mountpoint_must_be_empty_and_free() {
	let mut host = Host::new();
	let dir = host.mount("w");
	let taken = host.dir.path().join("taken");
	fs::create_dir(&taken).unwrap();
	fs::write(taken.join("f"), "").unwrap();
	for at in [&taken, &dir, &host.dir.path().join("state/packs")] {
		let mut command = host.command(&["mount", "other", at.to_str().unwrap()]);
		assert!(!command.stderr(Stdio::null()).status().unwrap().success());
	}
	assert!(taken.join("f").exists());
}

#[test]
#[ignore = "mounts with /dev/fuse and fusermount3"]
fn a_failed_flush_is_retried_and_reported() {
	let mut host = Host::new();
	let dir = host.mount("w");
	host.call(&["flush", "w"]);
	let data = noise(1_000_000);
	host.packs(0o500);
	fs::write(dir.join("new"), &data).unwrap();
	let failed = |host: &Host, args: &[&str]| {
		let mut command = host.command(args);
		!command.stderr(Stdio::null()).status().unwrap().success()
	};
	assert!(failed(&host, &["flush", "w"]));
	assert!(failed(&host, &["flush"]));
	assert!(host.answer(&["usage"]).contains("\"pending\": true"));
	assert!(!host.stop());
	host.restart();
	thread::sleep(Duration::from_secs(4));
	assert!(host.answer(&["usage"]).contains("\"pending\": true"));
	host.packs(0o700);
	let mut waited = 0;
	while host.answer(&["usage"]).contains("\"pending\": true") {
		assert!(waited < 30, "the flush was not retried");
		waited += 1;
		thread::sleep(Duration::from_secs(1));
	}
	assert!(fs::read(dir.join("new")).unwrap() == data);
	assert!(host.stop());
}

#[test]
#[ignore = "mounts with /dev/fuse and fusermount3"]
fn a_workspace_in_use_can_be_removed_but_not_unmounted() {
	let mut host = Host::new();
	let dir = host.mount("w");
	let mut file = File::options()
		.read(true)
		.write(true)
		.create_new(true)
		.open(dir.join("open"))
		.unwrap();
	let mut unmount = host.command(&["unmount", "w"]);
	assert!(!unmount.stderr(Stdio::null()).status().unwrap().success());
	host.call(&["remove", "w"]);
	assert!(fs::read_dir(&dir).unwrap().next().is_none());
	file.write_all(&noise(100_000)).unwrap();
	drop(file);
	let again = host.mount("w");
	assert!(!again.join("open").exists());
	assert!(host.stop());
}

#[test]
#[ignore = "mounts with /dev/fuse and fusermount3"]
fn a_detached_mount_is_noticed_and_mounted_again() {
	let mut host = Host::new();
	let name = "with space";
	let dir = host.mounted(&["mount", "w"], name);
	fs::write(dir.join("f"), "kept").unwrap();
	assert!(host.answer(&["usage"]).contains(name));
	let detached = Command::new("fusermount3")
		.args(["-u", "-z"])
		.arg(&dir)
		.status();
	assert!(detached.unwrap().success());
	assert!(host.answer(&["usage"]).contains("\"dir\": null"));
	host.call(&["mount", "w", dir.to_str().unwrap()]);
	assert_eq!(fs::read_to_string(dir.join("f")).unwrap(), "kept");
	let detached = Command::new("fusermount3")
		.args(["-u", "-z"])
		.arg(&dir)
		.status();
	assert!(detached.unwrap().success());
	host.call(&["remove", "w"]);
	assert!(host.stop());
}

#[test]
#[ignore = "mounts with /dev/fuse and fusermount3"]
fn a_fork_has_what_was_mapped_into_a_file_nobody_may_read() {
	let mut host = Host::new();
	let dir = host.mount("w");
	for (i, mode) in [0o000, 0o111, 0o200].into_iter().enumerate() {
		let path = dir.join(format!("f{i}"));
		let file = File::options()
			.read(true)
			.write(true)
			.create_new(true)
			.open(&path)
			.unwrap();
		file.set_len(100_000).unwrap();
		fs::set_permissions(&path, Permissions::from_mode(mode)).unwrap();
		let mut map = unsafe { MmapMut::map_mut(&file).unwrap() };
		let data = noise(100_000);
		map.copy_from_slice(&data);
		let fork = host.fork("w", &format!("fork{i}")).join(format!("f{i}"));
		for path in [&path, &fork] {
			assert_eq!(path.metadata().unwrap().mode() & 0o7777, mode);
		}
		fs::set_permissions(&fork, Permissions::from_mode(0o600)).unwrap();
		assert!(fs::read(&fork).unwrap() == data, "{mode:o}");
	}
}

#[test]
#[ignore = "mounts with /dev/fuse and fusermount3"]
fn a_mount_that_cannot_be_recorded_is_taken_down() {
	let mut host = Host::new();
	let kept = host.mount("kept");
	fs::write(kept.join("f"), "kept").unwrap();
	let blocked = host.dir.path().join("state/mounts.json.new");
	fs::create_dir(&blocked).unwrap();
	let dir = host.dir.path().join("w");
	let mut mount = host.command(&["mount", "w", dir.to_str().unwrap()]);
	assert!(!mount.stderr(Stdio::null()).status().unwrap().success());
	let mounts = fs::read_to_string("/proc/self/mounts").unwrap();
	assert!(!mounts.contains(dir.to_str().unwrap()));
	assert!(!host.answer(&["usage"]).contains("\"w\""));
	host.call(&["remove", "kept"]);
	fs::remove_dir(&blocked).unwrap();
	assert_eq!(host.mount("w"), dir);
	fs::write(dir.join("f"), "x").unwrap();
	assert!(host.stop());
}

#[test]
#[ignore = "mounts with /dev/fuse and fusermount3"]
fn a_fork_can_be_mounted_later_with_what_the_parent_had() {
	let mut host = Host::new();
	let dir = host.mount("w");
	fs::write(dir.join("f"), "then").unwrap();
	host.call(&["fork", "w", "later"]);
	fs::write(dir.join("f"), "now").unwrap();
	host.call(&["flush"]);
	host.call(&["gc"]);
	let fork = host.mount("later");
	assert_eq!(fs::read_to_string(fork.join("f")).unwrap(), "then");
	assert_eq!(fs::read_to_string(dir.join("f")).unwrap(), "now");
}

#[test]
#[ignore = "mounts with /dev/fuse and fusermount3"]
fn the_next_daemon_takes_over_from_a_stopping_one_with_unflushed_data() {
	let mut host = Host::new();
	let dir = host.mount("w");
	let data = noise(20_000_000);
	fs::write(dir.join("f"), &data).unwrap();
	kill_process(Pid::from_child(&host.daemon), Signal::TERM).unwrap();
	let mut old = std::mem::replace(&mut host.daemon, start(host.dir.path()));
	assert!(old.wait().unwrap().success());
	assert!(fs::read(dir.join("f")).unwrap() == data);
	assert!(host.stop());
}

#[test]
#[ignore = "mounts with /dev/fuse and fusermount3"]
fn an_attached_daemon_ends_with_its_starter_even_while_files_are_in_use() {
	let mut host = Host::new();
	assert!(host.stop());
	host.daemon = launch(host.dir.path(), &["--attached"], &[]);
	let (a, b) = (host.mount("a"), host.mount("b"));
	let data = noise(5_000_000);
	fs::write(a.join("f"), &data).unwrap();
	let mut held = File::create(b.join("f")).unwrap();
	held.write_all(b"b").unwrap();
	thread::sleep(Duration::from_millis(300));
	assert!(host.daemon.try_wait().unwrap().is_none());
	drop(host.daemon.stdin.take());
	assert!(host.daemon.wait().unwrap().success());
	assert!(!host.dir.path().join("state/socket").exists());
	assert!(!is_mounted(&a) && !is_mounted(&b));
	assert!(held.write_all(b"lost").is_err());
	host.restart();
	assert!(!host.answer(&["usage"]).contains("\"pending\": true"));
	assert!(fs::read(a.join("f")).unwrap() == data);
	assert_eq!(fs::read_to_string(b.join("f")).unwrap(), "b");
	assert!(host.stop());
}

#[test]
#[ignore = "mounts with /dev/fuse and fusermount3"]
fn nothing_can_be_written_under_a_mount_until_it_is_given_up() {
	let mut host = Host::new();
	let dir = host.dir.path().join("w");
	fs::create_dir(&dir).unwrap();
	fs::set_permissions(&dir, Permissions::from_mode(0o775)).unwrap();
	let mode = || dir.metadata().unwrap().mode() & 0o7777;
	let refused = || {
		let made = File::create(dir.join("stray"));
		made.is_err_and(|e| e.kind() == io::ErrorKind::PermissionDenied)
	};
	host.mount("w");
	fs::write(dir.join("f"), "kept").unwrap();
	assert!(host.stop());
	assert!(refused());
	host.restart();
	assert_eq!(fs::read_to_string(dir.join("f")).unwrap(), "kept");
	host.crash();
	let left = Command::new("fusermount3").arg("-u").arg(&dir).status();
	assert!(left.unwrap().success());
	assert!(refused());
	host.restart();
	assert_eq!(fs::read_to_string(dir.join("f")).unwrap(), "kept");
	host.call(&["unmount", "w"]);
	assert_eq!(mode(), 0o775);
	host.mount("w");
	host.call(&["remove", "w"]);
	assert_eq!(mode(), 0o775);
	host.mount("w");
	assert!(host.stop());
	assert!(fs::remove_dir_all(&dir).is_err());
	fs::set_permissions(&dir, Permissions::from_mode(0o700)).unwrap();
	fs::remove_dir_all(&dir).unwrap();
	host.restart();
	host.call(&["remove", "w"]);
	assert!(host.stop());
}

#[test]
#[ignore = "mounts with /dev/fuse and fusermount3"]
fn a_mount_of_another_daemon_is_left_alone_until_it_is_dead() {
	let (mut one, mut other) = (Host::new(), Host::new());
	let dir = one.mount("w");
	let at = dir.to_str().unwrap();
	for args in [&["mount", "w", at][..], &["fork", "base", "w", at]] {
		other.call(&[
			"mount",
			"base",
			other.dir.path().join("base").to_str().unwrap(),
		]);
		let out = other.command(args).stderr(Stdio::piped()).output().unwrap();
		assert!(!out.status.success());
		let said = String::from_utf8(out.stderr).unwrap();
		assert!(said.contains("a mount already"), "{said}");
		other.call(&["unmount", "base"]);
	}
	fs::write(dir.join("f"), "one").unwrap();
	one.crash();
	assert!(fs::read_dir(&dir).is_err());
	other.call(&["mount", "w", at]);
	assert!(fs::read_dir(&dir).unwrap().next().is_none());
	other.call(&["unmount", "w"]);
	one.restart();
	assert_eq!(fs::read_to_string(dir.join("f")).unwrap(), "one");
	assert!(one.stop() && other.stop());
}

struct Raised<'a>(&'a AtomicBool);

impl Drop for Raised<'_> {
	fn drop(&mut self) {
		self.0.store(true, Ordering::Relaxed);
	}
}

fn left_in(dir: &Path) -> Vec<String> {
	let entries = fs::read_dir(dir).unwrap();
	let names = entries.map(|e| e.unwrap().file_name().into_string().unwrap());
	names.filter(|name| name != ".sbx-cachefs").collect()
}

#[test]
#[ignore = "mounts with /dev/fuse and fusermount3"]
fn writers_that_never_pause_leave_nothing_under_a_mount() {
	let mut host = Host::new();
	let dir = host.mount("w");
	assert!(host.stop());
	let (done, made) = (AtomicBool::new(false), AtomicUsize::new(0));
	let before = File::open(&dir).unwrap();
	thread::scope(|scope| {
		for n in 0..6 {
			let (done, made, dir, before) = (&done, &made, &dir, &before);
			scope.spawn(move || {
				for i in 0.. {
					if done.load(Ordering::Relaxed) {
						return;
					}
					let name = format!("{n}-{i}");
					let created = if n < 4 {
						fs::create_dir(dir.join(name))
					} else {
						rustix::fs::mkdirat(before, name, 0o755.into()).map_err(io::Error::from)
					};
					if created.is_ok() {
						made.fetch_add(1, Ordering::Relaxed);
					}
					thread::sleep(Duration::from_micros(200));
				}
			});
		}
		let _stop = Raised(&done);
		for _ in 0..40 {
			host.restart();
			assert!(is_mounted(&dir));
			assert!(host.stop());
			assert_eq!(left_in(&dir), [""; 0]);
			assert_eq!(dir.metadata().unwrap().mode() & 0o222, 0);
		}
	});
	assert!(made.into_inner() > 0);
	assert_eq!(
		fs::read_dir(host.dir.path()).unwrap().count(),
		2,
		"something is left beside the directory"
	);
	host.restart();
	assert!(host.stop());
}

#[test]
#[ignore = "mounts with /dev/fuse and fusermount3"]
fn a_file_made_during_the_first_mount_is_never_lost() {
	let mut host = Host::new();
	let (mut refused, mut mounted) = (0, 0);
	for i in 0.. {
		let name = format!("w{i}");
		let dir = host.dir.path().join(&name);
		fs::create_dir(&dir).unwrap();
		let mut mount = host.command(&["mount", &name, dir.to_str().unwrap()]);
		let mut mount = mount.stderr(Stdio::null()).spawn().unwrap();
		thread::sleep(Duration::from_millis(i));
		fs::write(dir.join("f"), "x").unwrap();
		if !mount.wait().unwrap().success() {
			refused += 1;
			assert!(!is_mounted(&dir));
		} else {
			mounted += 1;
			host.mounts.push(dir.clone());
		}
		assert_eq!(fs::read_to_string(dir.join("f")).unwrap(), "x");
		fs::write(dir.join("g"), "x").unwrap();
		if i >= 60 && refused > 0 && mounted > 0 {
			break;
		}
		assert!(i < 1000, "{refused} refused and {mounted} mounted");
	}
	assert!(host.stop());
}

#[test]
#[ignore = "mounts with /dev/fuse and fusermount3"]
fn a_directory_that_cannot_be_mounted_again_stays_read_only_and_a_new_one_untouched() {
	let mut host = Host::new();
	let dir = host.mount("w");
	fs::write(dir.join("f"), "kept").unwrap();
	assert!(host.stop());
	let nowhere = [
		("PATH", "/nonexistent"),
		("FUSERMOUNT_PATH", "/nonexistent/fusermount3"),
	];
	host.daemon = launch(host.dir.path(), &[], &nowhere);
	let refused = |dir: &Path| {
		let made = File::create(dir.join("stray"));
		made.is_err_and(|e| e.kind() == io::ErrorKind::PermissionDenied)
	};
	assert!(refused(&dir));
	let new = host.dir.path().join("new");
	for (name, dir) in [("w", &dir), ("new", &new)] {
		let mut mount = host.command(&["mount", name, dir.to_str().unwrap()]);
		let out = mount.stderr(Stdio::piped()).output().unwrap();
		assert!(!out.status.success());
		let said = String::from_utf8(out.stderr).unwrap();
		assert!(said.contains("fusermount3"), "{said}");
	}
	assert!(refused(&dir));
	fs::write(new.join("f"), "").unwrap();
	assert_eq!(left_in(&new), ["f"]);
	assert!(host.stop());
	host.restart();
	assert_eq!(fs::read_to_string(dir.join("f")).unwrap(), "kept");
	assert!(host.stop());
	host.daemon = launch(host.dir.path(), &[], &nowhere);
	host.call(&["remove", "w"]);
	fs::write(dir.join("plain"), "").unwrap();
	assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
	assert!(host.stop());
}

#[test]
#[ignore = "mounts with /dev/fuse and fusermount3"]
fn a_read_only_directory_with_files_in_it_is_given_back() {
	let mut host = Host::new();
	let (a, b) = (host.mount("a"), host.mount("b"));
	fs::write(a.join("f"), "kept").unwrap();
	let spoil = |dir: &Path| {
		fs::set_permissions(dir, Permissions::from_mode(0o755)).unwrap();
		fs::write(dir.join("stray"), "").unwrap();
		fs::set_permissions(dir, Permissions::from_mode(0o555)).unwrap();
	};
	assert!(host.stop());
	spoil(&a);
	fs::remove_file(a.join(".sbx-cachefs")).unwrap_err();
	fs::set_permissions(&a, Permissions::from_mode(0o755)).unwrap();
	fs::remove_file(a.join(".sbx-cachefs")).unwrap();
	fs::set_permissions(&a, Permissions::from_mode(0o555)).unwrap();
	host.restart();
	assert!(is_mounted(&b) && !is_mounted(&a));
	assert_eq!(left_in(&a), ["stray"]);
	fs::remove_dir_all(&a).unwrap();
	host.call(&["mount", "a", a.to_str().unwrap()]);
	assert_eq!(fs::read_to_string(a.join("f")).unwrap(), "kept");
	assert!(host.stop());
	spoil(&b);
	host.daemon = launch(host.dir.path(), &[], &[]);
	host.call(&["remove", "b"]);
	fs::remove_dir_all(&b).unwrap();
	assert!(host.stop());
}

#[test]
#[ignore = "mounts with /dev/fuse and fusermount3"]
fn another_mount_namespace_cannot_remove_the_directory_under_a_mount() {
	let mut host = Host::new();
	let dir = host.dir.path().join("w");
	fs::create_dir(&dir).unwrap();
	let mut elsewhere = Command::new("sh");
	elsewhere.args(["-c", "echo; read -r _; rm -r \"$0\"; rmdir \"$0\""]);
	elsewhere.arg(&dir).stdin(Stdio::piped());
	elsewhere.stdout(Stdio::piped()).stderr(Stdio::piped());
	unsafe {
		elsewhere.pre_exec(|| {
			unshare_unsafe(UnshareFlags::NEWUSER | UnshareFlags::NEWNS)?;
			let private = MountPropagationFlags::PRIVATE | MountPropagationFlags::REC;
			Ok(mount_change("/", private)?)
		});
	}
	let mut elsewhere = elsewhere.spawn().unwrap();
	let ready = elsewhere.stdout.as_mut().unwrap().read_exact(&mut [0]);
	ready.unwrap();
	host.mount("w");
	fs::write(dir.join("f"), "kept").unwrap();
	drop(elsewhere.stdin.take());
	let out = elsewhere.wait_with_output().unwrap();
	assert!(!out.status.success());
	assert_eq!(fs::read_to_string(dir.join("f")).unwrap(), "kept");
	assert!(host.stop());
}

#[test]
#[ignore = "makes a user namespace"]
fn without_user_namespaces_the_error_says_what_to_turn_on() {
	let (uid, gid) = (rustix::process::getuid(), rustix::process::getgid());
	let maps = [
		("/proc/self/setgroups", "deny".to_owned()),
		("/proc/self/uid_map", format!("0 {} 1", uid.as_raw())),
		("/proc/self/gid_map", format!("0 {} 1", gid.as_raw())),
		("/proc/sys/user/max_user_namespaces", "0".to_owned()),
	];
	let mut swap = Command::new(env!("CARGO_BIN_EXE_sbx-cachefs"));
	swap.args(["swap", "one", "other"]);
	unsafe {
		swap.pre_exec(move || {
			unshare_unsafe(UnshareFlags::NEWUSER)?;
			maps.iter()
				.try_for_each(|(path, text)| fs::write(path, text))
		});
	}
	let out = swap.output().unwrap();
	assert!(!out.status.success());
	let said = String::from_utf8(out.stderr).unwrap();
	assert!(said.contains("needs user namespaces"), "{said}");
	assert!(said.contains("user.max_user_namespaces"), "{said}");
	assert!(!said.contains("No space"), "{said}");
}
