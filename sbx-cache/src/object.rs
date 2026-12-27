use std::{
	fs::{self, File},
	io,
	path::{Path, PathBuf},
	sync::{
		Arc, OnceLock,
		atomic::{AtomicBool, AtomicU64, Ordering},
	},
};

use crate::chunks::ChunkList;

pub struct Object {
	pub id: u64,
	pub file: File,
	pub frozen: AtomicBool,
	pub chunks: OnceLock<Arc<ChunkList>>,
	path: PathBuf,
	keep: Arc<AtomicBool>,
}

impl Drop for Object {
	fn drop(&mut self) {
		if !self.keep.load(Ordering::Acquire) {
			let _ = fs::remove_file(&self.path);
		}
	}
}

pub struct Objects {
	dir: PathBuf,
	next: AtomicU64,
	keep: Arc<AtomicBool>,
}

impl Objects {
	pub fn open(root: &Path) -> io::Result<Self> {
		let dir = root.join("objects");
		for shard in 0..=255u8 {
			fs::create_dir_all(dir.join(format!("{shard:02x}")))?;
		}
		let this = Self {
			dir,
			next: AtomicU64::new(0),
			keep: Arc::new(AtomicBool::new(false)),
		};
		let next = this.list()?.iter().map(|(id, _)| id + 1).max().unwrap_or(0);
		this.next.store(next, Ordering::Relaxed);
		Ok(this)
	}

	fn path(&self, id: u64) -> PathBuf {
		self.dir.join(format!("{:02x}/{id:016x}", id as u8))
	}

	pub fn list(&self) -> io::Result<Vec<(u64, PathBuf)>> {
		let mut out = Vec::new();
		for shard in fs::read_dir(&self.dir)? {
			for entry in fs::read_dir(shard?.path())? {
				let entry = entry?;
				let id = entry
					.file_name()
					.to_str()
					.and_then(|s| u64::from_str_radix(s, 16).ok());
				if let Some(id) = id {
					out.push((id, entry.path()));
				}
			}
		}
		Ok(out)
	}

	pub fn create(&self) -> io::Result<Object> {
		let id = self.next.fetch_add(1, Ordering::Relaxed);
		let path = self.path(id);
		let file = File::options()
			.read(true)
			.write(true)
			.create_new(true)
			.open(&path)?;
		Ok(self.object(id, path, file, false))
	}

	pub fn load(&self, id: u64) -> io::Result<Object> {
		let path = self.path(id);
		let file = File::options().read(true).write(true).open(&path)?;
		Ok(self.object(id, path, file, true))
	}

	fn object(&self, id: u64, path: PathBuf, file: File, frozen: bool) -> Object {
		Object {
			id,
			file,
			frozen: AtomicBool::new(frozen),
			chunks: OnceLock::new(),
			path,
			keep: self.keep.clone(),
		}
	}

	pub fn keep(&self) {
		self.keep.store(true, Ordering::Release);
	}
}
