use std::{
	ffi::OsStr,
	fs::{self, File, Permissions},
	io::{self, Read, Write},
	os::unix::{ffi::OsStrExt, fs::PermissionsExt},
	path::{Path, PathBuf},
	process::{Command, Stdio},
};

use tracing::warn;

pub const COMMAND: &str = "write-back";

#[derive(Debug, thiserror::Error)]
pub enum Error {
	#[error("starting the write-back process: {0}")]
	Start(io::Error),
	#[error("talking to the write-back process: {0}")]
	Talk(io::Error),
	#[error("{0}")]
	Failed(String),
	#[error("writing back {}: {error}", .path.display())]
	Sync { path: PathBuf, error: io::Error },
}

pub fn spawn(paths: &[PathBuf]) -> Result<(), Error> {
	if paths.is_empty() {
		return Ok(());
	}
	let mut child = Command::new("/proc/self/exe")
		.arg(COMMAND)
		.stdin(Stdio::piped())
		.stdout(Stdio::null())
		.stderr(Stdio::piped())
		.spawn()
		.map_err(Error::Start)?;
	let mut list = Vec::new();
	for path in paths {
		list.extend_from_slice(path.as_os_str().as_bytes());
		list.push(0);
	}
	let sent = child
		.stdin
		.take()
		.map_or(Ok(()), |mut i| i.write_all(&list));
	let out = child.wait_with_output().map_err(Error::Talk)?;
	if !out.status.success() {
		let said = String::from_utf8_lossy(&out.stderr);
		return Err(Error::Failed(said.trim().to_owned()));
	}
	if !out.stderr.is_empty() {
		warn!("{}", String::from_utf8_lossy(&out.stderr).trim());
	}
	sent.map_err(Error::Talk)
}

fn open(path: &Path) -> io::Result<File> {
	let denied = match File::open(path) {
		Err(e) if e.kind() == io::ErrorKind::PermissionDenied => e,
		opened => return opened,
	};
	let mode = fs::metadata(path)?.permissions();
	if mode.mode() & 0o400 != 0 {
		return Err(denied);
	}
	fs::set_permissions(path, Permissions::from_mode(mode.mode() | 0o400))?;
	let opened = File::open(path);
	fs::set_permissions(path, mode)?;
	opened
}

pub fn run() -> Result<(), Error> {
	let mut list = Vec::new();
	io::stdin().read_to_end(&mut list).map_err(Error::Talk)?;
	for path in list.split(|b| *b == 0).filter(|p| !p.is_empty()) {
		let path = PathBuf::from(OsStr::from_bytes(path));
		let synced = open(&path).and_then(|file| file.sync_all());
		match synced {
			Err(e) if e.kind() == io::ErrorKind::NotFound => {}
			Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
				eprintln!("changes mapped from {} may be missing: {e}", path.display());
			}
			Err(error) => return Err(Error::Sync { path, error }),
			Ok(()) => {}
		}
	}
	Ok(())
}
