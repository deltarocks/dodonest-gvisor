use std::{
	collections::{HashMap, HashSet},
	ffi::OsStr,
	fs::{self, File},
	io::{self, Read},
	os::unix::{ffi::OsStrExt, fs::FileExt},
	path::{Path, PathBuf},
	sync::{
		Arc, Mutex, MutexGuard, RwLock, RwLockReadGuard,
		atomic::{AtomicU64, AtomicUsize, Ordering},
	},
	thread,
	time::Instant,
};

use rustix::io::Errno;

use crate::{
	INLINE_MAX,
	cache::{Shared, invalid, replace},
	chunks::{Batch, ChunkList},
	format::{
		self, Op, OpAttr, OpCreate, OpLink, OpObject, OpRemove, OpRemoveXattr, OpRename,
		OpSetXattr, OpTouched, OpTruncate, OpWrite,
	},
	log::Log,
	object::Object,
	tree::{
		Attr, Changes, Content, Inode, Name, Node, ROOT, S_IFDIR, S_IFLNK, S_IFMT, S_IFREG, Time,
		Tree,
	},
};

const COPY_UP_LOCKS: usize = 64;
const COPY_BLOCK: usize = 1024 * 1024;
const NAME_MAX: usize = 255;
const FLUSH_NICE: i32 = 10;

#[derive(Clone, Default)]
pub struct Head {
	pub boot: String,
	pub flushed: Option<ChunkList>,
	pub snapshot: bool,
	pub log: u64,
}

fn head_path(dir: &Path) -> PathBuf {
	dir.join("head")
}

fn snapshot_path(dir: &Path) -> PathBuf {
	dir.join("snapshot")
}

impl Head {
	fn load(dir: &Path) -> io::Result<Self> {
		let head = format::decode(&fs::read(head_path(dir))?, format::head::deserialize)?;
		Ok(Self {
			boot: head.boot,
			flushed: head.flushed.map(ChunkList::from),
			snapshot: head.snapshot,
			log: head.log,
		})
	}

	fn store(&self, dir: &Path) -> io::Result<()> {
		let head = format::Head {
			boot: self.boot.clone(),
			flushed: self.flushed.as_ref().map(|list| list.refs().to_vec()),
			snapshot: self.snapshot,
			log: self.log,
		};
		replace(
			&head_path(dir),
			&format::encode(|o| format::head::serialize(&head, o))?,
		)
	}
}

pub struct State {
	pub tree: Tree,
	log: Log,
}

pub struct Entry {
	pub ino: u64,
	pub mode: u32,
	pub name: Name,
}

#[derive(Debug, Clone, Copy)]
pub struct WorkspaceUsage {
	pub inodes: u64,
	pub logical: u64,
	pub upper: u64,
}

pub struct Workspace {
	pub name: String,
	dir: PathBuf,
	shared: Arc<Shared>,
	freeze: RwLock<()>,
	pub(crate) state: Mutex<State>,
	pub(crate) head: Mutex<Head>,
	copy_up: [Mutex<()>; COPY_UP_LOCKS],
	upper: AtomicU64,
}

pub type Progress<'a> = &'a (dyn Fn(u64, u64) + Sync);

type Dropped = Option<Arc<Inode>>;

fn same(a: &Content, b: &Content) -> bool {
	match (a, b) {
		(Content::Inline(a), Content::Inline(b)) => Arc::ptr_eq(a, b),
		(Content::Object(a), Content::Object(b)) => Arc::ptr_eq(a, b),
		(Content::Chunks(a), Content::Chunks(b)) => Arc::ptr_eq(a, b),
		_ => false,
	}
}

fn valid_name(name: &[u8]) -> io::Result<()> {
	if name.is_empty() || name == b"." || name == b".." || name.contains(&b'/') {
		return Err(Errno::INVAL.into());
	}
	if name.len() > NAME_MAX {
		return Err(Errno::NAMETOOLONG.into());
	}
	Ok(())
}

struct At<'a> {
	file: &'a File,
	offset: u64,
}

impl Read for At<'_> {
	fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
		let n = self.file.read_at(buf, self.offset)?;
		self.offset += n as u64;
		Ok(n)
	}
}

impl Workspace {
	pub(crate) fn create(
		dir: PathBuf,
		name: String,
		shared: Arc<Shared>,
		tree: Tree,
		flushed: Option<ChunkList>,
	) -> io::Result<Self> {
		let building = dir.with_file_name(format!(".new-{name}"));
		fs::create_dir(&building)?;
		fs::write(snapshot_path(&building), tree.encode()?)?;
		let head = Head {
			boot: shared.boot.clone(),
			flushed,
			snapshot: true,
			log: 0,
		};
		head.store(&building)?;
		let log = Log::create(&building, 0)?;
		fs::rename(&building, &dir)?;
		Ok(Self::new(name, dir, shared, head, tree, log))
	}

	fn new(
		name: String,
		dir: PathBuf,
		shared: Arc<Shared>,
		head: Head,
		tree: Tree,
		log: Log,
	) -> Self {
		let upper = tree
			.objects()
			.map(|(ino, _)| tree.inodes[&ino].size)
			.sum::<u64>()
			+ log.len;
		Self {
			name,
			dir,
			shared,
			freeze: RwLock::new(()),
			state: Mutex::new(State { tree, log }),
			head: Mutex::new(head),
			copy_up: [const { Mutex::new(()) }; COPY_UP_LOCKS],
			upper: AtomicU64::new(upper),
		}
	}

	pub(crate) fn open(
		dir: PathBuf,
		name: String,
		shared: Arc<Shared>,
		loaded: &mut HashMap<u64, Arc<Object>>,
	) -> io::Result<(Self, Option<io::Error>)> {
		let (head, failed) = match Head::load(&dir) {
			Ok(head) => (head, None),
			Err(e) => (Head::default(), Some(e)),
		};
		let recovered = if failed.is_none() && head.boot == shared.boot {
			Self::recover(&dir, &head, &shared, loaded)
		} else {
			Err(failed.unwrap_or_else(|| io::Error::other("the host was restarted")))
		};
		match recovered {
			Ok((tree, log)) => Ok((Self::new(name, dir, shared, head, tree, log), None)),
			Err(reason) => {
				let clean = head.boot != shared.boot
					&& !head.snapshot
					&& fs::metadata(dir.join(format!("log.{}", head.log)))
						.is_ok_and(|m| m.len() == 0);
				let (tree, flushed, lost) = match &head.flushed {
					Some(list) => {
						match flushed_tree(&shared, list).and_then(|tree| whole(&shared, tree)) {
							Ok(tree) => (tree, head.flushed.clone(), (!clean).then_some(reason)),
							Err(e) => (Tree::new(Time::now()), None, Some(e)),
						}
					}
					None => (Tree::new(Time::now()), None, Some(reason)),
				};
				Log::remove_all(&dir)?;
				fs::write(snapshot_path(&dir), tree.encode()?)?;
				let head = Head {
					boot: shared.boot.clone(),
					flushed,
					snapshot: true,
					log: 0,
				};
				head.store(&dir)?;
				let log = Log::create(&dir, 0)?;
				Ok((Self::new(name, dir, shared, head, tree, log), lost))
			}
		}
	}

	fn recover(
		dir: &Path,
		head: &Head,
		shared: &Shared,
		loaded: &mut HashMap<u64, Arc<Object>>,
	) -> io::Result<(Tree, Log)> {
		let mut tree = match &head.flushed {
			_ if head.snapshot => Tree::decode(&fs::read(snapshot_path(dir))?)?,
			Some(list) => flushed_tree(shared, list)?,
			None => return Err(invalid("no base")),
		};
		Log::remove_before(dir, head.log)?;
		let log = Log::replay(dir, head.log, |op| {
			tree.apply(op);
		})?;
		tree.load_objects(&shared.objects, loaded)?;
		Ok((whole(shared, tree)?, log))
	}

	fn lock(&self) -> MutexGuard<'_, State> {
		self.state.lock().unwrap()
	}

	fn commit(&self, state: &mut State, op: Op) -> io::Result<Dropped> {
		self.record(state, &op)?;
		Ok(state.tree.apply(op))
	}

	fn record(&self, state: &mut State, op: &Op) -> io::Result<()> {
		let before = state.log.len;
		state.log.append(op)?;
		let written = state.log.len - before;
		self.upper.fetch_add(written, Ordering::Relaxed);
		self.shared
			.log_written
			.fetch_add(written, Ordering::Relaxed);
		Ok(())
	}

	pub fn pending(&self) -> bool {
		let state = self.lock();
		self.unflushed(&state)
	}

	fn unflushed(&self, state: &State) -> bool {
		let head = self.head.lock().unwrap();
		head.snapshot || state.log.len > 0 || state.log.generation != head.log
	}

	pub fn paths(&self, inodes: &[u64]) -> Vec<PathBuf> {
		let wanted: HashSet<_> = inodes.iter().collect();
		let state = self.lock();
		let mut out = Vec::new();
		let mut dirs = vec![(ROOT, PathBuf::new())];
		while let Some((dir, path)) = dirs.pop() {
			let Ok(children) = state.tree.children(dir) else {
				continue;
			};
			for (name, ino) in children {
				let path = path.join(OsStr::from_bytes(name));
				if wanted.contains(ino) {
					out.push(path);
				} else if state.tree.get(*ino).is_ok_and(Inode::is_dir) {
					dirs.push((*ino, path));
				}
			}
		}
		out
	}

	pub fn upper(&self) -> u64 {
		self.upper.load(Ordering::Relaxed)
	}

	pub fn usage(&self) -> WorkspaceUsage {
		let state = self.lock();
		WorkspaceUsage {
			inodes: state.tree.inodes.len() as u64,
			logical: state
				.tree
				.inodes
				.values()
				.filter(|i| matches!(i.node, Node::File(_)))
				.map(|i| i.size)
				.sum(),
			upper: self.upper(),
		}
	}

	pub fn attr(&self, ino: u64) -> io::Result<Attr> {
		Ok(self.lock().tree.get(ino)?.attr(ino))
	}

	pub fn lookup(&self, parent: u64, name: &[u8]) -> io::Result<Option<Attr>> {
		let mut state = self.lock();
		let Some(ino) = state.tree.child(parent, name)? else {
			return Ok(None);
		};
		let attr = state.tree.get(ino)?.attr(ino);
		state.tree.pin(ino);
		Ok(Some(attr))
	}

	pub fn forget(&self, ino: u64, count: u64) {
		let dropped = self.lock().tree.unpin(ino, count);
		drop(dropped);
	}

	pub fn readdir(&self, ino: u64) -> io::Result<Vec<Entry>> {
		let state = self.lock();
		let Node::Dir { parent, children } = &state.tree.get(ino)?.node else {
			return Err(Errno::NOTDIR.into());
		};
		let mut out = Vec::with_capacity(children.len() + 2);
		for (name, ino) in [(&b"."[..], ino), (&b".."[..], *parent)] {
			out.push(Entry {
				ino,
				mode: S_IFDIR,
				name: name.into(),
			});
		}
		for (name, ino) in children {
			out.push(Entry {
				ino: *ino,
				mode: state.tree.get(*ino)?.mode,
				name: name.clone(),
			});
		}
		Ok(out)
	}

	pub fn create_node(
		&self,
		parent: u64,
		name: &[u8],
		mode: u32,
		rdev: u32,
		target: &[u8],
	) -> io::Result<Attr> {
		valid_name(name)?;
		let mut state = self.lock();
		if state.tree.child(parent, name)?.is_some() {
			return Err(Errno::EXIST.into());
		}
		if state.tree.get(parent)?.nlink == 0 {
			return Err(Errno::NOENT.into());
		}
		let ino = state.tree.next;
		self.commit(
			&mut state,
			Op::Create(OpCreate {
				parent,
				name: name.into(),
				ino,
				mode,
				rdev,
				target: target.into(),
				now: Time::now(),
			}),
		)?;
		state.tree.pin(ino);
		Ok(state.tree.get(ino)?.attr(ino))
	}

	pub fn create_file(&self, parent: u64, name: &[u8], perm: u32) -> io::Result<Attr> {
		self.create_node(parent, name, S_IFREG | perm & !S_IFMT, 0, b"")
	}

	pub fn mkdir(&self, parent: u64, name: &[u8], perm: u32) -> io::Result<Attr> {
		self.create_node(parent, name, S_IFDIR | perm & !S_IFMT, 0, b"")
	}

	pub fn symlink(&self, parent: u64, name: &[u8], target: &[u8]) -> io::Result<Attr> {
		self.create_node(parent, name, S_IFLNK | 0o777, 0, target)
	}

	pub fn readlink(&self, ino: u64) -> io::Result<Name> {
		match &self.lock().tree.get(ino)?.node {
			Node::Symlink(target) => Ok(target.clone()),
			_ => Err(Errno::INVAL.into()),
		}
	}

	pub fn link(&self, ino: u64, parent: u64, name: &[u8]) -> io::Result<Attr> {
		valid_name(name)?;
		let mut state = self.lock();
		let inode = state.tree.get(ino)?;
		if inode.is_dir() {
			return Err(Errno::PERM.into());
		}
		if inode.nlink == 0 || state.tree.get(parent)?.nlink == 0 {
			return Err(Errno::NOENT.into());
		}
		if state.tree.child(parent, name)?.is_some() {
			return Err(Errno::EXIST.into());
		}
		self.commit(
			&mut state,
			Op::Link(OpLink {
				ino,
				parent,
				name: name.into(),
				now: Time::now(),
			}),
		)?;
		state.tree.pin(ino);
		Ok(state.tree.get(ino)?.attr(ino))
	}

	pub fn remove(&self, parent: u64, name: &[u8], dir: bool) -> io::Result<()> {
		let _dropped;
		let mut state = self.lock();
		let ino = state.tree.child(parent, name)?.ok_or(Errno::NOENT)?;
		match (&state.tree.get(ino)?.node, dir) {
			(Node::Dir { children, .. }, true) if !children.is_empty() => {
				return Err(Errno::NOTEMPTY.into());
			}
			(Node::Dir { .. }, false) => return Err(Errno::ISDIR.into()),
			(Node::Dir { .. }, true) | (_, false) => {}
			(_, true) => return Err(Errno::NOTDIR.into()),
		}
		_dropped = self.commit(
			&mut state,
			Op::Remove(OpRemove {
				parent,
				name: name.into(),
				now: Time::now(),
			}),
		)?;
		Ok(())
	}

	pub fn rename(
		&self,
		parent: u64,
		name: &[u8],
		new_parent: u64,
		new_name: &[u8],
		replace: bool,
		exchange: bool,
	) -> io::Result<()> {
		valid_name(new_name)?;
		let _dropped;
		let mut state = self.lock();
		let tree = &state.tree;
		let ino = tree.child(parent, name)?.ok_or(Errno::NOENT)?;
		let old = tree.child(new_parent, new_name)?;
		if tree.get(new_parent)?.nlink == 0 {
			return Err(Errno::NOENT.into());
		}
		self.no_loop(tree, ino, new_parent)?;
		match old {
			Some(_) if !replace && !exchange => return Err(Errno::EXIST.into()),
			None if exchange => return Err(Errno::NOENT.into()),
			Some(old) if old == ino => return Ok(()),
			Some(old) if exchange => self.no_loop(tree, old, parent)?,
			Some(old) => match (&tree.get(old)?.node, tree.get(ino)?.is_dir()) {
				(Node::Dir { children, .. }, true) if !children.is_empty() => {
					return Err(Errno::NOTEMPTY.into());
				}
				(Node::Dir { .. }, false) => return Err(Errno::ISDIR.into()),
				(Node::Dir { .. }, true) | (_, false) => {}
				(_, true) => return Err(Errno::NOTDIR.into()),
			},
			None => {}
		}
		_dropped = self.commit(
			&mut state,
			Op::Rename(OpRename {
				parent,
				name: name.into(),
				new_parent,
				new_name: new_name.into(),
				exchange,
				now: Time::now(),
			}),
		)?;
		Ok(())
	}

	fn no_loop(&self, tree: &Tree, ino: u64, into: u64) -> io::Result<()> {
		if !tree.get(ino)?.is_dir() {
			return Ok(());
		}
		let mut at = into;
		loop {
			if at == ino {
				return Err(Errno::INVAL.into());
			}
			match &tree.get(at)?.node {
				Node::Dir { parent, .. } if *parent != at => at = *parent,
				_ => return Ok(()),
			}
		}
	}

	pub fn set_attr(&self, ino: u64, changes: Changes) -> io::Result<Attr> {
		if let Some(size) = changes.size {
			self.truncate(ino, size)?;
		}
		let mut state = self.lock();
		state.tree.get(ino)?;
		if changes.mode.is_some()
			|| changes.atime.is_some()
			|| changes.mtime.is_some()
			|| changes.ctime.is_some()
		{
			self.commit(
				&mut state,
				Op::Attr(OpAttr {
					ino,
					mode: changes.mode,
					atime: changes.atime,
					mtime: changes.mtime,
					ctime: changes.ctime.unwrap_or_else(Time::now),
				}),
			)?;
		}
		Ok(state.tree.get(ino)?.attr(ino))
	}

	fn truncate(&self, ino: u64, size: u64) -> io::Result<()> {
		let frozen = self.freeze.read().unwrap();
		{
			let _dropped;
			let mut state = self.lock();
			let inline = matches!(state.tree.content(ino)?, Content::Inline(_));
			if size == 0 || inline && size <= INLINE_MAX {
				_dropped = self.commit(
					&mut state,
					Op::Truncate(OpTruncate {
						ino,
						size,
						now: Time::now(),
					}),
				)?;
				return Ok(());
			}
		}
		let object = self.writable(ino, &frozen)?;
		object.file.set_len(size)?;
		self.wrote(ino, |_| size);
		Ok(())
	}

	pub fn read(&self, ino: u64, offset: u64, size: usize) -> io::Result<Vec<u8>> {
		loop {
			let content = self.lock().tree.content(ino)?.clone();
			match self.read_content(&content, offset, size) {
				Err(e)
					if e.kind() == io::ErrorKind::NotFound
						&& !same(self.lock().tree.content(ino)?, &content) => {}
				Err(e) if e.kind() == io::ErrorKind::NotFound => {
					return Err(io::Error::from(Errno::IO));
				}
				read => return read,
			}
		}
	}

	fn read_content(&self, content: &Content, offset: u64, size: usize) -> io::Result<Vec<u8>> {
		match content {
			Content::Inline(data) => {
				let start = data.len().min(offset.try_into().unwrap_or(usize::MAX));
				let end = data.len().min(start.saturating_add(size));
				Ok(data[start..end].to_vec())
			}
			Content::Object(object) => {
				let mut out = Vec::with_capacity(size);
				At {
					file: &object.file,
					offset,
				}
				.take(size as u64)
				.read_to_end(&mut out)?;
				Ok(out)
			}
			Content::Chunks(chunks) => self.shared.chunks.read(chunks, offset, size),
			Content::Unloaded(_) => Err(Errno::IO.into()),
		}
	}

	pub fn write(&self, ino: u64, offset: u64, data: &[u8]) -> io::Result<()> {
		if data.is_empty() {
			return Ok(());
		}
		let end = offset.checked_add(data.len() as u64).ok_or(Errno::FBIG)?;
		let frozen = self.freeze.read().unwrap();
		{
			let mut state = self.lock();
			if matches!(state.tree.content(ino)?, Content::Inline(_)) && end <= INLINE_MAX {
				self.commit(
					&mut state,
					Op::Write(OpWrite {
						ino,
						offset,
						data: data.to_vec(),
						now: Time::now(),
					}),
				)?;
				return Ok(());
			}
		}
		let object = self.writable(ino, &frozen)?;
		let started = Instant::now();
		object.file.write_all_at(data, offset)?;
		self.shared
			.object_nanos
			.fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
		self.shared
			.object_written
			.fetch_add(data.len() as u64, Ordering::Relaxed);
		self.upper.fetch_add(data.len() as u64, Ordering::Relaxed);
		self.wrote(ino, |size| size.max(end));
		Ok(())
	}

	pub fn allocate(&self, ino: u64, offset: u64, len: u64, keep_size: bool) -> io::Result<()> {
		let end = offset.checked_add(len).ok_or(Errno::FBIG)?;
		let frozen = self.freeze.read().unwrap();
		let object = self.writable(ino, &frozen)?;
		let flags = if keep_size {
			rustix::fs::FallocateFlags::KEEP_SIZE
		} else {
			rustix::fs::FallocateFlags::empty()
		};
		rustix::fs::fallocate(&object.file, flags, offset, len)?;
		if !keep_size {
			self.wrote(ino, |size| size.max(end));
		}
		Ok(())
	}

	fn wrote(&self, ino: u64, size: impl FnOnce(u64) -> u64) {
		if let Some(inode) = self.lock().tree.get_mut(ino) {
			inode.size = size(inode.size);
			inode.mtime = Time::now();
			inode.ctime = inode.mtime;
		}
	}

	fn own(&self, ino: u64) -> io::Result<Option<Arc<Object>>> {
		let mut state = self.lock();
		let object = match state.tree.content(ino)? {
			Content::Object(object) if !object.frozen.load(Ordering::Acquire) => object.clone(),
			_ => return Ok(None),
		};
		if !state.tree.get(ino)?.touched {
			self.commit(&mut state, Op::Touched(OpTouched { ino }))?;
		}
		Ok(Some(object))
	}

	fn writable(&self, ino: u64, _frozen: &RwLockReadGuard<'_, ()>) -> io::Result<Arc<Object>> {
		if let Some(object) = self.own(ino)? {
			return Ok(object);
		}
		let _copying = self.copy_up[ino as usize % COPY_UP_LOCKS].lock().unwrap();
		if let Some(object) = self.own(ino)? {
			return Ok(object);
		}
		loop {
			let content = self.lock().tree.content(ino)?.clone();
			let object = Arc::new(self.shared.objects.create()?);
			let filled = self.fill(&object, &content);
			let _old;
			let mut state = self.lock();
			if !same(state.tree.content(ino)?, &content) {
				continue;
			}
			filled?;
			self.record(&mut state, &Op::Object(OpObject { ino, id: object.id }))?;
			let inode = state.tree.get_mut(ino).ok_or(Errno::NOENT)?;
			inode.touched = true;
			_old = std::mem::replace(&mut inode.node, Node::File(Content::Object(object.clone())));
			return Ok(object);
		}
	}

	fn fill(&self, object: &Object, content: &Content) -> io::Result<()> {
		if let Content::Object(from) = content
			&& rustix::fs::ioctl_ficlone(&object.file, &from.file).is_ok()
		{
			return Ok(());
		}
		let mut at = 0;
		loop {
			let data = self.read_content(content, at, COPY_BLOCK)?;
			if data.is_empty() {
				return Ok(());
			}
			object.file.write_all_at(&data, at)?;
			at += data.len() as u64;
		}
	}

	pub fn set_xattr(
		&self,
		ino: u64,
		name: &[u8],
		value: &[u8],
		create: bool,
		replace: bool,
	) -> io::Result<()> {
		let mut state = self.lock();
		let exists = state.tree.get(ino)?.xattrs.contains_key(name);
		if create && exists {
			return Err(Errno::EXIST.into());
		}
		if replace && !exists {
			return Err(Errno::NODATA.into());
		}
		self.commit(
			&mut state,
			Op::SetXattr(OpSetXattr {
				ino,
				name: name.into(),
				value: value.to_vec(),
				now: Time::now(),
			}),
		)?;
		Ok(())
	}

	pub fn xattr(&self, ino: u64, name: &[u8]) -> io::Result<Option<Vec<u8>>> {
		Ok(self.lock().tree.get(ino)?.xattrs.get(name).cloned())
	}

	pub fn xattrs(&self, ino: u64) -> io::Result<Vec<Name>> {
		Ok(self.lock().tree.get(ino)?.xattrs.keys().cloned().collect())
	}

	pub fn remove_xattr(&self, ino: u64, name: &[u8]) -> io::Result<()> {
		let mut state = self.lock();
		if !state.tree.get(ino)?.xattrs.contains_key(name) {
			return Err(Errno::NODATA.into());
		}
		self.commit(
			&mut state,
			Op::RemoveXattr(OpRemoveXattr {
				ino,
				name: name.into(),
				now: Time::now(),
			}),
		)?;
		Ok(())
	}

	pub(crate) fn freeze(&self) -> Tree {
		let _writes = self.freeze.write().unwrap();
		let state = self.lock();
		state.tree.freeze();
		state.tree.snapshot()
	}

	fn rotate(&self) -> io::Result<Option<(Tree, u64, u64)>> {
		let _writes = self.freeze.write().unwrap();
		let mut state = self.lock();
		if !self.unflushed(&state) {
			return Ok(None);
		}
		let generation = state.log.generation + 1;
		state.log = Log::create(&self.dir, generation)?;
		state.tree.freeze();
		let touched: Vec<_> = state
			.tree
			.inodes
			.iter()
			.filter(|(_, i)| i.touched)
			.map(|(ino, _)| *ino)
			.collect();
		for ino in touched {
			if let Some(inode) = state.tree.get_mut(ino) {
				inode.touched = false;
			}
		}
		Ok(Some((state.tree.snapshot(), generation, self.upper())))
	}

	pub(crate) fn flush(&self, progress: Progress<'_>) -> io::Result<bool> {
		let Some((mut snapshot, generation, upper)) = self.rotate()? else {
			return Ok(false);
		};
		let batch = self.shared.chunks.batch();
		let frozen: Vec<_> = snapshot
			.objects()
			.map(|(ino, object)| (ino, object.clone()))
			.collect();
		let chunked = chunk(&batch, &frozen, progress)?;
		for (ino, object) in &frozen {
			let chunks = object.chunks.get().unwrap_or_else(|| &chunked[&object.id]);
			if let Some(inode) = snapshot.get_mut(*ino) {
				inode.node = Node::File(Content::Chunks(chunks.clone()));
			}
		}
		let flushed = batch.add_stream(&snapshot.encode()?[..])?;
		batch.commit()?;
		for (_, object) in &frozen {
			if let Some(chunks) = chunked.get(&object.id) {
				let _ = object.chunks.set(chunks.clone());
			}
		}
		let head = Head {
			boot: self.shared.boot.clone(),
			flushed: Some(flushed),
			snapshot: false,
			log: generation,
		};
		head.store(&self.dir)?;
		*self.head.lock().unwrap() = head;
		self.upper.fetch_sub(upper, Ordering::Relaxed);

		let mut old = Vec::new();
		let mut state = self.lock();
		for (ino, object) in &frozen {
			let Ok(Content::Object(current)) = state.tree.content(*ino) else {
				continue;
			};
			if !Arc::ptr_eq(current, object) {
				continue;
			}
			let chunks = object.chunks.get().unwrap().clone();
			if let Some(inode) = state.tree.get_mut(*ino) {
				let node = Node::File(Content::Chunks(chunks));
				old.push(std::mem::replace(&mut inode.node, node));
			}
		}
		drop(state);
		Log::remove_before(&self.dir, generation)?;
		match fs::remove_file(snapshot_path(&self.dir)) {
			Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
			_ => Ok(true),
		}
	}
}

fn whole(shared: &Shared, tree: Tree) -> io::Result<Tree> {
	if tree.chunk_lists().all(|list| shared.chunks.has(list)) {
		Ok(tree)
	} else {
		Err(invalid("some of its chunks are not in the store"))
	}
}

pub(crate) fn flushed_tree(shared: &Shared, list: &ChunkList) -> io::Result<Tree> {
	Tree::decode(&shared.chunks.read(list, 0, list.size() as usize)?)
}

fn chunk(
	batch: &Batch<'_>,
	frozen: &[(u64, Arc<Object>)],
	progress: Progress<'_>,
) -> io::Result<HashMap<u64, Arc<ChunkList>>> {
	let pending: HashMap<_, _> = frozen
		.iter()
		.filter(|(_, object)| object.chunks.get().is_none())
		.map(|(_, object)| (object.id, object))
		.collect();
	let pending: Vec<_> = pending.into_values().collect();
	let total = pending.iter().try_fold(0, |sum, object| {
		Ok::<_, io::Error>(sum + object.file.metadata()?.len())
	})?;
	let moved = AtomicU64::new(0);
	progress(0, total);
	let next = AtomicUsize::new(0);
	let workers = thread::available_parallelism()
		.map_or(1, |n| n.get())
		.min(8)
		.min(pending.len());
	thread::scope(|scope| {
		let workers: Vec<_> = (0..workers)
			.map(|_| {
				scope.spawn(|| {
					let _ = rustix::process::setpriority_process(None, FLUSH_NICE);
					let mut done = Vec::new();
					while let Some(object) = pending.get(next.fetch_add(1, Ordering::Relaxed)) {
						let source = At {
							file: &object.file,
							offset: 0,
						};
						let chunks = batch.add_stream(source)?;
						let before = moved.fetch_add(chunks.size(), Ordering::Relaxed);
						progress(before + chunks.size(), total);
						done.push((object.id, Arc::new(chunks)));
					}
					Ok(done)
				})
			})
			.collect();
		let mut out = HashMap::new();
		for worker in workers {
			let done: io::Result<Vec<_>> = worker
				.join()
				.unwrap_or_else(|_| Err(io::Error::other("a chunking thread panicked")));
			out.extend(done?);
		}
		Ok(out)
	})
}
