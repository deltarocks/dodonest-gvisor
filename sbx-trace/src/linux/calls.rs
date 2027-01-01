use libc::c_long;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Effect {
	Look,
	Write,
	Make,
	Link,
	Remove,
	Move,
}

#[derive(Clone, Copy, Debug)]
pub struct PathArg {
	pub path: usize,
	pub at: Option<usize>,
	pub effect: Effect,
}

#[derive(Clone, Copy, Debug)]
pub enum Flags {
	Arg(usize),
	How(usize),
	#[cfg(target_arch = "x86_64")]
	Create,
}

#[derive(Clone, Copy, Debug)]
pub enum Call {
	Paths(&'static [PathArg]),
	Open {
		path: usize,
		at: Option<usize>,
		flags: Flags,
	},
	List {
		name_at: usize,
	},
}

macro_rules! paths {
	($(($effect:ident $path:literal $(at $at:literal)?)),+) => {
		Call::Paths(&[$(PathArg {
			path: $path,
			at: paths!(@at $($at)?),
			effect: Effect::$effect,
		}),+])
	};
	(@at) => { None };
	(@at $at:literal) => { Some($at) };
}

#[cfg(target_arch = "x86_64")]
const OLD: &[(c_long, Call)] = &[
	(libc::SYS_readlink, paths!((Look 0))),
	(libc::SYS_access, paths!((Look 0))),
	(libc::SYS_stat, paths!((Look 0))),
	(libc::SYS_lstat, paths!((Look 0))),
	(
		libc::SYS_open,
		Call::Open {
			path: 0,
			at: None,
			flags: Flags::Arg(1),
		},
	),
	(
		libc::SYS_creat,
		Call::Open {
			path: 0,
			at: None,
			flags: Flags::Create,
		},
	),
	(libc::SYS_getdents, Call::List { name_at: 18 }),
	(libc::SYS_chmod, paths!((Write 0))),
	(libc::SYS_chown, paths!((Write 0))),
	(libc::SYS_lchown, paths!((Write 0))),
	(libc::SYS_utime, paths!((Write 0))),
	(libc::SYS_utimes, paths!((Write 0))),
	(libc::SYS_futimesat, paths!((Write 1 at 0))),
	(libc::SYS_mkdir, paths!((Make 0))),
	(libc::SYS_mknod, paths!((Make 0))),
	(libc::SYS_symlink, paths!((Link 1))),
	(libc::SYS_link, paths!((Make 1))),
	(libc::SYS_rmdir, paths!((Remove 0))),
	(libc::SYS_unlink, paths!((Remove 0))),
	(libc::SYS_rename, paths!((Remove 0), (Move 1))),
];
#[cfg(not(target_arch = "x86_64"))]
const OLD: &[(c_long, Call)] = &[];

const CALLS: &[(c_long, Call)] = &[
	(
		libc::SYS_openat,
		Call::Open {
			path: 1,
			at: Some(0),
			flags: Flags::Arg(2),
		},
	),
	(
		libc::SYS_openat2,
		Call::Open {
			path: 1,
			at: Some(0),
			flags: Flags::How(2),
		},
	),
	(libc::SYS_statx, paths!((Look 1 at 0))),
	(libc::SYS_newfstatat, paths!((Look 1 at 0))),
	(libc::SYS_faccessat, paths!((Look 1 at 0))),
	(libc::SYS_faccessat2, paths!((Look 1 at 0))),
	(libc::SYS_readlinkat, paths!((Look 1 at 0))),
	(libc::SYS_getdents64, Call::List { name_at: 19 }),
	(libc::SYS_execve, paths!((Look 0))),
	(libc::SYS_execveat, paths!((Look 1 at 0))),
	(libc::SYS_chdir, paths!((Look 0))),
	(libc::SYS_name_to_handle_at, paths!((Look 1 at 0))),
	(libc::SYS_getxattr, paths!((Look 0))),
	(libc::SYS_lgetxattr, paths!((Look 0))),
	(libc::SYS_listxattr, paths!((Look 0))),
	(libc::SYS_llistxattr, paths!((Look 0))),
	(libc::SYS_truncate, paths!((Write 0))),
	(libc::SYS_fchmodat, paths!((Write 1 at 0))),
	(libc::SYS_fchmodat2, paths!((Write 1 at 0))),
	(libc::SYS_fchownat, paths!((Write 1 at 0))),
	(libc::SYS_utimensat, paths!((Write 1 at 0))),
	(libc::SYS_setxattr, paths!((Write 0))),
	(libc::SYS_lsetxattr, paths!((Write 0))),
	(libc::SYS_removexattr, paths!((Write 0))),
	(libc::SYS_lremovexattr, paths!((Write 0))),
	(libc::SYS_mkdirat, paths!((Make 1 at 0))),
	(libc::SYS_mknodat, paths!((Make 1 at 0))),
	(libc::SYS_symlinkat, paths!((Link 2 at 1))),
	(libc::SYS_linkat, paths!((Make 3 at 2))),
	(libc::SYS_unlinkat, paths!((Remove 1 at 0))),
	#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
	(libc::SYS_renameat, paths!((Remove 1 at 0), (Move 3 at 2))),
	(libc::SYS_renameat2, paths!((Remove 1 at 0), (Move 3 at 2))),
];

pub const REFUSED: &[c_long] = &[libc::SYS_io_uring_setup];

pub fn all() -> impl Iterator<Item = (c_long, Call)> {
	OLD.iter().chain(CALLS).copied()
}
