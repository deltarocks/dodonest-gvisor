use bifrostlink::{AddressT, Config, Reachability, pds};
use tokio::sync::mpsc::UnboundedReceiver;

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
    include!(concat!(env!("OUT_DIR"), "/acp_hook/mod.rs"));
}

pub use generated::acp_hook::{Error, Failed, hook, relay};

#[derive(Clone, Copy, Hash, PartialEq, Eq, Debug)]
pub enum Address {
    Host,
    Client(u64),
}

impl AddressT for Address {
    fn encode(&self, output: &mut pds::Output) -> pds::Result<()> {
        match self {
            Address::Host => output.write(&[0]),
            Address::Client(id) => {
                output.write(&[1]);
                output.write(&id.to_be_bytes());
            }
        }
        Ok(())
    }

    fn decode(input: &mut pds::Input<'_>) -> pds::Result<Self> {
        match input.read()? {
            0 => Ok(Address::Host),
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
