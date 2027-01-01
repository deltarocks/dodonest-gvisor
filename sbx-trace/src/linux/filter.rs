use std::io;

use libc::{
	BPF_ABS, BPF_JEQ, BPF_JMP, BPF_K, BPF_LD, BPF_RET, BPF_W, c_long, sock_filter, sock_fprog,
};

use super::calls;

#[cfg(target_arch = "x86_64")]
const ARCH: u32 = 0xc000_003e;
#[cfg(target_arch = "aarch64")]
const ARCH: u32 = 0xc000_00b7;

const NR_AT: u32 = 0;
const ARCH_AT: u32 = 4;
#[cfg(target_arch = "x86_64")]
const X32: u32 = 0x4000_0000;

pub const KNOWN: u32 = 1;
pub const FOREIGN: u32 = 2;

pub struct Filter(Vec<sock_filter>);

fn op(code: u32, k: u32, then: u8, otherwise: u8) -> sock_filter {
	sock_filter {
		code: code as u16,
		jt: then,
		jf: otherwise,
		k,
	}
}

fn load(at: u32) -> sock_filter {
	op(BPF_LD | BPF_W | BPF_ABS, at, 0, 0)
}

fn give(action: u32) -> sock_filter {
	op(BPF_RET | BPF_K, action, 0, 0)
}

fn on(nr: c_long, action: u32) -> [sock_filter; 2] {
	[op(BPF_JMP | BPF_JEQ | BPF_K, nr as u32, 0, 1), give(action)]
}

impl Filter {
	pub fn new() -> Self {
		let foreign = give(libc::SECCOMP_RET_TRACE | FOREIGN);
		let mut ops = vec![
			load(ARCH_AT),
			op(BPF_JMP | BPF_JEQ | BPF_K, ARCH, 1, 0),
			foreign,
			load(NR_AT),
		];
		#[cfg(target_arch = "x86_64")]
		ops.extend([op(BPF_JMP | libc::BPF_JGE | BPF_K, X32, 0, 1), foreign]);
		for (nr, _) in calls::all() {
			ops.extend(on(nr, libc::SECCOMP_RET_TRACE | KNOWN));
		}
		for nr in calls::REFUSED {
			ops.extend(on(*nr, libc::SECCOMP_RET_ERRNO | libc::ENOSYS as u32));
		}
		ops.push(give(libc::SECCOMP_RET_ALLOW));
		Self(ops)
	}

	/// # Safety
	///
	/// Only for a forked child that is about to run the traced command: it makes system calls
	/// alone, and what it installs stays for the life of the process.
	pub unsafe fn install(&self) -> io::Result<()> {
		let program = sock_fprog {
			len: self.0.len() as u16,
			filter: self.0.as_ptr().cast_mut(),
		};
		if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0
			|| unsafe {
				libc::prctl(
					libc::PR_SET_SECCOMP,
					libc::SECCOMP_MODE_FILTER,
					&program as *const sock_fprog,
				)
			} != 0
		{
			return Err(io::Error::last_os_error());
		}
		Ok(())
	}
}
