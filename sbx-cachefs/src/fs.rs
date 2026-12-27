use std::{
	collections::HashMap,
	ffi::OsStr,
	io,
	os::unix::ffi::OsStrExt,
	path::{Path, PathBuf},
	sync::{
		Arc, Mutex,
		atomic::{AtomicU64, Ordering},
	},
	time::{Duration, SystemTime, UNIX_EPOCH},
};

use fuser::{
	Errno, FallocateFlags, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation,
	INodeNo, InitFlags, KernelConfig, LockOwner, Mode, OpenAccMode, OpenFlags, Owner, RenameFlags,
	ReplyAttr, ReplyCreate, ReplyData, ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyOpen,
	ReplyStatfs, ReplyStatx, ReplyWrite, ReplyXattr, Request, SecurityContext, SetAttr, StatxMask,
	TimeOrNow, WriteFlags, XattrFlags,
};
use rustix::process::{getgid, getuid};
use sbx_cache::{Attr, Changes, Entry, Time, Workspace};

const TTL: Duration = Duration::from_secs(365 * 24 * 3600);
const GENERATION: Generation = Generation(0);
const BLOCK: u32 = 4096;
const MAX_IO: u32 = 1024 * 1024;
const READER: FileHandle = FileHandle(0);
const WRITER: FileHandle = FileHandle(1);

#[derive(Default)]
pub struct Writers(Mutex<HashMap<u64, usize>>);

impl Writers {
	fn add(&self, ino: u64) {
		*self.0.lock().unwrap().entry(ino).or_default() += 1;
	}

	fn remove(&self, ino: u64) {
		let mut writers = self.0.lock().unwrap();
		if let Some(count) = writers.get_mut(&ino) {
			*count -= 1;
			if *count == 0 {
				writers.remove(&ino);
			}
		}
	}

	pub fn inodes(&self) -> Vec<u64> {
		self.0.lock().unwrap().keys().copied().collect()
	}
}

type Listing = Arc<Vec<Entry>>;

pub struct CacheFs {
	pub space: Arc<Workspace>,
	pub writers: Arc<Writers>,
	pub state: PathBuf,
	uid: u32,
	gid: u32,
	listings: Mutex<HashMap<u64, Listing>>,
	next: AtomicU64,
}

impl CacheFs {
	pub fn new(space: Arc<Workspace>, writers: Arc<Writers>, state: PathBuf) -> Self {
		Self {
			space,
			writers,
			state,
			uid: getuid().as_raw(),
			gid: getgid().as_raw(),
			listings: Mutex::default(),
			next: AtomicU64::new(0),
		}
	}

	fn attr(&self, attr: &Attr) -> FileAttr {
		FileAttr {
			ino: INodeNo(attr.ino),
			size: attr.size,
			blocks: attr.size.div_ceil(512),
			atime: system(attr.atime),
			mtime: system(attr.mtime),
			ctime: system(attr.ctime),
			crtime: UNIX_EPOCH,
			kind: kind(attr.mode),
			perm: (attr.mode & 0o7777) as u16,
			nlink: attr.nlink,
			uid: self.uid,
			gid: self.gid,
			rdev: attr.rdev,
			blksize: BLOCK,
			flags: 0,
		}
	}

	fn entry(&self, reply: ReplyEntry, attr: io::Result<Attr>) {
		match attr {
			Ok(attr) => reply.entry(&TTL, &self.attr(&attr), GENERATION),
			Err(e) => reply.error(e.into()),
		}
	}
}

fn system(time: Time) -> SystemTime {
	let nanos = Duration::from_nanos(time.nanos.into());
	let secs = Duration::from_secs(time.secs.unsigned_abs());
	if time.secs < 0 {
		UNIX_EPOCH - secs + nanos
	} else {
		UNIX_EPOCH + secs + nanos
	}
}

fn stamp(time: SystemTime) -> Time {
	match time.duration_since(UNIX_EPOCH) {
		Ok(d) => Time {
			secs: d.as_secs() as i64,
			nanos: d.subsec_nanos(),
		},
		Err(e) => {
			let before = e.duration();
			let nanos = before.subsec_nanos();
			let borrow = nanos > 0;
			Time {
				secs: -(before.as_secs() as i64) - i64::from(borrow),
				nanos: if borrow { 1_000_000_000 - nanos } else { 0 },
			}
		}
	}
}

fn moment(time: TimeOrNow) -> Time {
	match time {
		TimeOrNow::SpecificTime(time) => stamp(time),
		TimeOrNow::Now => Time::now(),
	}
}

fn kind(mode: u32) -> FileType {
	match mode & 0o170000 {
		0o040000 => FileType::Directory,
		0o120000 => FileType::Symlink,
		0o010000 => FileType::NamedPipe,
		0o140000 => FileType::Socket,
		0o020000 => FileType::CharDevice,
		0o060000 => FileType::BlockDevice,
		_ => FileType::RegularFile,
	}
}

fn perm(mode: Mode, umask: Mode) -> u32 {
	u32::from(mode.bits() & !umask.bits())
}

fn done(reply: ReplyEmpty, result: io::Result<()>) {
	match result {
		Ok(()) => reply.ok(),
		Err(e) => reply.error(e.into()),
	}
}

fn xattr(reply: ReplyXattr, size: u32, data: &[u8]) {
	if size == 0 {
		reply.size(data.len() as u32);
	} else if data.len() > size as usize {
		reply.error(Errno::ERANGE);
	} else {
		reply.data(data);
	}
}

impl Filesystem for CacheFs {
	fn init(&mut self, _req: &Request, config: &mut KernelConfig) -> io::Result<()> {
		let wanted = [
			InitFlags::FUSE_PARALLEL_DIROPS,
			InitFlags::FUSE_HANDLE_KILLPRIV_V2,
			InitFlags::FUSE_CACHE_SYMLINKS,
		];
		for flag in wanted {
			let _ = config.add_capabilities(flag);
		}
		let _ = config.set_max_write(MAX_IO);
		let _ = config.set_max_readahead(MAX_IO);
		let _ = config.set_max_background(64);
		Ok(())
	}

	fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
		match self.space.lookup(parent.0, name.as_bytes()) {
			Ok(Some(attr)) => reply.entry(&TTL, &self.attr(&attr), GENERATION),
			Ok(None) => {
				let epoch = Time { secs: 0, nanos: 0 };
				let absent = Attr {
					ino: 0,
					mode: 0,
					nlink: 0,
					rdev: 0,
					size: 0,
					atime: epoch,
					mtime: epoch,
					ctime: epoch,
				};
				reply.entry(&TTL, &self.attr(&absent), GENERATION);
			}
			Err(e) => reply.error(e.into()),
		}
	}

	fn forget(&self, _req: &Request, ino: INodeNo, nlookup: u64) {
		self.space.forget(ino.0, nlookup);
	}

	fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
		match self.space.attr(ino.0) {
			Ok(attr) => reply.attr(&TTL, &self.attr(&attr)),
			Err(e) => reply.error(e.into()),
		}
	}

	fn statx(
		&self,
		_req: &Request,
		_ino: INodeNo,
		_fh: Option<FileHandle>,
		_mask: StatxMask,
		reply: ReplyStatx,
	) {
		reply.error(Errno::ENOSYS);
	}

	fn flush(
		&self,
		_req: &Request,
		_ino: INodeNo,
		_fh: FileHandle,
		_lock_owner: LockOwner,
		reply: ReplyEmpty,
	) {
		reply.error(Errno::ENOSYS);
	}

	fn fsync(
		&self,
		_req: &Request,
		_ino: INodeNo,
		_fh: FileHandle,
		_datasync: bool,
		reply: ReplyEmpty,
	) {
		reply.error(Errno::ENOSYS);
	}

	fn setattr(
		&self,
		_req: &Request,
		ino: INodeNo,
		changes: SetAttr,
		_fh: Option<FileHandle>,
		_kill_suid_gid: bool,
		reply: ReplyAttr,
	) {
		if changes.uid.is_some_and(|u| u != self.uid) || changes.gid.is_some_and(|g| g != self.gid)
		{
			return reply.error(Errno::EPERM);
		}
		let changes = Changes {
			mode: changes.mode.map(|m| m.bits().into()),
			size: changes.size,
			atime: changes.atime.map(moment),
			mtime: changes.mtime.map(moment),
			ctime: changes.ctime.map(stamp),
		};
		match self.space.set_attr(ino.0, changes) {
			Ok(attr) => reply.attr(&TTL, &self.attr(&attr)),
			Err(e) => reply.error(e.into()),
		}
	}

	fn readlink(&self, _req: &Request, ino: INodeNo, reply: ReplyData) {
		match self.space.readlink(ino.0) {
			Ok(target) => reply.data(&target),
			Err(e) => reply.error(e.into()),
		}
	}

	fn mknod(
		&self,
		_req: &Request,
		parent: INodeNo,
		name: &OsStr,
		kind: FileType,
		mode: Mode,
		umask: Mode,
		rdev: u32,
		_owner: Owner,
		_security_contexts: &[SecurityContext<'_>],
		reply: ReplyEntry,
	) {
		let file_type = match kind {
			FileType::RegularFile => 0o100000,
			FileType::NamedPipe => 0o010000,
			FileType::Socket => 0o140000,
			_ => return reply.error(Errno::EPERM),
		};
		let mode = file_type | perm(mode, umask);
		let made = self
			.space
			.create_node(parent.0, name.as_bytes(), mode, rdev, b"");
		self.entry(reply, made);
	}

	fn mkdir(
		&self,
		_req: &Request,
		parent: INodeNo,
		name: &OsStr,
		mode: Mode,
		umask: Mode,
		_owner: Owner,
		_security_contexts: &[SecurityContext<'_>],
		reply: ReplyEntry,
	) {
		let made = self
			.space
			.mkdir(parent.0, name.as_bytes(), perm(mode, umask));
		self.entry(reply, made);
	}

	fn unlink(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
		done(reply, self.space.remove(parent.0, name.as_bytes(), false));
	}

	fn rmdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
		done(reply, self.space.remove(parent.0, name.as_bytes(), true));
	}

	fn symlink(
		&self,
		_req: &Request,
		parent: INodeNo,
		link_name: &OsStr,
		target: &Path,
		_owner: Owner,
		_security_contexts: &[SecurityContext<'_>],
		reply: ReplyEntry,
	) {
		let target = target.as_os_str().as_bytes();
		let made = self.space.symlink(parent.0, link_name.as_bytes(), target);
		self.entry(reply, made);
	}

	fn rename(
		&self,
		_req: &Request,
		parent: INodeNo,
		name: &OsStr,
		newparent: INodeNo,
		newname: &OsStr,
		flags: RenameFlags,
		_owner: Option<Owner>,
		reply: ReplyEmpty,
	) {
		if flags.contains(RenameFlags::RENAME_WHITEOUT) {
			return reply.error(Errno::EINVAL);
		}
		done(
			reply,
			self.space.rename(
				parent.0,
				name.as_bytes(),
				newparent.0,
				newname.as_bytes(),
				!flags.contains(RenameFlags::RENAME_NOREPLACE),
				flags.contains(RenameFlags::RENAME_EXCHANGE),
			),
		);
	}

	fn link(
		&self,
		_req: &Request,
		ino: INodeNo,
		newparent: INodeNo,
		newname: &OsStr,
		reply: ReplyEntry,
	) {
		let linked = self.space.link(ino.0, newparent.0, newname.as_bytes());
		self.entry(reply, linked);
	}

	fn open(
		&self,
		_req: &Request,
		ino: INodeNo,
		flags: OpenFlags,
		_kill_suid_gid: bool,
		reply: ReplyOpen,
	) {
		let handle = if flags.acc_mode() == OpenAccMode::O_RDONLY {
			READER
		} else {
			self.writers.add(ino.0);
			WRITER
		};
		reply.opened(handle, FopenFlags::FOPEN_KEEP_CACHE);
	}

	fn create(
		&self,
		_req: &Request,
		parent: INodeNo,
		name: &OsStr,
		mode: Mode,
		umask: Mode,
		_flags: OpenFlags,
		_kill_suid_gid: bool,
		_owner: Owner,
		_security_contexts: &[SecurityContext<'_>],
		reply: ReplyCreate,
	) {
		let made = self
			.space
			.create_file(parent.0, name.as_bytes(), perm(mode, umask));
		match made {
			Ok(attr) => {
				self.writers.add(attr.ino);
				let flags = FopenFlags::FOPEN_KEEP_CACHE;
				reply.created(&TTL, &self.attr(&attr), GENERATION, WRITER, flags);
			}
			Err(e) => reply.error(e.into()),
		}
	}

	fn release(
		&self,
		_req: &Request,
		ino: INodeNo,
		fh: FileHandle,
		_flags: OpenFlags,
		_lock_owner: Option<LockOwner>,
		_flush: bool,
		reply: ReplyEmpty,
	) {
		if fh == WRITER {
			self.writers.remove(ino.0);
		}
		reply.ok();
	}

	fn read(
		&self,
		_req: &Request,
		ino: INodeNo,
		_fh: FileHandle,
		offset: u64,
		size: u32,
		_flags: OpenFlags,
		_lock_owner: Option<LockOwner>,
		reply: ReplyData,
	) {
		match self.space.read(ino.0, offset, size as usize) {
			Ok(data) => reply.data(&data),
			Err(e) => reply.error(e.into()),
		}
	}

	fn write(
		&self,
		_req: &Request,
		ino: INodeNo,
		_fh: FileHandle,
		offset: u64,
		data: &[u8],
		_write_flags: WriteFlags,
		_flags: OpenFlags,
		_lock_owner: Option<LockOwner>,
		reply: ReplyWrite,
	) {
		match self.space.write(ino.0, offset, data) {
			Ok(()) => reply.written(data.len() as u32),
			Err(e) => reply.error(e.into()),
		}
	}

	fn fallocate(
		&self,
		_req: &Request,
		ino: INodeNo,
		_fh: FileHandle,
		offset: u64,
		length: u64,
		mode: FallocateFlags,
		reply: ReplyEmpty,
	) {
		if !FallocateFlags::FALLOC_FL_KEEP_SIZE.contains(mode) {
			return reply.error(Errno::EOPNOTSUPP);
		}
		let keep_size = mode.contains(FallocateFlags::FALLOC_FL_KEEP_SIZE);
		done(reply, self.space.allocate(ino.0, offset, length, keep_size));
	}

	fn opendir(&self, _req: &Request, _ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
		let handle = self.next.fetch_add(1, Ordering::Relaxed);
		reply.opened(FileHandle(handle), FopenFlags::empty());
	}

	fn readdir(
		&self,
		_req: &Request,
		ino: INodeNo,
		fh: FileHandle,
		offset: u64,
		mut reply: ReplyDirectory,
	) {
		let listing = if offset == 0 {
			match self.space.readdir(ino.0) {
				Ok(entries) => {
					let listing = Arc::new(entries);
					self.listings.lock().unwrap().insert(fh.0, listing.clone());
					listing
				}
				Err(e) => return reply.error(e.into()),
			}
		} else {
			match self.listings.lock().unwrap().get(&fh.0) {
				Some(listing) => listing.clone(),
				None => return reply.error(Errno::EINVAL),
			}
		};
		for (i, e) in listing.iter().enumerate().skip(offset as usize) {
			let name = OsStr::from_bytes(&e.name);
			if reply.add(INodeNo(e.ino), i as u64 + 1, kind(e.mode), name) {
				break;
			}
		}
		reply.ok();
	}

	fn releasedir(
		&self,
		_req: &Request,
		_ino: INodeNo,
		fh: FileHandle,
		_flags: OpenFlags,
		reply: ReplyEmpty,
	) {
		self.listings.lock().unwrap().remove(&fh.0);
		reply.ok();
	}

	fn statfs(&self, _req: &Request, _ino: INodeNo, reply: ReplyStatfs) {
		match rustix::fs::statvfs(&self.state) {
			Ok(s) => reply.statfs(
				s.f_blocks,
				s.f_bfree,
				s.f_bavail,
				s.f_files,
				s.f_ffree,
				BLOCK,
				255,
				s.f_frsize as u32,
			),
			Err(e) => reply.error(io::Error::from(e).into()),
		}
	}

	fn setxattr(
		&self,
		_req: &Request,
		ino: INodeNo,
		name: &OsStr,
		value: &[u8],
		flags: XattrFlags,
		_position: u32,
		_kill_sgid: bool,
		reply: ReplyEmpty,
	) {
		if !name.as_bytes().starts_with(b"user.") {
			return reply.error(Errno::EOPNOTSUPP);
		}
		done(
			reply,
			self.space.set_xattr(
				ino.0,
				name.as_bytes(),
				value,
				flags.contains(XattrFlags::XATTR_CREATE),
				flags.contains(XattrFlags::XATTR_REPLACE),
			),
		);
	}

	fn getxattr(&self, _req: &Request, ino: INodeNo, name: &OsStr, size: u32, reply: ReplyXattr) {
		match self.space.xattr(ino.0, name.as_bytes()) {
			Ok(Some(value)) => xattr(reply, size, &value),
			Ok(None) => reply.error(Errno::NO_XATTR),
			Err(e) => reply.error(e.into()),
		}
	}

	fn listxattr(&self, _req: &Request, ino: INodeNo, size: u32, reply: ReplyXattr) {
		match self.space.xattrs(ino.0) {
			Ok(names) => {
				let list: Vec<u8> = names
					.iter()
					.flat_map(|n| n.iter().copied().chain([0]))
					.collect();
				xattr(reply, size, &list);
			}
			Err(e) => reply.error(e.into()),
		}
	}

	fn removexattr(&self, _req: &Request, ino: INodeNo, name: &OsStr, reply: ReplyEmpty) {
		done(reply, self.space.remove_xattr(ino.0, name.as_bytes()));
	}
}
