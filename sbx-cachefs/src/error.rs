use std::{fmt, io, path::PathBuf, time::SystemTimeError};

use thiserror::Error;

use crate::{protocol, write_back};

pub type Result<T, E = Error> = std::result::Result<T, E>;

#[derive(Debug, Error)]
pub enum Error {
	#[error("running fusermount3: {0}")]
	StartFusermount(io::Error),
	#[error("{0}")]
	Fusermount(String),
	#[error("{} is not an absolute path", .0.display())]
	NotAbsolute(PathBuf),
	#[error("{} overlaps the state directory", .0.display())]
	Overlaps(PathBuf),
	#[error("{name} is mounted on {}", .dir.display())]
	AlreadyMounted { name: String, dir: PathBuf },
	#[error("{0} is not mounted")]
	NotMounted(String),
	#[error("{} is not empty", .0.display())]
	NotEmpty(PathBuf),
	#[error("{} is a mount already, perhaps of another office", .0.display())]
	Occupied(PathBuf),
	#[error("creating {}: {error}", .dir.display())]
	Create { dir: PathBuf, error: io::Error },
	#[error("reading {}: {error}", .dir.display())]
	Read { dir: PathBuf, error: io::Error },
	#[error("mounting on {}: {error}", .dir.display())]
	Mount { dir: PathBuf, error: io::Error },
	#[error("putting the mount in place: {0}")]
	Swap(String),
	#[error("keeping the list of mounts: {0}")]
	Record(Box<Error>),
	#[error("the daemon is stopping")]
	Stopping,
	#[error("{0}")]
	Flush(FailedFlushes),
	#[error("not flushed, and lost if the host restarts before the daemon: {0}")]
	Lost(FailedFlushes),
	#[error("opening {}, which one daemon can use: {error}", .state.display())]
	Open { state: PathBuf, error: io::Error },
	#[error(transparent)]
	WriteBack(#[from] write_back::Error),
	#[error(transparent)]
	Io(#[from] io::Error),
	#[error(transparent)]
	Json(#[from] serde_json::Error),
	#[error(transparent)]
	Clock(#[from] SystemTimeError),
}

#[derive(Debug)]
pub struct FailedFlushes(pub Vec<(String, Error)>);

impl fmt::Display for FailedFlushes {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		for (i, (name, error)) in self.0.iter().enumerate() {
			let separator = if i == 0 { "" } else { "; " };
			write!(f, "{separator}{name}: {error}")?;
		}
		Ok(())
	}
}

impl From<Error> for protocol::Error {
	fn from(e: Error) -> Self {
		match e {
			Error::NotEmpty(dir) => protocol::NotEmpty {
				dir: dir.to_string_lossy().into_owned(),
			}
			.into(),
			Error::Stopping => protocol::Stopping {}.into(),
			e => protocol::Failed {
				message: e.to_string(),
			}
			.into(),
		}
	}
}
