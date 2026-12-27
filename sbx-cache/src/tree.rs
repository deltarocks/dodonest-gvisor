use std::{
	collections::{BTreeMap, HashMap},
	io,
	os::unix::fs::MetadataExt,
	sync::{Arc, atomic::Ordering},
};

use rustix::{
	io::Errno,
	time::{ClockId, clock_gettime},
};

use crate::{
	chunks::ChunkList,
	format::{
		self, NodeDir, Op, OpAttr, OpCreate, OpLink, OpObject, OpRemove, OpRemoveXattr, OpRename,
		OpSetXattr, OpTouched, OpTruncate, OpWrite,
	},
	object::{Object, Objects},
};

pub use crate::format::Time;

pub const ROOT: u64 = 1;
pub const S_IFMT: u32 = 0o170000;
pub const S_IFDIR: u32 = 0o040000;
pub const S_IFREG: u32 = 0o100000;
pub const S_IFLNK: u32 = 0o120000;

pub type Name = Vec<u8>;

impl Time {
	pub fn now() -> Self {
		let now = clock_gettime(ClockId::RealtimeCoarse);
		Self {
			secs: now.tv_sec,
			nanos: now.tv_nsec as u32,
		}
	}
}

#[derive(Clone, Copy, Debug)]
pub struct Attr {
	pub ino: u64,
	pub mode: u32,
	pub nlink: u32,
	pub rdev: u32,
	pub size: u64,
	pub atime: Time,
	pub mtime: Time,
	pub ctime: Time,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Changes {
	pub mode: Option<u32>,
	pub size: Option<u64>,
	pub atime: Option<Time>,
	pub mtime: Option<Time>,
	pub ctime: Option<Time>,
}

#[derive(Clone)]
pub enum Content {
	Inline(Arc<Vec<u8>>),
	Object(Arc<Object>),
	Chunks(Arc<ChunkList>),
	Unloaded(u64),
}

#[derive(Clone)]
pub enum Node {
	File(Content),
	Dir {
		parent: u64,
		children: BTreeMap<Name, u64>,
	},
	Symlink(Name),
	Special,
}

#[derive(Clone)]
pub struct Inode {
	pub mode: u32,
	pub nlink: u32,
	pub rdev: u32,
	pub size: u64,
	pub atime: Time,
	pub mtime: Time,
	pub ctime: Time,
	pub xattrs: BTreeMap<Name, Vec<u8>>,
	pub touched: bool,
	pub node: Node,
}

impl Inode {
	pub fn attr(&self, ino: u64) -> Attr {
		Attr {
			ino,
			mode: self.mode,
			nlink: self.nlink,
			rdev: self.rdev,
			size: self.size,
			atime: self.atime,
			mtime: self.mtime,
			ctime: self.ctime,
		}
	}

	pub fn is_dir(&self) -> bool {
		matches!(self.node, Node::Dir { .. })
	}
}

#[derive(Default)]
pub struct Tree {
	pub inodes: HashMap<u64, Arc<Inode>>,
	pub next: u64,
	pins: HashMap<u64, u64>,
}

impl Tree {
	pub fn new(now: Time) -> Self {
		let root = Inode {
			mode: S_IFDIR | 0o755,
			nlink: 2,
			rdev: 0,
			size: 0,
			atime: now,
			mtime: now,
			ctime: now,
			xattrs: BTreeMap::new(),
			touched: false,
			node: Node::Dir {
				parent: ROOT,
				children: BTreeMap::new(),
			},
		};
		Self {
			inodes: HashMap::from([(ROOT, Arc::new(root))]),
			next: ROOT + 1,
			pins: HashMap::new(),
		}
	}

	pub fn snapshot(&self) -> Self {
		Self {
			inodes: self
				.inodes
				.iter()
				.filter(|(_, i)| i.nlink > 0)
				.map(|(ino, i)| (*ino, i.clone()))
				.collect(),
			next: self.next,
			pins: HashMap::new(),
		}
	}

	pub fn get(&self, ino: u64) -> io::Result<&Inode> {
		Ok(self.inodes.get(&ino).ok_or(Errno::NOENT)?)
	}

	pub fn get_mut(&mut self, ino: u64) -> Option<&mut Inode> {
		self.inodes.get_mut(&ino).map(Arc::make_mut)
	}

	pub fn children(&self, ino: u64) -> io::Result<&BTreeMap<Name, u64>> {
		match &self.get(ino)?.node {
			Node::Dir { children, .. } => Ok(children),
			_ => Err(Errno::NOTDIR.into()),
		}
	}

	pub fn child(&self, parent: u64, name: &[u8]) -> io::Result<Option<u64>> {
		Ok(self.children(parent)?.get(name).copied())
	}

	pub fn content(&self, ino: u64) -> io::Result<&Content> {
		match &self.get(ino)?.node {
			Node::File(content) => Ok(content),
			Node::Dir { .. } => Err(Errno::ISDIR.into()),
			_ => Err(Errno::INVAL.into()),
		}
	}

	pub fn pin(&mut self, ino: u64) {
		*self.pins.entry(ino).or_default() += 1;
	}

	#[must_use]
	pub fn unpin(&mut self, ino: u64, count: u64) -> Option<Arc<Inode>> {
		let pins = self.pins.get_mut(&ino)?;
		*pins = pins.saturating_sub(count);
		if *pins > 0 {
			return None;
		}
		self.pins.remove(&ino);
		self.reap(ino)
	}

	fn reap(&mut self, ino: u64) -> Option<Arc<Inode>> {
		if self.pins.contains_key(&ino) || self.inodes.get(&ino)?.nlink > 0 {
			return None;
		}
		self.inodes.remove(&ino)
	}

	fn dir(&mut self, ino: u64, now: Time) -> Option<&mut BTreeMap<Name, u64>> {
		let inode = self.get_mut(ino)?;
		inode.mtime = now;
		inode.ctime = now;
		match &mut inode.node {
			Node::Dir { children, .. } => Some(children),
			_ => None,
		}
	}

	fn drop_link(&mut self, parent: u64, ino: u64, now: Time) -> Option<Arc<Inode>> {
		let inode = self.get_mut(ino)?;
		inode.ctime = now;
		if inode.is_dir() {
			inode.nlink = 0;
			if let Some(parent) = self.get_mut(parent) {
				parent.nlink -= 1;
			}
		} else {
			inode.nlink -= 1;
		}
		self.reap(ino)
	}

	fn adopt(&mut self, ino: u64, from: u64, to: u64, now: Time) {
		let Some(inode) = self.get_mut(ino) else {
			return;
		};
		inode.ctime = now;
		let Node::Dir { parent, .. } = &mut inode.node else {
			return;
		};
		*parent = to;
		if from != to {
			if let Some(from) = self.get_mut(from) {
				from.nlink -= 1;
			}
			if let Some(to) = self.get_mut(to) {
				to.nlink += 1;
			}
		}
	}

	pub fn apply(&mut self, op: Op) -> Option<Arc<Inode>> {
		match op {
			Op::Create(OpCreate {
				parent,
				name,
				ino,
				mode,
				rdev,
				target,
				now,
			}) => {
				let dir = mode & S_IFMT == S_IFDIR;
				let size = target.len() as u64;
				let node = match mode & S_IFMT {
					S_IFDIR => Node::Dir {
						parent,
						children: BTreeMap::new(),
					},
					S_IFREG => Node::File(Content::Inline(Arc::default())),
					S_IFLNK => Node::Symlink(target),
					_ => Node::Special,
				};
				self.dir(parent, now)?.insert(name, ino);
				if dir {
					self.get_mut(parent)?.nlink += 1;
				}
				self.next = self.next.max(ino + 1);
				self.inodes.insert(
					ino,
					Arc::new(Inode {
						mode,
						nlink: if dir { 2 } else { 1 },
						rdev,
						size,
						atime: now,
						mtime: now,
						ctime: now,
						xattrs: BTreeMap::new(),
						touched: false,
						node,
					}),
				);
			}
			Op::Link(OpLink {
				ino,
				parent,
				name,
				now,
			}) => {
				let inode = self.get_mut(ino)?;
				inode.nlink += 1;
				inode.ctime = now;
				self.dir(parent, now)?.insert(name, ino);
			}
			Op::Remove(OpRemove { parent, name, now }) => {
				let ino = self.dir(parent, now)?.remove(&name)?;
				return self.drop_link(parent, ino, now);
			}
			Op::Rename(OpRename {
				parent,
				name,
				new_parent,
				new_name,
				exchange,
				now,
			}) => {
				let ino = self.dir(parent, now)?.remove(&name)?;
				let old = self.dir(new_parent, now)?.insert(new_name, ino);
				self.adopt(ino, parent, new_parent, now);
				let old = old?;
				if exchange {
					self.dir(parent, now)?.insert(name, old);
					self.adopt(old, new_parent, parent, now);
				} else {
					return self.drop_link(new_parent, old, now);
				}
			}
			Op::Attr(OpAttr {
				ino,
				mode,
				atime,
				mtime,
				ctime,
			}) => {
				let inode = self.get_mut(ino)?;
				if let Some(mode) = mode {
					inode.mode = inode.mode & S_IFMT | mode & !S_IFMT;
				}
				if let Some(atime) = atime {
					inode.atime = atime;
				}
				if let Some(mtime) = mtime {
					inode.mtime = mtime;
					inode.touched = false;
				}
				inode.ctime = ctime;
			}
			Op::Write(OpWrite {
				ino,
				offset,
				data,
				now,
			}) => {
				let inode = self.get_mut(ino)?;
				let Node::File(Content::Inline(content)) = &mut inode.node else {
					return None;
				};
				let content = Arc::make_mut(content);
				let end = offset as usize + data.len();
				if content.len() < end {
					content.resize(end, 0);
				}
				content[offset as usize..end].copy_from_slice(&data);
				inode.size = content.len() as u64;
				inode.mtime = now;
				inode.ctime = now;
				inode.touched = false;
			}
			Op::Truncate(OpTruncate { ino, size, now }) => {
				let inode = self.get_mut(ino)?;
				let Node::File(content) = &mut inode.node else {
					return None;
				};
				let mut old = None;
				if let Content::Inline(content) = content {
					Arc::make_mut(content).resize(size as usize, 0);
				} else {
					let empty = Content::Inline(Arc::new(vec![0; size as usize]));
					old = Some(std::mem::replace(content, empty));
				}
				inode.size = size;
				inode.mtime = now;
				inode.ctime = now;
				inode.touched = false;
				return old.map(|content| holder(inode, content));
			}
			Op::Object(OpObject { ino, id }) => {
				let inode = self.get_mut(ino)?;
				inode.touched = true;
				inode.node = Node::File(Content::Unloaded(id));
			}
			Op::Touched(OpTouched { ino }) => self.get_mut(ino)?.touched = true,
			Op::SetXattr(OpSetXattr {
				ino,
				name,
				value,
				now,
			}) => {
				let inode = self.get_mut(ino)?;
				inode.xattrs.insert(name, value);
				inode.ctime = now;
			}
			Op::RemoveXattr(OpRemoveXattr { ino, name, now }) => {
				let inode = self.get_mut(ino)?;
				inode.xattrs.remove(&name);
				inode.ctime = now;
			}
		}
		None
	}

	pub fn objects(&self) -> impl Iterator<Item = (u64, &Arc<Object>)> {
		self.inodes.iter().filter_map(|(ino, i)| match &i.node {
			Node::File(Content::Object(object)) => Some((*ino, object)),
			_ => None,
		})
	}

	pub fn chunk_lists(&self) -> impl Iterator<Item = &Arc<ChunkList>> {
		self.inodes.values().filter_map(|i| match &i.node {
			Node::File(Content::Chunks(chunks)) => Some(chunks),
			Node::File(Content::Object(object)) => object.chunks.get(),
			_ => None,
		})
	}

	pub fn freeze(&self) {
		for (_, object) in self.objects() {
			object.frozen.store(true, Ordering::Release);
		}
	}

	pub fn encode(&self) -> io::Result<Vec<u8>> {
		let mut inodes: Vec<_> = self.inodes.iter().map(|(ino, i)| disk(*ino, i)).collect();
		inodes.sort_by_key(|i| i.ino);
		let tree = format::Tree {
			next: self.next,
			inodes,
		};
		format::encode(|o| format::tree::serialize(&tree, o))
	}

	pub fn decode(bytes: &[u8]) -> io::Result<Self> {
		let format::Tree { next, inodes } = format::decode(bytes, format::tree::deserialize)?;
		Ok(Self {
			inodes: inodes
				.into_iter()
				.map(|i| (i.ino, Arc::new(live(i))))
				.collect(),
			next,
			pins: HashMap::new(),
		})
	}

	pub fn load_objects(
		&mut self,
		objects: &Objects,
		loaded: &mut HashMap<u64, Arc<Object>>,
	) -> io::Result<()> {
		for inode in self.inodes.values_mut() {
			let Node::File(Content::Unloaded(id)) = inode.node else {
				continue;
			};
			let object = match loaded.get(&id) {
				Some(object) => object.clone(),
				None => {
					let object = Arc::new(objects.load(id)?);
					loaded.insert(id, object.clone());
					object
				}
			};
			let meta = object.file.metadata()?;
			let inode = Arc::make_mut(inode);
			inode.size = meta.len();
			if inode.touched {
				inode.mtime = Time {
					secs: meta.mtime(),
					nanos: meta.mtime_nsec() as u32,
				};
			}
			inode.node = Node::File(Content::Object(object));
		}
		Ok(())
	}
}

fn holder(inode: &Inode, content: Content) -> Arc<Inode> {
	Arc::new(Inode {
		node: Node::File(content),
		xattrs: BTreeMap::new(),
		..*inode
	})
}

fn disk(ino: u64, i: &Inode) -> format::Inode {
	format::Inode {
		ino,
		mode: i.mode,
		nlink: i.nlink,
		rdev: i.rdev,
		size: i.size,
		atime: i.atime,
		mtime: i.mtime,
		ctime: i.ctime,
		xattrs: i.xattrs.clone(),
		node: match &i.node {
			Node::File(Content::Inline(data)) => format::Node::Inline(data.to_vec()),
			Node::File(Content::Object(object)) => format::Node::Object(object.id),
			Node::File(Content::Chunks(chunks)) => format::Node::Chunks(chunks.refs().to_vec()),
			Node::File(Content::Unloaded(id)) => format::Node::Object(*id),
			Node::Dir { parent, children } => format::Node::Dir(NodeDir {
				parent: *parent,
				children: children.clone(),
			}),
			Node::Symlink(target) => format::Node::Symlink(target.clone()),
			Node::Special => format::Node::Special,
		},
	}
}

fn live(i: format::Inode) -> Inode {
	Inode {
		mode: i.mode,
		nlink: i.nlink,
		rdev: i.rdev,
		size: i.size,
		atime: i.atime,
		mtime: i.mtime,
		ctime: i.ctime,
		xattrs: i.xattrs,
		touched: false,
		node: match i.node {
			format::Node::Inline(data) => Node::File(Content::Inline(Arc::new(data))),
			format::Node::Object(id) => Node::File(Content::Unloaded(id)),
			format::Node::Chunks(refs) => Node::File(Content::Chunks(Arc::new(refs.into()))),
			format::Node::Dir(dir) => Node::Dir {
				parent: dir.parent,
				children: dir.children,
			},
			format::Node::Symlink(target) => Node::Symlink(target),
			format::Node::Special => Node::Special,
		},
	}
}
