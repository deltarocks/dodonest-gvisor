use std::{
	collections::{HashMap, HashSet},
	fs::{self, File},
	io::{self, Read},
	num::NonZeroUsize,
	os::unix::fs::FileExt,
	path::{Path, PathBuf},
	sync::{
		Arc, Mutex, RwLock,
		atomic::{AtomicU64, Ordering},
	},
};

use fastcdc::v2020::StreamCDC;
use lru::LruCache;

use crate::{
	cache::{invalid, sync_dir},
	format::{self, ChunkRef, Record, Trailer, records, trailer},
};

const MIN_CHUNK: usize = 8 * 1024;
const AVG_CHUNK: usize = 32 * 1024;
const MAX_CHUNK: usize = 128 * 1024;
const LEVEL: i32 = 3;
const PACK_SIZE: u64 = 256 * 1024 * 1024;
const SMALL_PACK: u64 = 16 * 1024 * 1024;
const SMALL_PACKS: usize = 8;
const CACHED_CHUNKS: usize = 1024;
const MAGIC: [u8; 8] = *b"SBXPACK1";
const TRAILER: u64 = 8 + 32 + 8;

pub type Hash = [u8; 32];

#[derive(Clone, Debug, Default)]
pub struct ChunkList {
	refs: Vec<ChunkRef>,
	starts: Vec<u64>,
	size: u64,
}

impl From<Vec<ChunkRef>> for ChunkList {
	fn from(refs: Vec<ChunkRef>) -> Self {
		let mut size = 0;
		let starts = refs
			.iter()
			.map(|r| {
				let start = size;
				size += u64::from(r.len);
				start
			})
			.collect();
		Self { refs, starts, size }
	}
}

impl ChunkList {
	pub fn size(&self) -> u64 {
		self.size
	}

	pub fn refs(&self) -> &[ChunkRef] {
		&self.refs
	}
}

struct Pack {
	path: PathBuf,
	file: File,
	size: u64,
	data: u64,
}

#[derive(Clone)]
struct Location {
	pack: Arc<Pack>,
	offset: u64,
	stored: u32,
	len: u32,
}

pub struct ChunkStore {
	dir: PathBuf,
	index: RwLock<HashMap<Hash, Location>>,
	cache: Mutex<LruCache<Hash, Arc<Vec<u8>>>>,
	next: AtomicU64,
	pub written: AtomicU64,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct Collected {
	pub removed_chunks: usize,
	pub removed_packs: usize,
	pub rewritten_packs: usize,
	pub freed: u64,
}

impl ChunkStore {
	pub fn open(dir: PathBuf) -> io::Result<(Self, Vec<io::Error>)> {
		fs::create_dir_all(&dir)?;
		let mut index = HashMap::new();
		let mut paths = Vec::new();
		let mut damaged = Vec::new();
		let mut next = 0;
		for entry in fs::read_dir(&dir)? {
			let path = entry?.path();
			let id = path
				.file_stem()
				.and_then(|s| s.to_str())
				.and_then(|s| u64::from_str_radix(s, 16).ok());
			let Some(id) = id else { continue };
			next = next.max(id + 1);
			if path.extension().is_none_or(|e| e != "pack") {
				fs::remove_file(&path)?;
				continue;
			}
			let (pack, records) = match open_pack(path.clone()) {
				Ok(opened) => opened,
				Err(e) if e.kind() == io::ErrorKind::InvalidData => {
					fs::remove_file(&path)?;
					damaged.push(e);
					continue;
				}
				Err(e) => return Err(e),
			};
			let pack = Arc::new(pack);
			paths.push(pack.path.clone());
			for r in records {
				index.insert(
					r.hash,
					Location {
						pack: pack.clone(),
						offset: r.offset,
						stored: r.stored,
						len: r.len,
					},
				);
			}
		}
		let used = packs(&index);
		for path in paths.iter().filter(|p| !used.contains_key(*p)) {
			fs::remove_file(path)?;
		}
		let store = Self {
			dir,
			index: RwLock::new(index),
			cache: Mutex::new(LruCache::new(NonZeroUsize::new(CACHED_CHUNKS).unwrap())),
			next: AtomicU64::new(next),
			written: AtomicU64::new(0),
		};
		Ok((store, damaged))
	}

	pub fn has(&self, list: &ChunkList) -> bool {
		let index = self.index.read().unwrap();
		list.refs.iter().all(|r| index.contains_key(&r.hash))
	}

	pub fn batch(&self) -> Batch<'_> {
		Batch {
			store: self,
			state: Mutex::default(),
		}
	}

	pub fn chunk(&self, chunk: &ChunkRef) -> io::Result<Arc<Vec<u8>>> {
		if let Some(data) = self.cache.lock().unwrap().get(&chunk.hash) {
			return Ok(data.clone());
		}
		let location = self
			.index
			.read()
			.unwrap()
			.get(&chunk.hash)
			.cloned()
			.ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "chunk is not in the store"))?;
		let mut stored = vec![0; location.stored as usize];
		location
			.pack
			.file
			.read_exact_at(&mut stored, location.offset)?;
		let data = if location.stored == location.len {
			stored
		} else {
			zstd::bulk::decompress(&stored, location.len as usize)?
		};
		if *blake3::hash(&data).as_bytes() != chunk.hash {
			return Err(invalid(format!(
				"damaged chunk in {}",
				location.pack.path.display()
			)));
		}
		let data = Arc::new(data);
		self.cache.lock().unwrap().put(chunk.hash, data.clone());
		Ok(data)
	}

	pub fn read(&self, list: &ChunkList, offset: u64, size: usize) -> io::Result<Vec<u8>> {
		let end = list.size.min(offset.saturating_add(size as u64));
		let mut out = Vec::with_capacity(end.saturating_sub(offset) as usize);
		let mut at = offset;
		let mut i = list.starts.partition_point(|&s| s <= offset).max(1) - 1;
		while at < end {
			let data = self.chunk(&list.refs[i])?;
			let from = (at - list.starts[i]) as usize;
			let to = data.len().min((end - list.starts[i]) as usize);
			out.extend_from_slice(&data[from..to]);
			at = list.starts[i] + to as u64;
			i += 1;
		}
		Ok(out)
	}

	pub fn usage(&self) -> (usize, usize, u64) {
		let index = self.index.read().unwrap();
		let packs = packs(&index);
		(
			index.len(),
			packs.len(),
			packs.values().map(|p| p.0.size).sum(),
		)
	}

	pub fn collect(&self, live: &HashSet<Hash>) -> io::Result<Collected> {
		let mut report = Collected::default();
		let used = {
			let index = self.index.read().unwrap();
			report.removed_chunks = index.keys().filter(|h| !live.contains(*h)).count();
			let mut used = packs(&index);
			for (hash, location) in index.iter() {
				if live.contains(hash) {
					used.get_mut(&location.pack.path).unwrap().1 += u64::from(location.stored);
				}
			}
			used
		};
		let small = used.values().filter(|(p, _)| p.size < SMALL_PACK).count();
		let doomed: HashMap<_, _> = used
			.into_iter()
			.filter(|(_, (pack, live))| {
				*live * 10 < pack.data * 7 || (pack.size < SMALL_PACK && small > SMALL_PACKS)
			})
			.collect();
		let before: u64 = doomed.values().map(|(p, _)| p.size).sum();
		let written = self.written.load(Ordering::Relaxed);

		let batch = self.batch();
		let moved: Vec<_> = self
			.index
			.read()
			.unwrap()
			.iter()
			.filter(|(hash, l)| live.contains(*hash) && doomed.contains_key(&l.pack.path))
			.map(|(hash, l)| (*hash, l.clone()))
			.collect();
		for (hash, l) in moved {
			let mut stored = vec![0; l.stored as usize];
			l.pack.file.read_exact_at(&mut stored, l.offset)?;
			batch.append(hash, &stored, l.len)?;
		}
		batch.commit()?;

		self.index
			.write()
			.unwrap()
			.retain(|hash, l| live.contains(hash) && !doomed.contains_key(&l.pack.path));
		let mut cache = self.cache.lock().unwrap();
		let dead: Vec<_> = cache
			.iter()
			.map(|(h, _)| *h)
			.filter(|h| !live.contains(h))
			.collect();
		for hash in dead {
			cache.pop(&hash);
		}
		drop(cache);
		for (path, (_, live)) in &doomed {
			fs::remove_file(path)?;
			if *live == 0 {
				report.removed_packs += 1;
			} else {
				report.rewritten_packs += 1;
			}
		}
		sync_dir(&self.dir)?;
		report.freed = before.saturating_sub(self.written.load(Ordering::Relaxed) - written);
		Ok(report)
	}
}

fn packs(index: &HashMap<Hash, Location>) -> HashMap<PathBuf, (Arc<Pack>, u64)> {
	let mut packs = HashMap::new();
	for l in index.values() {
		if !packs.contains_key(&l.pack.path) {
			packs.insert(l.pack.path.clone(), (l.pack.clone(), 0));
		}
	}
	packs
}

fn open_pack(path: PathBuf) -> io::Result<(Pack, Vec<Record>)> {
	let damaged = || invalid(format!("damaged pack {}", path.display()));
	let file = File::open(&path)?;
	let size = file.metadata()?.len();
	let end = size.checked_sub(TRAILER).ok_or_else(damaged)?;
	let mut last = [0; TRAILER as usize];
	file.read_exact_at(&mut last, end)?;
	let last = format::decode(&last, trailer::deserialize)?;
	let start = end.checked_sub(last.len).ok_or_else(damaged)?;
	let mut table = vec![0; last.len as usize];
	file.read_exact_at(&mut table, start)?;
	if last.magic != MAGIC || *blake3::hash(&table).as_bytes() != last.hash {
		return Err(damaged());
	}
	let records = format::decode(&table, records::deserialize).map_err(|_| damaged())?;
	let pack = Pack {
		path,
		file,
		size,
		data: start,
	};
	Ok((pack, records))
}

struct OpenPack {
	path: PathBuf,
	file: File,
	size: u64,
	records: Vec<Record>,
}

#[derive(Default)]
struct BatchState {
	known: HashSet<Hash>,
	packs: Vec<OpenPack>,
	committed: bool,
}

pub struct Batch<'a> {
	store: &'a ChunkStore,
	state: Mutex<BatchState>,
}

impl Batch<'_> {
	pub fn add(&self, data: &[u8]) -> io::Result<ChunkRef> {
		let hash = *blake3::hash(data).as_bytes();
		let chunk = ChunkRef {
			hash,
			len: data.len() as u32,
		};
		if self.store.index.read().unwrap().contains_key(&hash)
			|| self.state.lock().unwrap().known.contains(&hash)
		{
			return Ok(chunk);
		}
		let packed = zstd::bulk::compress(data, LEVEL)?;
		let stored = if packed.len() < data.len() {
			&packed
		} else {
			data
		};
		self.append(hash, stored, chunk.len)?;
		Ok(chunk)
	}

	pub fn add_stream(&self, source: impl Read) -> io::Result<ChunkList> {
		let mut refs = Vec::new();
		for chunk in StreamCDC::new(source, MIN_CHUNK, AVG_CHUNK, MAX_CHUNK) {
			refs.push(self.add(&chunk.map_err(io::Error::from)?.data)?);
		}
		Ok(refs.into())
	}

	fn append(&self, hash: Hash, stored: &[u8], len: u32) -> io::Result<()> {
		let mut state = self.state.lock().unwrap();
		if state.known.contains(&hash) {
			return Ok(());
		}
		if state.packs.last().is_none_or(|p| p.size >= PACK_SIZE) {
			let id = self.store.next.fetch_add(1, Ordering::Relaxed);
			let path = self.store.dir.join(format!("{id:016x}.tmp"));
			let file = File::options()
				.read(true)
				.write(true)
				.create_new(true)
				.open(&path)?;
			state.packs.push(OpenPack {
				path,
				file,
				size: 0,
				records: Vec::new(),
			});
		}
		let pack = state.packs.last_mut().unwrap();
		pack.file.write_all_at(stored, pack.size)?;
		pack.records.push(Record {
			hash,
			offset: pack.size,
			stored: stored.len() as u32,
			len,
		});
		pack.size += stored.len() as u64;
		state.known.insert(hash);
		Ok(())
	}

	pub fn commit(self) -> io::Result<()> {
		let mut state = self.state.lock().unwrap();
		if state.packs.is_empty() {
			return Ok(());
		}
		let mut sealed = Vec::new();
		for pack in &state.packs {
			let mut end = format::encode(|o| records::serialize(&pack.records, o))?;
			let last = Trailer {
				len: end.len() as u64,
				hash: *blake3::hash(&end).as_bytes(),
				magic: MAGIC,
			};
			end.extend(format::encode(|o| trailer::serialize(&last, o))?);
			pack.file.write_all_at(&end, pack.size)?;
			pack.file.sync_all()?;
			let path = pack.path.with_extension("pack");
			fs::rename(&pack.path, &path)?;
			sealed.push(open_pack(path)?);
		}
		sync_dir(&self.store.dir)?;
		let mut index = self.store.index.write().unwrap();
		for (pack, records) in sealed {
			self.store.written.fetch_add(pack.size, Ordering::Relaxed);
			let pack = Arc::new(pack);
			for r in records {
				index.insert(
					r.hash,
					Location {
						pack: pack.clone(),
						offset: r.offset,
						stored: r.stored,
						len: r.len,
					},
				);
			}
		}
		state.committed = true;
		Ok(())
	}
}

impl Drop for Batch<'_> {
	fn drop(&mut self) {
		let state = self.state.get_mut().unwrap_or_else(|e| e.into_inner());
		if state.committed {
			return;
		}
		for pack in &state.packs {
			let _ = fs::remove_file(&pack.path);
			let _ = fs::remove_file(pack.path.with_extension("pack"));
		}
	}
}

pub fn pack_dir(root: &Path) -> PathBuf {
	root.join("packs")
}
