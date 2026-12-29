mod client;
mod daemon;
mod error;
mod fs;
mod mountpoint;
mod namespace;
mod protocol;
mod server;
mod write_back;

mod pds {
	pub use bifrostlink::pds::*;
}
mod pds_native {
	pub use bifrostlink::pds_native::*;
}

use std::{io, path::PathBuf, process::ExitCode, time::Duration};

use clap::{Parser, Subcommand};
use goodlog_subscriber::{LogOpts, setup_logging};
use tokio::runtime;

use crate::protocol::Command;

#[cfg(target_env = "musl")]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[derive(Parser)]
#[command(version, about = "Workspace caches on a shared chunk store")]
struct Args {
	/// Where the daemon keeps its data and its socket
	#[arg(long, env = "SBX_CACHEFS_STATE")]
	state: Option<PathBuf>,
	#[command(subcommand)]
	action: Action,
}

#[derive(Subcommand)]
enum Action {
	/// Serve the workspaces until SIGTERM
	Daemon {
		/// Flush a workspace once it wrote this many MiB and pauses, or 8 times as many
		#[arg(long, default_value_t = 4096)]
		upper_limit: u64,
		/// Flush a workspace this many seconds after its last write
		#[arg(long, default_value_t = 60)]
		idle: u64,
		/// Threads per mount
		#[arg(long, default_value_t = 8)]
		threads: usize,
		/// Stop as on SIGTERM when standard input closes, so that the daemon ends with the program
		/// that started it
		#[arg(long)]
		attached: bool,
		#[command(flatten)]
		log: LogOpts,
	},
	#[command(name = write_back::COMMAND, hide = true)]
	WriteBack,
	#[command(name = mountpoint::COMMAND, hide = true)]
	Swap { one: PathBuf, other: PathBuf },
	#[command(flatten)]
	Client(Command),
}

#[derive(Debug, thiserror::Error)]
enum Error {
	#[error("--state or SBX_CACHEFS_STATE is needed")]
	NoState,
	#[error("setting up the log: {0}")]
	Logging(String),
	#[error("starting the client: {0}")]
	Runtime(io::Error),
	#[error("{0}")]
	Swap(io::Error),
	#[error(transparent)]
	WriteBack(#[from] write_back::Error),
	#[error(transparent)]
	Daemon(#[from] error::Error),
	#[error(transparent)]
	Client(#[from] client::Error),
}

fn main() -> ExitCode {
	match run() {
		Ok(()) => ExitCode::SUCCESS,
		Err(e) => {
			eprintln!("Error: {e}");
			ExitCode::FAILURE
		}
	}
}

fn run() -> Result<(), Error> {
	let args = Args::parse();
	match &args.action {
		Action::WriteBack => return Ok(write_back::run()?),
		Action::Swap { one, other } => return mountpoint::run(one, other).map_err(Error::Swap),
		_ => {}
	}
	let state = args.state.ok_or(Error::NoState)?;
	match args.action {
		Action::WriteBack | Action::Swap { .. } => Ok(()),
		Action::Daemon {
			upper_limit,
			idle,
			threads,
			attached,
			log,
		} => {
			setup_logging(&log).map_err(|e| Error::Logging(format!("{e:#}")))?;
			Ok(daemon::run(
				&state,
				daemon::Options {
					upper_limit: upper_limit * 1024 * 1024,
					idle: Duration::from_secs(idle),
					threads,
					attached,
				},
			)?)
		}
		Action::Client(command) => {
			let runtime = runtime::Builder::new_current_thread()
				.enable_all()
				.build()
				.map_err(Error::Runtime)?;
			Ok(runtime.block_on(client::request(&state, command))?)
		}
	}
}
