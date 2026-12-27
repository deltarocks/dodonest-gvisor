use std::{
	collections::{BTreeMap, HashMap, HashSet},
	error::Error,
	fs::{self, File},
	io::{self, Write},
	path::{Path, PathBuf},
	sync::{
		Arc, Mutex, RwLock,
		atomic::{AtomicU64, Ordering},
	},
};

use rustix::io::Errno;

use crate::{
	chunks::{ChunkStore, Collected, pack_dir},
	object::Objects,
	tree::{Time, Tree},
	workspace::{Progress, Workspace, flushed_tree},
};

pub type GcReport = Collected;

pub fn invalid(e: impl Into<Box<dyn Error + Send + Sync>>) -> io::Error {
	io::Error::new(io::ErrorKind::InvalidData, e)
}

pub fn sync_dir(dir: &Path) -> io::Result<()> {
	File::open(dir)?.sync_all()
}

pub fn replace(path: &Path, data: &[u8]) -> io::Result<()> {
	let new = path.with_extension("new");
	let mut file = File::create(&new)?;
	file.write_all(data)?;
	file.sync_all()?;
	fs::rename(&new, path)?;
	sync_dir(path.parent().unwrap_or(Path::new(".")))
}

pub struct Shared {
	pub boot: String,
	pub chunks: ChunkStore,
	pub objects: Objects,
	pub object_written: AtomicU64,
	pub object_nanos: AtomicU64,
	pub log_written: AtomicU64,
}

#[derive(Debug, Clone, Copy)]
pub struct StoreUsage {
	pub chunks: usize,
	pub packs: usize,
	pub pack_bytes: u64,
	pub object_written: u64,
	pub object_write_nanos: u64,
	pub log_written: u64,
	pub pack_written: u64,
}

pub struct Cache {
	dir: PathBuf,
	shared: Arc<Shared>,
	spaces: RwLock<BTreeMap<String, Arc<Workspace>>>,
	membership: Mutex<()>,
	maintenance: Mutex<()>,
	_lock: File,
}

fn valid_workspace(name: &str) -> io::Result<()> {
	let plain = |c: char| c.is_ascii_alphanumeric() || "._-".contains(c);
	if name.is_empty() || name.len() > 200 || name.starts_with('.') || !name.chars().all(plain) {
		return Err(io::Error::new(
			io::ErrorKind::InvalidInput,
			"a workspace name takes letters, digits, '.', '_' and '-'",
		));
	}
	Ok(())
}

impl Cache {
	pub fn open(root: &Path) -> io::Result<(Self, Vec<(String, io::Error)>)> {
		let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
		Self::open_with_boot(root, boot)
	}

	pub fn open_with_boot(
		root: &Path,
		boot: String,
	) -> io::Result<(Self, Vec<(String, io::Error)>)> {
		let dir = root.join("workspaces");
		fs::create_dir_all(&dir)?;
		let lock = File::create(root.join("lock"))?;
		lock.try_lock()?;
		let (chunks, damaged) = ChunkStore::open(pack_dir(root))?;
		let shared = Arc::new(Shared {
			boot,
			chunks,
			objects: Objects::open(root)?,
			object_written: AtomicU64::new(0),
			object_nanos: AtomicU64::new(0),
			log_written: AtomicU64::new(0),
		});
		let mut spaces = BTreeMap::new();
		let mut lost: Vec<_> = damaged
			.into_iter()
			.map(|e| ("the store".to_owned(), e))
			.collect();
		let mut loaded = HashMap::new();
		for entry in fs::read_dir(&dir)? {
			let path = entry?.path();
			let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
				continue;
			};
			if name.starts_with('.') {
				fs::remove_dir_all(&path)?;
				continue;
			}
			let name = name.to_owned();
			let (space, reason) = Workspace::open(path, name.clone(), shared.clone(), &mut loaded)?;
			spaces.insert(name.clone(), Arc::new(space));
			lost.extend(reason.map(|e| (name, e)));
		}
		for (id, path) in shared.objects.list()? {
			if !loaded.contains_key(&id) {
				fs::remove_file(path)?;
			}
		}
		let cache = Self {
			dir,
			shared,
			spaces: RwLock::new(spaces),
			membership: Mutex::new(()),
			maintenance: Mutex::new(()),
			_lock: lock,
		};
		Ok((cache, lost))
	}

	pub fn workspaces(&self) -> Vec<Arc<Workspace>> {
		self.spaces.read().unwrap().values().cloned().collect()
	}

	pub fn workspace(&self, name: &str) -> io::Result<Arc<Workspace>> {
		self.spaces
			.read()
			.unwrap()
			.get(name)
			.cloned()
			.ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("no workspace {name}")))
	}

	pub fn create(&self, name: &str) -> io::Result<Arc<Workspace>> {
		let _membership = self.membership.lock().unwrap();
		self.add(name, |_| Ok((Tree::new(Time::now()), None)))
	}

	pub fn fork(&self, parent: &str, name: &str) -> io::Result<Arc<Workspace>> {
		let _membership = self.membership.lock().unwrap();
		let parent = self.workspace(parent)?;
		self.add(name, |_| {
			let flushed = parent.head.lock().unwrap().flushed.clone();
			Ok((parent.freeze(), flushed))
		})
	}

	fn add(
		&self,
		name: &str,
		base: impl FnOnce(&str) -> io::Result<(Tree, Option<crate::chunks::ChunkList>)>,
	) -> io::Result<Arc<Workspace>> {
		valid_workspace(name)?;
		if self.spaces.read().unwrap().contains_key(name) {
			return Err(Errno::EXIST.into());
		}
		let (tree, flushed) = base(name)?;
		let space = Arc::new(Workspace::create(
			self.dir.join(name),
			name.to_owned(),
			self.shared.clone(),
			tree,
			flushed,
		)?);
		self.spaces
			.write()
			.unwrap()
			.insert(name.to_owned(), space.clone());
		Ok(space)
	}

	pub fn remove(&self, name: &str) -> io::Result<()> {
		let _maintenance = self.maintenance.lock().unwrap();
		let _membership = self.membership.lock().unwrap();
		self.workspace(name)?;
		let gone = self.dir.join(format!(".gone-{name}"));
		fs::rename(self.dir.join(name), &gone)?;
		self.spaces.write().unwrap().remove(name);
		fs::remove_dir_all(gone)
	}

	pub fn flush(&self, name: &str) -> io::Result<bool> {
		self.flush_with(name, &|_, _| ())
	}

	pub fn flush_with(&self, name: &str, progress: Progress<'_>) -> io::Result<bool> {
		let _maintenance = self.maintenance.lock().unwrap();
		self.workspace(name)?.flush(progress)
	}

	pub fn collect(&self) -> io::Result<GcReport> {
		let _maintenance = self.maintenance.lock().unwrap();
		let mut live = HashSet::new();
		{
			let _membership = self.membership.lock().unwrap();
			for space in self.workspaces() {
				let flushed = space.head.lock().unwrap().flushed.clone();
				if let Some(list) = &flushed {
					live.extend(list.refs().iter().map(|r| r.hash));
					for list in flushed_tree(&self.shared, list)?.chunk_lists() {
						live.extend(list.refs().iter().map(|r| r.hash));
					}
				}
				for list in space.state.lock().unwrap().tree.chunk_lists() {
					live.extend(list.refs().iter().map(|r| r.hash));
				}
			}
		}
		self.shared.chunks.collect(&live)
	}

	pub fn usage(&self) -> StoreUsage {
		let (chunks, packs, pack_bytes) = self.shared.chunks.usage();
		StoreUsage {
			chunks,
			packs,
			pack_bytes,
			object_written: self.shared.object_written.load(Ordering::Relaxed),
			object_write_nanos: self.shared.object_nanos.load(Ordering::Relaxed),
			log_written: self.shared.log_written.load(Ordering::Relaxed),
			pack_written: self.shared.chunks.written.load(Ordering::Relaxed),
		}
	}
}

impl Drop for Cache {
	fn drop(&mut self) {
		self.shared.objects.keep();
	}
}
