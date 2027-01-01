mod format;
#[cfg(target_os = "linux")]
mod linux;
mod record;

mod pds {
	pub use pds_bytes_runtime::*;
}
mod pds_native {
	pub use pds_bytes_runtime::natives::{pds_bool, pds_u8, pds_varu64};
}

#[cfg(target_os = "linux")]
pub use linux::run;

pub use format::{Listing, Trace, VERSION, decode};
pub use record::Recorder;

#[derive(Debug, thiserror::Error)]
pub enum Error {
	#[error("{0} failed: {1}")]
	System(&'static str, std::io::Error),
	#[error("the command has a NUL in it")]
	Nul(#[from] std::ffi::NulError),
	#[error("the trace could not be encoded: {0}")]
	Encode(String),
	#[error("process {0} makes system calls of another architecture, which are not followed")]
	Foreign(i32),
}
