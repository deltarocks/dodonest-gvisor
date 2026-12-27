use std::{
	collections::BTreeMap,
	fs, io,
	os::unix::fs::PermissionsExt,
	path::Path,
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	},
	thread,
};

use sbx_cache::{Cache, Changes, Time, Workspace};

const ROOT: u64 = 1;

struct Random(u64);

impl Random {
	fn next(&mut self, below: u64) -> u64 {
		self.0 ^= self.0 << 13;
		self.0 ^= self.0 >> 7;
		self.0 ^= self.0 << 17;
		self.0 % below
	}

	fn noise(&mut self, len: usize) -> Vec<u8> {
		(0..len).map(|_| self.next(256) as u8).collect()
	}

	fn bytes(&mut self, len: usize) -> Vec<u8> {
		if self.next(3) == 0 {
			(0..len).map(|i| (i / 1000) as u8).collect()
		} else {
			self.noise(len)
		}
	}
}

#[derive(Clone, Default, PartialEq)]
struct Model {
	names: BTreeMap<Vec<u8>, usize>,
	files: Vec<(Vec<u8>, Option<Time>)>,
}

fn lookup(space: &Workspace, path: &[u8]) -> (u64, Vec<u8>, Option<u64>) {
	let mut parent = ROOT;
	let mut parts = path.split(|b| *b == b'/').peekable();
	loop {
		let part = parts.next().unwrap();
		let found = space.lookup(parent, part).unwrap().map(|a| a.ino);
		if let Some(ino) = found {
			space.forget(ino, 1);
		}
		if parts.peek().is_none() {
			return (parent, part.to_vec(), found);
		}
		parent = found.unwrap();
	}
}

fn check(space: &Workspace, model: &Model, what: &str) {
	let mut seen = Vec::new();
	for dir in ["a", "b"] {
		let (_, _, ino) = lookup(space, dir.as_bytes());
		for e in space.readdir(ino.unwrap()).unwrap() {
			if &*e.name != b"." && &*e.name != b".." {
				seen.push([dir.as_bytes(), b"/", &e.name].concat());
			}
		}
	}
	seen.sort();
	assert!(seen.iter().eq(model.names.keys()), "{what}: names");
	let mut inodes = BTreeMap::new();
	for (path, id) in &model.names {
		let ino = lookup(space, path).2.unwrap();
		assert_eq!(*inodes.entry(id).or_insert(ino), ino, "{what}: hard link");
		let attr = space.attr(ino).unwrap();
		let (data, mtime) = &model.files[*id];
		let links = model.names.values().filter(|i| *i == id).count();
		let path = String::from_utf8_lossy(path);
		assert_eq!(attr.nlink as usize, links, "{what}: {path} nlink");
		assert_eq!(attr.size as usize, data.len(), "{what}: {path} size");
		if let Some(mtime) = mtime {
			assert_eq!(attr.mtime, *mtime, "{what}: {path} mtime");
		}
		let read = space.read(ino, 0, data.len() + 1).unwrap();
		assert!(read == *data, "{what}: {path} content");
	}
}

fn step(r: &mut Random, space: &Workspace, model: &mut Model) {
	let path =
		|r: &mut Random| format!("{}/{}", ["a", "b"][r.next(2) as usize], r.next(12)).into_bytes();
	let from = path(r);
	let (parent, name, ino) = lookup(space, &from);
	let Some(ino) = ino else {
		let attr = space.create_file(parent, &name, 0o644).unwrap();
		space.forget(attr.ino, 1);
		model.files.push((Vec::new(), None));
		model.names.insert(from, model.files.len() - 1);
		return;
	};
	let id = model.names[&from];
	match r.next(10) {
		0..4 => {
			let (offsets, lens) = [(3000, 1000), (300_000, 200_000)][r.next(2) as usize];
			let offset = r.next(offsets) as usize;
			let len = 1 + r.next(lens) as usize;
			let data = r.bytes(len);
			space.write(ino, offset as u64, &data).unwrap();
			let (content, mtime) = &mut model.files[id];
			content.resize(content.len().max(offset + len), 0);
			content[offset..offset + len].copy_from_slice(&data);
			*mtime = None;
		}
		4 => {
			let size = r.next(3) * r.next(100_000);
			let changes = Changes {
				size: Some(size),
				..Changes::default()
			};
			space.set_attr(ino, changes).unwrap();
			model.files[id].0.resize(size as usize, 0);
			model.files[id].1 = None;
		}
		5 => {
			let time = Time {
				secs: r.next(2_000_000_000) as i64,
				nanos: r.next(1_000_000_000) as u32,
			};
			let changes = Changes {
				mtime: Some(time),
				..Changes::default()
			};
			space.set_attr(ino, changes).unwrap();
			model.files[id].1 = Some(time);
		}
		6 => {
			space.remove(parent, &name, false).unwrap();
			model.names.remove(&from);
		}
		7 => {
			let to = path(r);
			let (new_parent, new_name, exists) = lookup(space, &to);
			let linked = space.link(ino, new_parent, &new_name);
			assert_eq!(linked.is_err(), exists.is_some());
			if exists.is_none() {
				space.forget(ino, 1);
				model.names.insert(to, id);
			}
		}
		_ => {
			let to = path(r);
			let exchange = r.next(3) == 0;
			let (new_parent, new_name, exists) = lookup(space, &to);
			let done = space.rename(parent, &name, new_parent, &new_name, true, exchange);
			assert_eq!(done.is_err(), exchange && exists.is_none());
			if done.is_err() || exists == Some(ino) {
				return;
			}
			let old = model.names.insert(to, id);
			model.names.remove(&from);
			if exchange {
				model.names.insert(from, old.unwrap());
			}
		}
	}
}

fn run(seed: u64) {
	let dir = tempfile::tempdir().unwrap();
	let mut r = Random(seed * 0x9e37_79b9 + 1);
	let mut boot = 0;
	let open = |boot: i32| {
		Cache::open_with_boot(dir.path(), boot.to_string())
			.unwrap()
			.0
	};
	let mut cache = open(boot);
	let space = cache.create("w0").unwrap();
	for name in ["a", "b"] {
		space.mkdir(ROOT, name.as_bytes(), 0o755).unwrap();
	}
	drop(space);
	cache.flush("w0").unwrap();
	let mut live = BTreeMap::from([("w0".to_owned(), Model::default())]);
	let mut durable = live.clone();
	for i in 0..1500 {
		let names: Vec<_> = live.keys().cloned().collect();
		let name = names[r.next(names.len() as u64) as usize].clone();
		match r.next(200) {
			0..4 if live.len() < 5 => {
				let child = format!("w{}", i + 1);
				cache.fork(&name, &child).unwrap();
				live.insert(child.clone(), live[&name].clone());
				durable.insert(child, durable[&name].clone());
			}
			4..10 => {
				cache.flush(&name).unwrap();
				durable.insert(name.clone(), live[&name].clone());
			}
			10..13 => {
				cache.collect().unwrap();
			}
			13..16 => {
				drop(cache);
				cache = open(boot);
			}
			16 => {
				drop(cache);
				boot += 1;
				cache = open(boot);
				live = durable.clone();
			}
			17 if live.len() > 1 => {
				cache.remove(&name).unwrap();
				live.remove(&name);
				durable.remove(&name);
			}
			18 => {
				for (name, model) in &live {
					let what = format!("seed {seed} step {i} {name}");
					check(&cache.workspace(name).unwrap(), model, &what);
				}
			}
			_ => {
				let space = cache.workspace(&name).unwrap();
				step(&mut r, &space, live.get_mut(&name).unwrap());
			}
		}
	}
	for (name, model) in &live {
		check(
			&cache.workspace(name).unwrap(),
			model,
			&format!("seed {seed} end {name}"),
		);
	}
}

#[test]
fn random_operations_match_a_model() {
	let seeds: u64 = std::env::var("SEEDS").map_or(16, |s| s.parse().unwrap());
	let next = Arc::new(std::sync::atomic::AtomicU64::new(1));
	thread::scope(|scope| {
		for _ in 0..8 {
			scope.spawn(|| {
				loop {
					let seed = next.fetch_add(1, Ordering::Relaxed);
					if seed > seeds {
						return;
					}
					run(seed);
				}
			});
		}
	});
}

fn put(space: &Workspace, name: &str, data: &[u8]) -> u64 {
	let ino = space.create_file(ROOT, name.as_bytes(), 0o644).unwrap().ino;
	space.write(ino, 0, data).unwrap();
	space.forget(ino, 1);
	ino
}

fn stored(dir: &Path) -> u64 {
	fs::read_dir(dir.join("packs"))
		.unwrap()
		.map(|e| e.unwrap().metadata().unwrap().len())
		.sum()
}

#[test]
fn collection_keeps_what_another_workspace_uses() {
	let dir = tempfile::tempdir().unwrap();
	let (cache, _) = Cache::open(dir.path()).unwrap();
	let mut r = Random(7);
	let (shared, own) = (r.noise(3_000_000), r.noise(3_000_000));
	let parent = cache.create("parent").unwrap();
	put(&parent, "shared", &shared);
	cache.flush("parent").unwrap();
	let child = cache.fork("parent", "child").unwrap();
	put(&child, "own", &own);
	cache.flush("child").unwrap();

	parent.remove(ROOT, b"shared", false).unwrap();
	cache.flush("parent").unwrap();
	assert_eq!(cache.collect().unwrap().freed, 0);
	cache.remove("parent").unwrap();
	cache.collect().unwrap();
	for (name, data) in [("shared", &shared), ("own", &own)] {
		let ino = lookup(&child, name.as_bytes()).2.unwrap();
		assert!(child.read(ino, 0, data.len()).unwrap() == **data);
	}

	child.remove(ROOT, b"own", false).unwrap();
	cache.flush("child").unwrap();
	let before = stored(dir.path());
	assert!(cache.collect().unwrap().freed > 2_000_000);
	assert!(stored(dir.path()) + 2_000_000 < before);
	let ino = lookup(&child, b"shared").2.unwrap();
	assert!(child.read(ino, 0, shared.len()).unwrap() == shared);
}

#[test]
fn a_fork_sees_one_moment_while_the_parent_is_written() {
	let dir = tempfile::tempdir().unwrap();
	let (cache, _) = Cache::open(dir.path()).unwrap();
	let space = cache.create("w").unwrap();
	let files: Vec<_> = (0..4)
		.map(|i| put(&space, &format!("f{i}"), &[0; 100_000]))
		.collect();
	let stop = AtomicBool::new(false);
	thread::scope(|scope| {
		scope.spawn(|| {
			let mut round = 0u8;
			while !stop.load(Ordering::Relaxed) {
				round = round.wrapping_add(1);
				for ino in &files {
					space.write(*ino, 0, &[round; 100_000]).unwrap();
				}
			}
		});
		for n in 0..60 {
			let name = format!("fork{n}");
			let fork = cache.fork("w", &name).unwrap();
			if n % 3 == 0 {
				cache.flush("w").unwrap();
			}
			let read = || -> Vec<Vec<u8>> {
				files
					.iter()
					.map(|i| fork.read(*i, 0, 100_000).unwrap())
					.collect()
			};
			let first = read();
			for data in &first {
				assert!(data.iter().all(|b| *b == data[0]));
			}
			let bytes: Vec<_> = first.iter().map(|d| d[0]).collect();
			assert!(
				bytes
					.windows(2)
					.all(|w| w[0] == w[1] || w[0] == w[1].wrapping_add(1))
			);
			cache.flush(&name).unwrap();
			if n % 5 == 0 {
				cache.collect().unwrap();
			}
			assert!(read() == first);
		}
		stop.store(true, Ordering::Relaxed);
	});
}

#[test]
fn a_torn_log_keeps_every_whole_record() {
	let dir = tempfile::tempdir().unwrap();
	let (cache, _) = Cache::open(dir.path()).unwrap();
	let space = cache.create("w").unwrap();
	put(&space, "one", b"1");
	put(&space, "two", b"2");
	drop((space, cache));
	let log = dir.path().join("workspaces/w/log.0");
	let len = fs::metadata(&log).unwrap().len();
	fs::File::options()
		.write(true)
		.open(&log)
		.unwrap()
		.set_len(len - 1)
		.unwrap();
	let (cache, lost) = Cache::open(dir.path()).unwrap();
	assert!(lost.is_empty());
	let space = cache.workspace("w").unwrap();
	let one = space.lookup(ROOT, b"one").unwrap().unwrap();
	assert_eq!(space.read(one.ino, 0, 9).unwrap(), b"1");
	assert_eq!(space.lookup(ROOT, b"two").unwrap().unwrap().size, 0);
	put(&space, "three", b"3");
	drop((space, cache));
	let (cache, _) = Cache::open(dir.path()).unwrap();
	assert!(
		cache
			.workspace("w")
			.unwrap()
			.lookup(ROOT, b"three")
			.unwrap()
			.is_some()
	);
}

#[test]
fn a_state_directory_has_one_owner() {
	let dir = tempfile::tempdir().unwrap();
	let (_cache, _) = Cache::open(dir.path()).unwrap();
	let second = Cache::open(dir.path()).err().unwrap();
	assert_eq!(second.kind(), io::ErrorKind::WouldBlock);
}

#[test]
fn a_failed_flush_is_tried_again() {
	let dir = tempfile::tempdir().unwrap();
	let packs = dir.path().join("packs");
	let allow = |mode| fs::set_permissions(&packs, fs::Permissions::from_mode(mode)).unwrap();
	let (cache, _) = Cache::open_with_boot(dir.path(), "a".into()).unwrap();
	let space = cache.create("w").unwrap();
	put(&space, "old", b"old");
	assert!(cache.flush("w").unwrap());
	assert!(!space.pending());
	assert!(!cache.flush("w").unwrap());

	let data = Random(3).noise(1_000_000);
	put(&space, "new", &data);
	let upper = space.upper();
	allow(0o500);
	for _ in 0..2 {
		cache.flush("w").unwrap_err();
		assert!(space.pending());
		assert_eq!(space.upper(), upper);
	}
	drop((space, cache));
	let (cache, lost) = Cache::open_with_boot(dir.path(), "a".into()).unwrap();
	assert!(lost.is_empty());
	let space = cache.workspace("w").unwrap();
	assert!(space.pending());
	allow(0o700);
	assert!(cache.flush("w").unwrap());
	assert!(!space.pending());
	assert_eq!(space.upper(), 0);
	drop((space, cache));

	let (cache, lost) = Cache::open_with_boot(dir.path(), "b".into()).unwrap();
	assert!(lost.is_empty());
	let space = cache.workspace("w").unwrap();
	let ino = lookup(&space, b"new").2.unwrap();
	assert!(space.read(ino, 0, data.len()).unwrap() == data);
}

#[test]
fn a_damaged_pack_costs_only_the_workspaces_that_used_it() {
	let dir = tempfile::tempdir().unwrap();
	let (cache, _) = Cache::open(dir.path()).unwrap();
	let mut r = Random(5);
	let packs = || -> Vec<_> {
		let mut packs: Vec<_> = fs::read_dir(dir.path().join("packs"))
			.unwrap()
			.map(|e| e.unwrap().path())
			.collect();
		packs.sort();
		packs
	};
	let (good, bad) = (r.noise(500_000), r.noise(500_000));
	put(&cache.create("good").unwrap(), "f", &good);
	cache.flush("good").unwrap();
	let kept = packs();
	put(&cache.create("bad").unwrap(), "f", &bad);
	cache.flush("bad").unwrap();
	let damaged: Vec<_> = packs().into_iter().filter(|p| !kept.contains(p)).collect();
	assert_eq!(damaged.len(), 1);
	drop(cache);
	let len = fs::metadata(&damaged[0]).unwrap().len();
	let file = fs::File::options().write(true).open(&damaged[0]).unwrap();
	file.set_len(len - 100).unwrap();

	let (cache, lost) = Cache::open(dir.path()).unwrap();
	let names: Vec<_> = lost.iter().map(|(name, _)| name.as_str()).collect();
	assert_eq!(names, ["the store", "bad"]);
	let space = cache.workspace("good").unwrap();
	let ino = lookup(&space, b"f").2.unwrap();
	assert!(space.read(ino, 0, good.len()).unwrap() == good);
	let space = cache.workspace("bad").unwrap();
	assert!(lookup(&space, b"f").2.is_none());
	put(&space, "f", &bad);
	assert!(cache.flush("bad").unwrap());
	drop((space, cache));
	assert!(Cache::open(dir.path()).unwrap().1.is_empty());
}
