use std::{fs, io};

use rustix::{
	io::Errno,
	mount::{MountPropagationFlags, mount_change},
	process::{getegid, geteuid},
	thread::{UnshareFlags, unshare_unsafe},
};

#[derive(Debug, PartialEq, thiserror::Error)]
enum Missing {
	#[error("they are turned off. Set the sysctl {0} to a number above 0")]
	Off(&'static str),
	#[error("they are allowed for root only. Set the sysctl kernel.unprivileged_userns_clone to 1")]
	RootOnly,
	#[error(
		"AppArmor restricts them. Set the sysctl kernel.apparmor_restrict_unprivileged_userns to 0, \
		or give sbx-cachefs an AppArmor profile that allows userns"
	)]
	AppArmor,
	#[error("as many as allowed are in use. Raise the sysctl {0}")]
	Limit(&'static str),
	#[error("this kernel is built without them (CONFIG_USER_NS)")]
	Kernel,
	#[error("this system or the container around it does not allow them ({0})")]
	Denied(Errno),
}

const USER_LIMIT: &str = "user.max_user_namespaces";
const MOUNT_LIMIT: &str = "user.max_mnt_namespaces";

fn cause(error: Errno, sysctl: impl Fn(&str) -> Option<String>) -> Missing {
	let is = |name: &str, value: &str| sysctl(name).is_some_and(|v| v.trim() == value);
	if let Some(limit) = [USER_LIMIT, MOUNT_LIMIT].into_iter().find(|l| is(l, "0")) {
		return Missing::Off(limit);
	}
	match error {
		Errno::NOSPC | Errno::USERS => Missing::Limit(USER_LIMIT),
		Errno::NOSYS | Errno::INVAL => Missing::Kernel,
		_ if is("kernel.unprivileged_userns_clone", "0") => Missing::RootOnly,
		_ if is("kernel.apparmor_restrict_unprivileged_userns", "1") => Missing::AppArmor,
		_ => Missing::Denied(error),
	}
}

fn read_sysctl(name: &str) -> Option<String> {
	fs::read_to_string(format!("/proc/sys/{}", name.replace('.', "/"))).ok()
}

fn try_enter() -> io::Result<()> {
	let (uid, gid) = (geteuid().as_raw(), getegid().as_raw());
	unsafe { unshare_unsafe(UnshareFlags::NEWUSER | UnshareFlags::NEWNS) }?;
	fs::write("/proc/self/setgroups", "deny")?;
	fs::write("/proc/self/uid_map", format!("0 {uid} 1"))?;
	fs::write("/proc/self/gid_map", format!("0 {gid} 1"))?;
	mount_change(
		"/",
		MountPropagationFlags::PRIVATE | MountPropagationFlags::REC,
	)?;
	Ok(())
}

pub fn enter() -> io::Result<()> {
	try_enter().map_err(|e| match Errno::from_io_error(&e) {
		Some(error) => io::Error::other(format!(
			"sbx-cachefs needs user namespaces for ordinary users, but {}",
			cause(error, read_sysctl)
		)),
		None => e,
	})
}

#[cfg(test)]
mod tests {
	use super::*;

	type Sysctls<'a> = &'a [(&'a str, &'a str)];

	fn told(error: Errno, sysctls: Sysctls) -> Missing {
		cause(error, |name| {
			let found = sysctls.iter().find(|(n, _)| *n == name);
			found.map(|(_, value)| format!("{value}\n"))
		})
	}

	#[test]
	fn a_missing_namespace_is_told_by_its_cause() {
		let limits = [(USER_LIMIT, "100"), (MOUNT_LIMIT, "100")];
		let debian = [
			(USER_LIMIT, "100"),
			("kernel.unprivileged_userns_clone", "0"),
		];
		let ubuntu = [
			(USER_LIMIT, "100"),
			("kernel.unprivileged_userns_clone", "1"),
			("kernel.apparmor_restrict_unprivileged_userns", "1"),
		];
		let cases: [(Errno, Sysctls, Missing); 10] = [
			(Errno::NOSPC, &[(USER_LIMIT, "0")], Missing::Off(USER_LIMIT)),
			(
				Errno::NOSPC,
				&[(MOUNT_LIMIT, "0")],
				Missing::Off(MOUNT_LIMIT),
			),
			(Errno::NOSPC, &limits, Missing::Limit(USER_LIMIT)),
			(Errno::USERS, &limits, Missing::Limit(USER_LIMIT)),
			(Errno::PERM, &debian, Missing::RootOnly),
			(Errno::PERM, &ubuntu, Missing::AppArmor),
			(Errno::ACCESS, &ubuntu, Missing::AppArmor),
			(Errno::NOSYS, &[], Missing::Kernel),
			(Errno::INVAL, &[], Missing::Kernel),
			(Errno::PERM, &limits, Missing::Denied(Errno::PERM)),
		];
		for (error, sysctls, missing) in cases {
			assert_eq!(told(error, sysctls), missing, "{error} {sysctls:?}");
			assert!(!missing.to_string().contains("No space"), "{missing}");
		}
	}
}
