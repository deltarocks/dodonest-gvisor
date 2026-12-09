use std::net::SocketAddr;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::Parser;
use smb_server::{Access, LocalFsBackend, Share, SmbServer};

mod notify;

#[derive(Parser)]
#[command(version, about = "Serve one directory to one VM over SMB")]
struct Cli {
	#[arg(long)]
	dir: PathBuf,
	#[arg(long)]
	state_dir: PathBuf,
	#[arg(long, default_value = "127.0.0.1:8446")]
	listen: SocketAddr,
	#[arg(long, default_value = "ws")]
	share: String,
	#[arg(long)]
	user: String,
	#[arg(long)]
	leases: bool,
	#[arg(long)]
	watch_host: bool,
}

fn secret(value: Result<String, std::env::VarError>) -> Result<String> {
	let secret = value.context("reading SBX_SHARE_SECRET")?;
	if secret.is_empty() {
		bail!("SBX_SHARE_SECRET is empty");
	}
	Ok(secret)
}

fn inside(path: &Path, dir: &Path) -> Result<bool> {
	let dir = std::fs::metadata(dir).with_context(|| format!("reading {}", dir.display()))?;
	let path = std::fs::canonicalize(path).with_context(|| format!("resolving {}", path.display()))?;
	for ancestor in path.ancestors() {
		let at = std::fs::metadata(ancestor).with_context(|| format!("reading {}", ancestor.display()))?;
		if (at.dev(), at.ino()) == (dir.dev(), dir.ino()) {
			return Ok(true);
		}
	}
	Ok(false)
}

fn backend(dir: &Path, state_dir: &Path, watch_host: bool) -> Result<LocalFsBackend> {
	if !state_dir.is_dir() {
		bail!("the state directory {} is not a directory", state_dir.display());
	}
	if inside(state_dir, dir)? {
		bail!("the state directory {} lies in the served directory {}", state_dir.display(), dir.display());
	}
	let streams = state_dir.join("streams");
	match std::fs::DirBuilder::new().mode(0o700).create(&streams) {
		Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => {
			return Err(e).with_context(|| format!("creating {}", streams.display()));
		}
		_ => {}
	}
	if inside(&streams, dir)? {
		bail!("{} lies in the served directory {}", streams.display(), dir.display());
	}
	LocalFsBackend::new(dir)
		.with_context(|| format!("serving {}", dir.display()))?
		.watch_host_changes(watch_host)
		.case_insensitive()
		.stream_store(&streams)
		.with_context(|| format!("keeping named streams in {}", streams.display()))
}

#[tokio::main]
async fn main() -> Result<()> {
	tracing_subscriber::fmt()
		.with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
		.with_writer(std::io::stderr)
		.init();
	let cli = Cli::parse();
	let secret = secret(std::env::var("SBX_SHARE_SECRET"))?;
	let backend = backend(&cli.dir, &cli.state_dir, cli.watch_host)?;
	let notify = notify::bind(&cli.state_dir.join("notify.sock"))?;
	let share_name = cli.share.clone();
	let share = Share::new(cli.share, backend)
		.user(cli.user.clone(), Access::ReadWrite)
		.leases(cli.leases)
		.change_notify(true);
	let server = SmbServer::builder()
		.listen(cli.listen)
		.user(cli.user, secret)
		.require_signing(true)
		.logon_throttle(0, Duration::ZERO)
		.share(share)
		.build()?;
	server.bind().await?;
	let (notices, received) = tokio::sync::mpsc::unbounded_channel();
	tokio::spawn(notify::listen(notify, cli.dir.clone(), notices));
	tokio::spawn(notify::apply(received, server.config_handle(), share_name));
	eprintln!("serving {} on {}", cli.dir.display(), cli.listen);
	tokio::select! {
		served = server.serve() => served?,
		_ = tokio::signal::ctrl_c() => {}
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;
	use clap::CommandFactory;
	use smb_server::{OpenIntent, OpenOptions, ShareBackend, SmbPath, StreamName};
	use std::collections::BTreeMap;
	use std::os::unix::fs::PermissionsExt;

	struct Scratch(PathBuf);

	impl Scratch {
		fn new(name: &str) -> Self {
			let dir = std::env::temp_dir().join(format!("sbx-share-{name}-{}", std::process::id()));
			let _ = std::fs::remove_dir_all(&dir);
			std::fs::create_dir_all(dir.join("served")).unwrap();
			std::fs::create_dir_all(dir.join("state")).unwrap();
			Scratch(dir)
		}

		fn served(&self) -> PathBuf {
			self.0.join("served")
		}

		fn state(&self) -> PathBuf {
			self.0.join("state")
		}
	}

	impl Drop for Scratch {
		fn drop(&mut self) {
			let _ = std::fs::remove_dir_all(&self.0);
		}
	}

	fn tree(dir: &Path) -> BTreeMap<String, String> {
		let mut out = BTreeMap::new();
		let mut walk = vec![dir.to_path_buf()];
		while let Some(at) = walk.pop() {
			for entry in std::fs::read_dir(&at).unwrap() {
				let path = entry.unwrap().path();
				let md = std::fs::symlink_metadata(&path).unwrap();
				let name = path.strip_prefix(dir).unwrap().display().to_string();
				let content = if md.is_dir() {
					walk.push(path.clone());
					String::new()
				} else {
					format!("{:?}", std::fs::read(&path).unwrap())
				};
				out.insert(name, format!("{:o} {} {} {content}", md.mode(), md.mtime(), md.mtime_nsec()));
			}
		}
		let md = std::fs::metadata(dir).unwrap();
		out.insert(".".to_owned(), format!("{:o} {} {}", md.mode(), md.mtime(), md.mtime_nsec()));
		out
	}

	fn options(intent: OpenIntent, write: bool, directory: bool) -> OpenOptions {
		OpenOptions { read: true, write, write_attributes: write, intent, directory, non_directory: !directory, delete_on_close: false }
	}

	fn path(s: &str) -> SmbPath {
		s.parse().unwrap()
	}

	#[test]
	fn no_argument_takes_the_secret() {
		assert!(Cli::command().get_arguments().all(|a| !a.get_id().as_str().contains("secret")));
		let args = ["sbx-share", "--dir", "/srv", "--state-dir", "/var/sbx", "--user", "u", "--secret", "s3cret"];
		assert!(Cli::try_parse_from(args).is_err());
		assert!(Cli::try_parse_from(&args[..7]).is_ok());
	}

	#[test]
	fn the_state_dir_is_required() {
		assert!(Cli::try_parse_from(["sbx-share", "--dir", "/srv", "--user", "u"]).is_err());
	}

	#[test]
	fn the_secret_comes_from_the_environment_and_is_not_empty() {
		assert_eq!(secret(Ok("s3cret".to_owned())).unwrap(), "s3cret");
		assert!(secret(Ok(String::new())).is_err());
		assert!(secret(Err(std::env::VarError::NotPresent)).is_err());
	}

	#[test]
	fn a_state_dir_in_the_served_tree_is_refused() {
		let scratch = Scratch::new("inside");
		let served = scratch.served();
		std::fs::create_dir(served.join("sub")).unwrap();
		std::os::unix::fs::symlink(served.join("sub"), scratch.0.join("alias")).unwrap();
		for state in [served.clone(), served.join("sub"), scratch.0.join("alias")] {
			let error = backend(&served, &state, false).err().unwrap_or_else(|| panic!("{} accepted", state.display()));
			assert!(format!("{error:#}").contains("lies in the served directory"), "{error:#}");
		}
		assert!(backend(&served, &scratch.0.join("missing"), false).is_err());
		std::os::unix::fs::symlink(&served, scratch.state().join("streams")).unwrap();
		let error = backend(&served, &scratch.state(), false).err().expect("a streams link into the served tree accepted");
		assert!(format!("{error:#}").contains("lies in the served directory"), "{error:#}");
		assert_eq!(std::fs::read_dir(&served).unwrap().count(), 1);
		assert!(std::fs::read_dir(served.join("sub")).unwrap().next().is_none());
	}

	#[tokio::test]
	async fn the_served_tree_gets_only_what_clients_write() {
		let scratch = Scratch::new("tree");
		let served = scratch.served();
		std::fs::write(served.join("f.txt"), b"from the host").unwrap();
		std::fs::create_dir(served.join("d")).unwrap();
		let before = tree(&served);
		let backend = backend(&served, &scratch.state(), false).unwrap();
		let streams = scratch.state().join("streams");
		assert_eq!(std::fs::metadata(&streams).unwrap().permissions().mode() & 0o777, 0o700);

		let (root, _) = backend.open(&path(""), options(OpenIntent::Open, false, true)).await.unwrap();
		assert_eq!(root.list_dir(None).await.unwrap().len(), 2);
		root.close().await.unwrap();
		let (file, _) = backend.open(&path("f.txt"), options(OpenIntent::Open, false, false)).await.unwrap();
		assert_eq!(&file.read(0, 64).await.unwrap()[..], b"from the host");
		file.stat().await.unwrap();
		let _ = file.streams().await;
		let _ = file.eas().await;
		file.close().await.unwrap();
		let (dir, _) = backend.open(&path("d"), options(OpenIntent::Open, false, true)).await.unwrap();
		dir.close().await.unwrap();
		let (unwritten, _) = backend.open(&path("f.txt"), options(OpenIntent::Open, true, false)).await.unwrap();
		unwritten.close().await.unwrap();
		assert_eq!(tree(&served), before, "reads changed the served tree");

		if !backend.capabilities().named_streams {
			eprintln!("no user extended attributes in {}: the stream store is not used", served.display());
			return;
		}
		let (file, _) = backend.open(&path("f.txt"), options(OpenIntent::Open, false, false)).await.unwrap();
		let stream: StreamName = "big".parse().unwrap();
		let (big, _) = backend.open_stream(file, &path("f.txt"), &stream, options(OpenIntent::OpenOrCreate, true, false)).await.unwrap();
		big.write(0, &vec![7u8; 70_000]).await.unwrap();
		big.close().await.unwrap();
		let names: Vec<String> = tree(&served).into_keys().collect();
		assert_eq!(names, [".", "d", "f.txt"]);
		assert_eq!(std::fs::read(served.join("f.txt")).unwrap(), b"from the host");
		let kept: Vec<String> =
			std::fs::read_dir(&streams).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
		assert!(kept.iter().any(|n| n == "store-id"), "{kept:?}");
		assert_eq!(kept.len(), 2, "{kept:?}");
	}
}
