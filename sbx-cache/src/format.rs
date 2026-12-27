use std::io;

use crate::{
	cache::invalid,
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
	include!(concat!(env!("OUT_DIR"), "/cache/mod.rs"));
}

pub use generated::*;

pub fn encode(write: impl FnOnce(&mut Output) -> BytesResult<()>) -> io::Result<Vec<u8>> {
	let mut output = Output::new();
	write(&mut output).map_err(invalid)?;
	Ok(output.into_inner())
}

pub fn decode<'i, T>(
	bytes: &'i [u8],
	read: impl FnOnce(&mut Input<'i>) -> BytesResult<T>,
) -> io::Result<T> {
	let mut input = Input::new(bytes);
	let value = read(&mut input).map_err(invalid)?;
	if input.remaining() != 0 {
		return Err(invalid("bytes after the end"));
	}
	Ok(value)
}
