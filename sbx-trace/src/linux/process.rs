use std::{collections::BTreeSet, fs, os::unix::ffi::OsStringExt};

use libc::pid_t;

use crate::record::tidy;

const PAGE: u64 = 4096;
const FIRST: u64 = 256;

fn read(pid: pid_t, at: u64, into: &mut [u8]) -> Option<usize> {
	let local = libc::iovec {
		iov_base: into.as_mut_ptr().cast(),
		iov_len: into.len(),
	};
	let remote = libc::iovec {
		iov_base: at as *mut _,
		iov_len: into.len(),
	};
	let got = unsafe { libc::process_vm_readv(pid, &local, 1, &remote, 1, 0) };
	usize::try_from(got).ok().filter(|got| *got > 0)
}

pub fn memory(pid: pid_t, at: u64, len: usize) -> Option<Vec<u8>> {
	let mut bytes = vec![0; len];
	(read(pid, at, &mut bytes)? == len).then_some(bytes)
}

pub fn text(pid: pid_t, at: u64, into: &mut Vec<u8>) -> Option<()> {
	into.clear();
	if at == 0 {
		return None;
	}
	while into.len() < libc::PATH_MAX as usize {
		let from = at + into.len() as u64;
		let len = if into.is_empty() { FIRST } else { PAGE }.min(PAGE - from % PAGE);
		let have = into.len();
		into.resize(have + len as usize, 0);
		let got = read(pid, from, &mut into[have..])?;
		if let Some(end) = into[have..have + got].iter().position(|b| *b == 0) {
			into.truncate(have + end);
			return Some(());
		}
		into.truncate(have + got);
	}
	None
}

fn link(path: &str) -> Option<Vec<u8>> {
	const DELETED: &[u8] = b" (deleted)";
	let mut target = fs::read_link(path).ok()?.into_os_string().into_vec();
	if !target.starts_with(b"/") {
		return None;
	}
	if target.ends_with(DELETED) {
		target.truncate(target.len() - DELETED.len());
	}
	Some(target)
}

pub fn opened(pid: pid_t, fd: i64) -> Option<Vec<u8>> {
	link(&format!("/proc/{pid}/fd/{fd}"))
}

pub fn absolute(pid: pid_t, dir: Option<u64>, path: &mut Vec<u8>) -> Option<()> {
	if !path.starts_with(b"/") {
		let mut base = match dir.map(|fd| fd as i32) {
			None | Some(libc::AT_FDCWD) => link(&format!("/proc/{pid}/cwd"))?,
			Some(fd) => opened(pid, fd.into())?,
		};
		base.push(b'/');
		path.splice(0..0, base);
	}
	tidy(path);
	Some(())
}

pub fn names(entries: &[u8], name_at: usize, into: &mut BTreeSet<Vec<u8>>) {
	const LENGTH_AT: usize = 16;
	let mut rest = entries;
	while rest.len() > name_at {
		let len = u16::from_ne_bytes([rest[LENGTH_AT], rest[LENGTH_AT + 1]]) as usize;
		if len <= name_at || len > rest.len() {
			return;
		}
		let name = &rest[name_at..len];
		let name = &name[..name.iter().position(|b| *b == 0).unwrap_or(name.len())];
		if name != b"." && name != b".." {
			into.insert(name.to_vec());
		}
		rest = &rest[len..];
	}
}
