use crate::{
	Error,
	pds::{Input, Output},
};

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
	include!(concat!(env!("OUT_DIR"), "/trace/mod.rs"));
}

use generated::trace;
pub use generated::{Listing, Trace};

pub const VERSION: u64 = 1;

pub fn encode(trace: &Trace) -> Result<Vec<u8>, Error> {
	let mut output = Output::new();
	trace::serialize_bytes(trace, &mut output).map_err(|e| Error::Encode(e.to_string()))?;
	Ok(output.into_inner())
}

pub fn decode(bytes: &[u8]) -> Result<Trace, Error> {
	trace::deserialize_bytes(&mut Input::new(bytes)).map_err(|e| Error::Encode(e.to_string()))
}
