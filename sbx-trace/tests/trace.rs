#![cfg(target_os = "linux")]

use std::{
	fs,
	os::unix::fs::symlink,
	path::{Path, PathBuf},
	process::{Command, Stdio},
};

use sbx_trace::{Trace, decode};
use tempfile::TempDir;

struct Ran {
	dir: TempDir,
	trace: Option<Trace>,
	code: Option<i32>,
	errors: String,
}

impl Ran {
	fn root(&self) -> PathBuf {
		self.dir.path().canonicalize().unwrap()
	}

	fn inside(&self, paths: &[Vec<u8>]) -> Vec<String> {
		let root = format!("{}/", self.root().display());
		paths
			.iter()
			.map(|path| String::from_utf8_lossy(path).into_owned())
			.filter_map(|path| path.strip_prefix(&root).map(str::to_owned))
			.collect()
	}

	fn trace(&self) -> &Trace {
		self.trace
			.as_ref()
			.unwrap_or_else(|| panic!("{}", self.errors))
	}
}

fn run_in(dir: TempDir, skip: &[&str], command: &[&str]) -> Ran {
	let out = TempDir::new().unwrap();
	let file = out.path().join("trace");
	let ran = Command::new(env!("CARGO_BIN_EXE_sbx-trace"))
		.arg("--out")
		.arg(&file)
		.args(skip.iter().flat_map(|dir| ["--skip", dir]))
		.arg("--")
		.args(command)
		.current_dir(dir.path())
		.stdin(Stdio::null())
		.output()
		.unwrap();
	Ran {
		dir,
		trace: fs::read(&file)
			.ok()
			.filter(|bytes| !bytes.is_empty())
			.map(|bytes| decode(&bytes).unwrap()),
		code: ran.status.code(),
		errors: String::from_utf8_lossy(&ran.stderr).into_owned(),
	}
}

fn sh(files: impl FnOnce(&Path), script: &str) -> Ran {
	let dir = TempDir::new().unwrap();
	files(dir.path());
	run_in(dir, &[], &["bash", "-c", script])
}

#[test]
fn what_is_read_looked_for_made_written_and_removed_is_told_apart() {
	let ran = sh(
		|dir| {
			fs::write(dir.join("in"), "1").unwrap();
			fs::write(dir.join("old"), "1").unwrap();
			fs::create_dir(dir.join("sub")).unwrap();
		},
		"cat in > out; test -e none; cd sub; cat ../in > /dev/null; mkdir made; mv ../old new; rm new; chmod 600 ../in",
	);
	let trace = ran.trace();
	let found = ran.inside(&trace.found);
	for path in ["in", "sub", "sub/../in", "out"] {
		assert!(found.iter().any(|f| f == path), "{path} in {found:?}");
	}
	assert!(ran.inside(&trace.missing).contains(&"none".into()));
	assert_eq!(ran.inside(&trace.made), ["out", "sub/made", "sub/new"]);
	assert_eq!(ran.inside(&trace.written), ["out", "sub/../in"]);
	assert_eq!(ran.inside(&trace.removed), ["sub/../old", "sub/new"]);
	assert_eq!(ran.code, Some(0));
}

#[test]
fn a_path_that_was_missing_is_found_once_the_command_made_it_or_moved_its_folder_there() {
	let ran = sh(
		|_| {},
		"test -e a; test -e d/b; echo > a; test -e a; mkdir c; echo > c/b; mv c d; test -e d/b",
	);
	let trace = ran.trace();
	let missing = ran.inside(&trace.missing);
	let found = ran.inside(&trace.found);
	for path in ["a", "d/b"] {
		assert!(missing.iter().any(|p| p == path), "{path} in {missing:?}");
		assert!(found.iter().any(|p| p == path), "{path} in {found:?}");
	}
}

#[test]
fn a_link_out_of_a_skipped_folder_gives_the_file_it_leads_to() {
	let store = TempDir::new().unwrap();
	let store_path = store.path().canonicalize().unwrap();
	let dir = TempDir::new().unwrap();
	fs::write(dir.path().join("real"), "1").unwrap();
	symlink(
		dir.path().canonicalize().unwrap().join("real"),
		store_path.join("link"),
	)
	.unwrap();
	fs::write(store_path.join("plain"), "1").unwrap();
	let link = store_path.join("link");
	let plain = store_path.join("plain");
	let ran = run_in(
		dir,
		&[store_path.to_str().unwrap()],
		&["cat", plain.to_str().unwrap(), link.to_str().unwrap()],
	);
	let trace = ran.trace();
	assert_eq!(ran.inside(&trace.found), ["real"]);
	assert!(
		!trace
			.found
			.iter()
			.any(|p| p.starts_with(store_path.as_os_str().as_encoded_bytes()))
	);
}

#[test]
fn a_listed_folder_has_its_names_and_says_whether_it_was_read_to_the_end() {
	let ran = sh(
		|dir| {
			fs::create_dir(dir.join("many")).unwrap();
			for n in 0..3000 {
				fs::write(dir.join("many").join(format!("file-{n:04}")), "").unwrap();
			}
		},
		"ls -U many > /dev/null",
	);
	let listed: Vec<_> = ran
		.trace()
		.listed
		.iter()
		.filter(|listing| listing.dir.ends_with(b"/many"))
		.collect();
	assert_eq!(listed.len(), 1);
	assert!(listed[0].complete);
	assert_eq!(listed[0].names.len(), 3000);
	assert_eq!(listed[0].names[2999], b"file-2999");
}

#[test]
fn many_processes_at_once_are_all_followed_and_their_end_is_waited_for() {
	let ran = sh(
		|dir| {
			for n in 0..200 {
				fs::write(dir.join(format!("f{n}")), "").unwrap();
			}
		},
		"for n in $(seq 0 199); do (cat f$n; cat g$n 2> /dev/null) & done; (sleep 0.3; cat late) 2> /dev/null &",
	);
	let trace = ran.trace();
	let found = ran.inside(&trace.found);
	let missing = ran.inside(&trace.missing);
	for n in 0..200 {
		assert!(found.contains(&format!("f{n}")), "f{n}");
		assert!(missing.contains(&format!("g{n}")), "g{n}");
	}
	assert!(missing.contains(&"late".into()));
}

#[test]
fn the_exit_code_and_signals_of_the_command_are_passed_on() {
	assert_eq!(sh(|_| {}, "exit 7").code, Some(7));
	assert_eq!(sh(|_| {}, "kill -9 $$").code, Some(137));
	let trapped = sh(
		|_| {},
		"trap 'echo > got; exit 3' USR1; kill -USR1 $$; sleep 5",
	);
	assert_eq!(trapped.code, Some(3));
	assert!(trapped.root().join("got").exists());
	let none = run_in(TempDir::new().unwrap(), &[], &["/none/such"]);
	assert_eq!(none.code, Some(127));
	assert!(
		none.errors.contains("/none/such cannot be run"),
		"{}",
		none.errors
	);
}

#[test]
fn a_stopped_process_goes_on_when_it_is_told_to() {
	let ran = sh(
		|_| {},
		"(sleep 0.1; echo > after) & p=$!; kill -STOP $p; sleep 0.4; test -e after && exit 9; kill -CONT $p; wait $p",
	);
	assert_eq!(ran.code, Some(0), "{}", ran.errors);
	assert!(ran.root().join("after").exists());
}

#[test]
fn a_terminated_tracer_ends_its_command_with_it() {
	let dir = TempDir::new().unwrap();
	let mut child = Command::new(env!("CARGO_BIN_EXE_sbx-trace"))
		.args(["--out", "trace", "--", "bash", "-c"])
		.arg("trap 'echo > cleaned; exit 4' TERM; echo > ready; while :; do sleep 0.05; done")
		.current_dir(dir.path())
		.spawn()
		.unwrap();
	while !dir.path().join("ready").exists() {
		std::thread::sleep(std::time::Duration::from_millis(10));
	}
	Command::new("kill")
		.arg(child.id().to_string())
		.status()
		.unwrap();
	assert_eq!(child.wait().unwrap().code(), Some(4));
	assert!(dir.path().join("cleaned").exists());
}

#[test]
fn a_terminated_tracer_also_ends_what_its_command_left_running() {
	let dir = TempDir::new().unwrap();
	let mut child = Command::new(env!("CARGO_BIN_EXE_sbx-trace"))
		.args(["--out", "trace", "--", "bash", "-c"])
		.arg("sleep 60 & echo $! > left; exit 0")
		.current_dir(dir.path())
		.spawn()
		.unwrap();
	std::thread::sleep(std::time::Duration::from_millis(400));
	let left = fs::read_to_string(dir.path().join("left")).unwrap();
	assert!(child.try_wait().unwrap().is_none());
	Command::new("kill")
		.arg(child.id().to_string())
		.status()
		.unwrap();
	child.wait().unwrap();
	std::thread::sleep(std::time::Duration::from_millis(100));
	assert!(!Path::new("/proc").join(left.trim()).exists());
}

#[test]
fn the_trace_is_emptied_and_open_while_the_command_runs_and_an_unwritable_one_stops_it() {
	let dir = TempDir::new().unwrap();
	fs::write(dir.path().join("trace"), "old").unwrap();
	let ran = Command::new(env!("CARGO_BIN_EXE_sbx-trace"))
		.args(["--out", "trace", "--", "bash", "-c"])
		.arg("test ! -s trace && readlink /proc/$PPID/fd/* | grep /trace$ && ! readlink /proc/$$/fd/* | grep /trace$")
		.current_dir(dir.path())
		.output()
		.unwrap();
	assert_eq!(ran.status.code(), Some(0));
	let refused = Command::new(env!("CARGO_BIN_EXE_sbx-trace"))
		.args(["--out", "none/trace", "--", "touch", "ran"])
		.current_dir(dir.path())
		.output()
		.unwrap();
	assert_eq!(refused.status.code(), Some(125));
	assert!(!dir.path().join("ran").exists());
}
