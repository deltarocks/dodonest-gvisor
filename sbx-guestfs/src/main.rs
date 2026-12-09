use std::io::Write;
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};
use sbx_guestfs::layout::{self, Event, Layout};
use sbx_guestfs::share::{self, ShareSpec};
use sbx_guestfs::{owned, volume};

#[derive(Parser)]
#[command(version, about = "Guest side of sbx file sharing: share mapping, bind links, VM-owned directories")]
struct Cli {
	#[command(subcommand)]
	command: Command,
}

#[derive(Subcommand)]
enum Command {
	Map(ShareArgs),
	Unmap(ShareArgs),
	Apply(LayoutArgs),
	Remove(LayoutArgs),
	Watch {
		#[command(flatten)]
		layout: LayoutArgs,
		#[arg(long)]
		apply: bool,
		#[arg(long, default_value_t = 1000)]
		poll_ms: u64,
		#[arg(long, default_value_t = layout::SHARE_CHECK.as_millis() as u64)]
		share_check_ms: u64,
		#[arg(long)]
		seconds: Option<u64>,
	},
	PrepareVolume {
		#[arg(long)]
		drive: char,
	},
	Read {
		path: PathBuf,
	},
	Stat {
		path: PathBuf,
	},
	#[cfg(windows)]
	Api,
}

#[derive(Args)]
struct ShareArgs {
	#[arg(long)]
	server: String,
	#[arg(long)]
	share: String,
	#[arg(long, default_value_t = 445)]
	port: u16,
	#[arg(long)]
	user: String,
	#[arg(long)]
	mount: Option<String>,
}

impl ShareArgs {
	fn spec(self, secret: String) -> ShareSpec {
		ShareSpec { server: self.server, share: self.share, port: self.port, user: self.user, secret, mount: self.mount }
	}
}

#[derive(Args)]
struct LayoutArgs {
	#[arg(long)]
	root: PathBuf,
	#[arg(long)]
	backing: PathBuf,
	#[arg(long = "owned")]
	owned: Vec<String>,
	#[arg(long)]
	local: Option<PathBuf>,
}

impl From<LayoutArgs> for Layout {
	fn from(a: LayoutArgs) -> Self {
		Layout { root: a.root, backing: a.backing, owned: a.owned, local: a.local }
	}
}

fn print(value: &impl serde::Serialize) -> Result<()> {
	let mut out = std::io::stdout().lock();
	serde_json::to_writer(&mut out, value)?;
	writeln!(out)?;
	out.flush()?;
	Ok(())
}

fn failed(what: &str, error: anyhow::Error) -> Result<()> {
	print(&share::failure(what, &error))?;
	Err(error)
}

fn main() -> Result<()> {
	match Cli::parse().command {
		Command::Map(args) => {
			let mapped = std::env::var("SBX_GUESTFS_SECRET")
				.context("reading SBX_GUESTFS_SECRET")
				.and_then(|secret| share::map(&args.spec(secret)));
			match mapped {
				Ok(root) => print(&serde_json::json!({ "mapped": root }))?,
				Err(e) => return failed("map", e),
			}
		}
		Command::Unmap(args) => match share::unmap(&args.spec(String::new())) {
			Ok(()) => print(&serde_json::json!({ "unmapped": true }))?,
			Err(e) => return failed("unmap", e),
		},
		Command::Apply(args) => {
			let applied = layout::apply(&args.into())?;
			print(&Event::from(applied))?;
		}
		Command::Remove(args) => {
			let removed = layout::remove(&args.into())?;
			print(&serde_json::json!({ "removed": removed }))?;
		}
		Command::Watch { layout: args, apply, poll_ms, share_check_ms, seconds } => {
			let layout: Layout = args.into();
			let (tx, rx) = mpsc::channel();
			let watch =
				layout::watch(layout, tx, Duration::from_millis(poll_ms), Duration::from_millis(share_check_ms), apply)?;
			let mapped = watch.mapped();
			std::thread::spawn(move || {
				for line in std::io::stdin().lines() {
					match line {
						Ok(line) if layout::announces_map(&line) => mapped.notify(),
						Ok(_) => {}
						Err(_) => break,
					}
				}
			});
			let deadline = seconds.map(|s| Instant::now() + Duration::from_secs(s));
			loop {
				let timeout = match deadline {
					Some(d) => match d.checked_duration_since(Instant::now()) {
						Some(left) => left,
						None => break,
					},
					None => Duration::from_secs(3600),
				};
				match rx.recv_timeout(timeout) {
					Ok(event) => print(&event)?,
					Err(mpsc::RecvTimeoutError::Timeout) => {}
					Err(mpsc::RecvTimeoutError::Disconnected) => bail!("the watcher stopped"),
				}
			}
		}
		Command::PrepareVolume { drive } => {
			print(&volume::prepare(drive)?)?;
		}
		Command::Read { path } => {
			std::io::stdout().lock().write_all(&owned::read(&path)?)?;
		}
		Command::Stat { path } => {
			print(&owned::stat(&path)?)?;
		}
		#[cfg(windows)]
		Command::Api => {
			print(&serde_json::json!({ "api": sbx_guestfs::layout::api()? }))?;
		}
	}
	Ok(())
}
