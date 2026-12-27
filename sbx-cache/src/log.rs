use std::{
	fs::{self, File},
	io,
	os::unix::fs::FileExt,
	path::{Path, PathBuf},
};

use crate::{
	cache::invalid,
	format::{self, Header, Op, header, op},
};

const HEADER: usize = 8;

pub struct Log {
	pub generation: u64,
	pub len: u64,
	file: File,
}

fn path(dir: &Path, generation: u64) -> PathBuf {
	dir.join(format!("log.{generation}"))
}

impl Log {
	pub fn create(dir: &Path, generation: u64) -> io::Result<Self> {
		let file = File::options()
			.read(true)
			.write(true)
			.create(true)
			.truncate(true)
			.open(path(dir, generation))?;
		Ok(Self {
			generation,
			len: 0,
			file,
		})
	}

	pub fn append(&mut self, op: &Op) -> io::Result<()> {
		let body = format::encode(|o| op::serialize(op, o))?;
		let head = Header {
			len: body.len() as u32,
			sum: checksum(&body),
		};
		let mut record = format::encode(|o| header::serialize(&head, o))?;
		record.extend_from_slice(&body);
		if let Err(e) = self.file.write_all_at(&record, self.len) {
			self.file.set_len(self.len)?;
			return Err(e);
		}
		self.len += record.len() as u64;
		Ok(())
	}

	pub fn replay(dir: &Path, generation: u64, mut apply: impl FnMut(Op)) -> io::Result<Self> {
		let mut generation = generation;
		loop {
			let last = !path(dir, generation + 1).exists();
			let log = path(dir, generation);
			if last && !log.exists() {
				return Self::create(dir, generation);
			}
			let bytes = fs::read(&log)?;
			let mut at = 0;
			while let Some((op, next)) = record(&bytes, at) {
				apply(op);
				at = next;
			}
			if last {
				let file = File::options().read(true).write(true).open(&log)?;
				file.set_len(at as u64)?;
				return Ok(Self {
					generation,
					len: at as u64,
					file,
				});
			}
			if at != bytes.len() {
				return Err(invalid(format!("damaged log {}", log.display())));
			}
			generation += 1;
		}
	}

	pub fn remove_before(dir: &Path, generation: u64) -> io::Result<()> {
		remove(dir, |g| g < generation)
	}

	pub fn remove_all(dir: &Path) -> io::Result<()> {
		remove(dir, |_| true)
	}
}

fn remove(dir: &Path, which: impl Fn(u64) -> bool) -> io::Result<()> {
	for entry in fs::read_dir(dir)? {
		let entry = entry?;
		let generation = entry
			.file_name()
			.to_str()
			.and_then(|n| n.strip_prefix("log."))
			.and_then(|n| n.parse().ok());
		if generation.is_some_and(&which) {
			fs::remove_file(entry.path())?;
		}
	}
	Ok(())
}

fn checksum(data: &[u8]) -> [u8; 4] {
	blake3::hash(data).as_bytes()[..4].try_into().unwrap()
}

fn record(bytes: &[u8], at: usize) -> Option<(Op, usize)> {
	let start = at + HEADER;
	let head = format::decode(bytes.get(at..start)?, header::deserialize).ok()?;
	let end = start.checked_add(head.len as usize)?;
	let body = bytes.get(start..end)?;
	if checksum(body) != head.sum {
		return None;
	}
	Some((format::decode(body, op::deserialize).ok()?, end))
}
