use std::path::PathBuf;

use bifrostlink::{AddressT, Config, Reachability};
use clap::Subcommand;
use tokio::sync::mpsc::UnboundedReceiver;

use crate::pds;

#[allow(
	dead_code,
	non_camel_case_types,
	non_snake_case,
	unused_imports,
	unused_parens,
	unused_variables,
	clippy::all
)]
mod generated {
	include!(concat!(env!("OUT_DIR"), "/cachefs/mod.rs"));
}

pub use generated::cachefs::{
	Collected, Error, Failed, LiveMount, Mounted, NotEmpty, Stopping, StoreUsage, Usage,
	WorkspaceUsage, Written, service,
};

#[derive(Clone, Hash, PartialEq, Eq, Debug)]
pub enum Address {
	Daemon,
	Client(u64),
}

impl AddressT for Address {
	fn encode(&self, output: &mut pds::Output) -> pds::Result<()> {
		match self {
			Address::Daemon => output.write(&[0]),
			Address::Client(id) => {
				output.write(&[1]);
				output.write(&id.to_be_bytes());
			}
		}
		Ok(())
	}

	fn decode(input: &mut pds::Input<'_>) -> pds::Result<Self> {
		match input.read()? {
			0 => Ok(Address::Daemon),
			1 => Ok(Address::Client(u64::from_be_bytes(input.exact()?))),
			_ => Err(pds::NoArmMatched {}.into()),
		}
	}
}

pub struct Link;

impl Config for Link {
	type Address = Address;

	fn export_route(_: &Address, _: &Address, _: &Address, _: &[Address]) -> bool {
		false
	}
}

pub async fn unreachable(mut events: UnboundedReceiver<(Address, Reachability)>, peer: Address) {
	let lost = (peer, Reachability::Unreachable);
	while events.recv().await.is_some_and(|event| event != lost) {}
}

#[derive(Debug, Subcommand)]
pub enum Command {
	/// Mount a workspace on an empty directory, creating the workspace if there is none
	Mount { name: String, dir: PathBuf },
	/// Make a new workspace that starts with everything the parent has now, and mount it on the
	/// directory if one is given
	Fork {
		parent: String,
		name: String,
		dir: Option<PathBuf>,
	},
	/// Unmount a workspace and keep it
	Unmount { name: String },
	/// Unmount a workspace and delete it
	Remove { name: String },
	/// Move the upper layer of a workspace, or of all, into the chunk store
	Flush { name: Option<String> },
	/// Delete chunks that no workspace uses
	Gc,
	/// Sizes of the workspaces and of the store
	Usage,
	/// Stop the daemon, unless a mount is in use; the next one mounts the same workspaces
	Stop,
}
