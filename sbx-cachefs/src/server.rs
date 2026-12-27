use std::{path::Path, process, sync::Arc, time::Duration};

use bifrostlink::{
	AddLinkError, Reachability, Rpc, Rtt, Stream,
	hello::{self, HelloError, Methods},
};
use bifrostlink_ports::unix_socket::from_socket;
use tokio::{
	net::{UnixListener, UnixStream},
	task::spawn_blocking,
	time::timeout,
};
use tracing::{info, warn};

use crate::{
	daemon::Daemon,
	error,
	protocol::{
		Address, Collected, Error, Failed, Link, LiveMount, Mounted, Usage, service::Server,
		unreachable,
	},
};

const LAST_ANSWER: Duration = Duration::from_secs(1);

struct Service {
	daemon: Arc<Daemon>,
	rpc: Rpc<Link>,
}

impl Service {
	async fn run<T: Send + 'static>(
		&self,
		work: impl FnOnce(&Arc<Daemon>) -> error::Result<T> + Send + 'static,
	) -> Result<T, Error> {
		let daemon = self.daemon.clone();
		let done = spawn_blocking(move || work(&daemon)).await;
		let done = done.map_err(|e| Failed {
			message: e.to_string(),
		})?;
		Ok(done?)
	}

	async fn change<T: Send + 'static>(
		&self,
		work: impl FnOnce(&Arc<Daemon>) -> error::Result<T> + Send + 'static,
	) -> Result<T, Error> {
		self.run(|daemon| {
			daemon.check_running()?;
			work(daemon)
		})
		.await
	}
}

impl Server<Link> for Service {
	async fn mount(&self, _from: Address, name: String, dir: String) -> Result<Mounted, Error> {
		self.change(move |d| d.create_and_mount(&name, dir.as_ref()))
			.await
	}

	async fn fork(
		&self,
		_from: Address,
		parent: String,
		name: String,
		dir: Option<String>,
	) -> Result<Mounted, Error> {
		self.change(move |d| d.fork(&parent, &name, dir.as_deref().map(Path::new)))
			.await
	}

	async fn unmount(&self, _from: Address, name: String) -> Result<(), Error> {
		self.change(move |d| d.unmount(&name, false)).await
	}

	async fn remove(&self, _from: Address, name: String) -> Result<(), Error> {
		self.change(move |d| d.remove(&name)).await
	}

	async fn flush(&self, _from: Address, name: Option<String>) -> Result<bool, Error> {
		self.change(move |d| match name {
			Some(name) => d.try_flush(&name),
			None => d.flush_all(),
		})
		.await
	}

	async fn gc(&self, _from: Address) -> Result<Collected, Error> {
		self.change(|d| d.collect()).await
	}

	async fn usage(&self, _from: Address) -> Result<Usage, Error> {
		self.run(|d| Ok(d.usage())).await
	}

	async fn mounts(&self, _from: Address) -> Result<Stream<Vec<LiveMount>, Error>, Error> {
		let (stream, sink) = Stream::channel();
		let mut live = self.daemon.live();
		tokio::spawn(async move {
			loop {
				sink.push(live.borrow_and_update().clone());
				tokio::select! {
					changed = live.changed() => if changed.is_err() {
						return;
					},
					() = sink.closed() => return,
				}
			}
		});
		Ok(stream)
	}

	async fn stop(&self, from: Address) -> Result<(), Error> {
		self.change(|d| d.release_and_stop()).await?;
		let left = unreachable(self.rpc.reachability(), from);
		tokio::spawn(async move {
			let _ = timeout(LAST_ANSWER, left).await;
			info!("stopped");
			process::exit(0);
		});
		Ok(())
	}
}

#[derive(Debug, thiserror::Error)]
enum AcceptError {
	#[error(transparent)]
	Hello(#[from] HelloError),
	#[error(transparent)]
	Link(#[from] AddLinkError<Address>),
}

async fn accept(rpc: Rpc<Link>, stream: UnixStream, id: u64) -> Result<(), AcceptError> {
	let methods = Methods::new().trusted();
	let link = hello::accept(from_socket(stream), &methods, &Address::Daemon, |_, _| {
		Ok(Address::Client(id))
	})
	.await?;
	rpc.add_link(link, Rtt(0))?;
	Ok(())
}

pub async fn serve(daemon: Arc<Daemon>, listener: UnixListener) {
	let rpc = Rpc::<Link>::new(Address::Daemon);
	Service {
		daemon,
		rpc: rpc.clone(),
	}
	.register_endpoints(&rpc);

	let mut events = rpc.reachability();
	let all = rpc.clone();
	tokio::spawn(async move {
		while let Some((client, reachability)) = events.recv().await {
			if reachability == Reachability::Unreachable {
				all.forget(client);
			}
		}
	});

	for id in 0.. {
		let Ok((stream, _)) = listener.accept().await else {
			continue;
		};
		let rpc = rpc.clone();
		tokio::spawn(async move {
			if let Err(e) = accept(rpc, stream, id).await {
				warn!("answering a client: {e}");
			}
		});
	}
}
