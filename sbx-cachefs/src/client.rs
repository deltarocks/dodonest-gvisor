use std::{
	fs::create_dir_all,
	io,
	path::{Path, PathBuf},
};

use bifrostlink::{
	AddLinkError, Rpc, Rtt,
	hello::{self, HelloError, Methods},
};
use bifrostlink_ports::unix_socket::from_socket;
use serde_json::{Value, json};
use tokio::net::UnixStream;

use crate::{
	daemon,
	protocol::{self, Address, Command, Link, Mounted, Usage, service::Client, unreachable},
};

#[derive(Debug, thiserror::Error)]
pub enum Error {
	#[error("creating {}: {error}", .dir.display())]
	Create { dir: PathBuf, error: io::Error },
	#[error("{} is not UTF-8", .0.display())]
	NotUtf8(PathBuf),
	#[error("connecting to the daemon, which has to run first: {0}")]
	Connect(io::Error),
	#[error("greeting the daemon: {0}")]
	Hello(#[from] HelloError),
	#[error(transparent)]
	Link(#[from] AddLinkError<Address>),
	#[error("the daemon stopped before it answered")]
	Gone,
	#[error(transparent)]
	Daemon(#[from] protocol::Error),
	#[error(transparent)]
	Json(#[from] serde_json::Error),
}

fn mountpoint(dir: PathBuf) -> Result<String, Error> {
	let made = create_dir_all(&dir).and_then(|()| dir.canonicalize());
	let dir = made.map_err(|error| Error::Create { dir, error })?;
	dir.into_os_string()
		.into_string()
		.map_err(|dir| Error::NotUtf8(dir.into()))
}

fn mounted(m: Mounted) -> Value {
	json!({ "name": m.name, "dir": m.dir })
}

fn usage(u: Usage) -> Value {
	let workspaces: Vec<_> = u
		.workspaces
		.into_iter()
		.map(|w| {
			json!({
				"name": w.name,
				"dir": w.dir,
				"mount": w.mount,
				"inodes": w.inodes,
				"logicalBytes": w.logical_bytes,
				"upperBytes": w.upper_bytes,
				"pending": w.pending,
			})
		})
		.collect();
	json!({
		"program": u.program,
		"workspaces": workspaces,
		"store": {
			"chunks": u.store.chunks,
			"packs": u.store.packs,
			"packBytes": u.store.pack_bytes,
		},
		"sinceStart": {
			"upperWrittenBytes": u.since_start.upper_written_bytes,
			"upperWriteMillis": u.since_start.upper_write_millis,
			"logWrittenBytes": u.since_start.log_written_bytes,
			"packWrittenBytes": u.since_start.pack_written_bytes,
		},
	})
}

async fn call(client: &Client<Link>, command: Command) -> Result<Value, Error> {
	Ok(match command {
		Command::Mount { name, dir } => mounted(client.mount(name, mountpoint(dir)?).await?),
		Command::Fork { parent, name, dir } => {
			let dir = dir.map(mountpoint).transpose()?;
			mounted(client.fork(parent, name, dir).await?)
		}
		Command::Unmount { name } => {
			client.unmount(name).await?;
			Value::Null
		}
		Command::Remove { name } => {
			client.remove(name).await?;
			Value::Null
		}
		Command::Flush { name } => json!({ "flushed": client.flush(name).await? }),
		Command::Gc => {
			let r = client.gc().await?;
			json!({
				"removedChunks": r.removed_chunks,
				"removedPacks": r.removed_packs,
				"rewrittenPacks": r.rewritten_packs,
				"freedBytes": r.freed_bytes,
			})
		}
		Command::Usage => usage(client.usage().await?),
		Command::Stop => {
			client.stop().await?;
			Value::Null
		}
	})
}

pub async fn request(state: &Path, command: Command) -> Result<(), Error> {
	let stream = UnixStream::connect(daemon::socket(state))
		.await
		.map_err(Error::Connect)?;
	let link =
		hello::connect::<Address>(from_socket(stream), &Methods::new().trusted(), None).await?;
	let rpc = Rpc::<Link>::new(link.me().clone());
	let gone = unreachable(rpc.reachability(), Address::Daemon);
	rpc.add_link(link, Rtt(0))?;
	let client = Client::new(rpc.remote(Address::Daemon));
	let answer = tokio::select! {
		biased;
		answer = call(&client, command) => answer?,
		() = gone => return Err(Error::Gone),
	};
	println!("{}", serde_json::to_string_pretty(&answer)?);
	Ok(())
}
