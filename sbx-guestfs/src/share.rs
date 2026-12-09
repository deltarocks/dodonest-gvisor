use std::path::PathBuf;
#[cfg(target_os = "linux")]
use std::process::Command;

#[cfg(target_os = "linux")]
use anyhow::Context;
use anyhow::{Result, bail};
use serde::Deserialize;

#[derive(Clone, Debug, Deserialize)]
pub struct ShareSpec {
	pub server: String,
	pub share: String,
	pub port: u16,
	pub user: String,
	pub secret: String,
	pub mount: Option<String>,
}

impl ShareSpec {
	pub fn unc(&self) -> String {
		format!(r"\\{}\{}", self.server, self.share)
	}
}

#[cfg(windows)]
pub const TRANSIENT_ERRORS: [i32; 4] = [
	windows_sys::Win32::Foundation::ERROR_NETNAME_DELETED as i32,
	windows_sys::Win32::Foundation::ERROR_SEM_TIMEOUT as i32,
	windows_sys::Win32::Foundation::WAIT_TIMEOUT as i32,
	windows_sys::Win32::Foundation::ERROR_TIMEOUT as i32,
];

#[cfg(target_os = "linux")]
pub const TRANSIENT_ERRORS: [i32; 6] = [
	rustix::io::Errno::AGAIN.raw_os_error(),
	rustix::io::Errno::INTR.raw_os_error(),
	rustix::io::Errno::TIMEDOUT.raw_os_error(),
	rustix::io::Errno::HOSTDOWN.raw_os_error(),
	rustix::io::Errno::CONNABORTED.raw_os_error(),
	rustix::io::Errno::CONNRESET.raw_os_error(),
];

#[cfg(windows)]
pub const CREDENTIAL_ERRORS: [i32; 2] = [
	windows_sys::Win32::Foundation::ERROR_LOGON_FAILURE as i32,
	windows_sys::Win32::Foundation::ERROR_ACCOUNT_LOCKED_OUT as i32,
];

#[cfg(target_os = "linux")]
pub const CREDENTIAL_ERRORS: [i32; 3] = [
	rustix::io::Errno::ACCESS.raw_os_error(),
	rustix::io::Errno::KEYEXPIRED.raw_os_error(),
	rustix::io::Errno::KEYREJECTED.raw_os_error(),
];

pub fn credential_error(error: &std::io::Error) -> bool {
	error.raw_os_error().is_some_and(|code| CREDENTIAL_ERRORS.contains(&code))
}

pub fn os_code(error: &anyhow::Error) -> Option<i32> {
	error.chain().find_map(|e| e.downcast_ref::<std::io::Error>()).and_then(std::io::Error::raw_os_error)
}

pub fn failure(what: &str, error: &anyhow::Error) -> serde_json::Value {
	serde_json::json!({ "failed": what, "code": os_code(error), "message": format!("{error:#}") })
}

pub(crate) fn os_failure(code: i32, context: String) -> anyhow::Error {
	anyhow::Error::new(std::io::Error::from_raw_os_error(code)).context(context)
}

pub fn share_lost(error: &std::io::Error) -> bool {
	use std::io::ErrorKind;
	match error.raw_os_error() {
		Some(code) => !TRANSIENT_ERRORS.contains(&code),
		None => !matches!(error.kind(), ErrorKind::TimedOut | ErrorKind::Interrupted | ErrorKind::WouldBlock),
	}
}

#[cfg(target_os = "linux")]
fn run(command: &mut Command, what: &str) -> Result<String> {
	let output = command.output().with_context(|| format!("starting {what}"))?;
	let text = String::from_utf8_lossy(&output.stdout).into_owned() + &String::from_utf8_lossy(&output.stderr);
	if !output.status.success() {
		let context = format!("{what} failed ({}): {}", output.status, text.trim());
		return Err(match mount_errno(&text) {
			Some(code) => os_failure(code, context),
			None => anyhow::anyhow!(context),
		});
	}
	Ok(text)
}

#[cfg(any(target_os = "linux", test))]
fn mount_errno(text: &str) -> Option<i32> {
	let (_, rest) = text.split_once("mount error(")?;
	rest.split_once(')')?.0.parse().ok()
}

#[cfg(any(windows, test))]
fn transport_option(port: u16) -> [u8; 24] {
	const USE_OPTION_TRANSPORT_PARAMS: u32 = 0x5061_7254;
	const TCP_PORT_SET_FLAG: u32 = 1;
	let mut option = [0u8; 24];
	option[0..4].copy_from_slice(&USE_OPTION_TRANSPORT_PARAMS.to_le_bytes());
	option[4..6].copy_from_slice(&24u16.to_le_bytes());
	option[14..16].copy_from_slice(&port.to_le_bytes());
	option[20..24].copy_from_slice(&TCP_PORT_SET_FLAG.to_le_bytes());
	option
}

#[cfg(windows)]
fn wide(s: &str) -> Vec<u16> {
	s.encode_utf16().chain(Some(0)).collect()
}

#[cfg(windows)]
fn local_name(spec: &ShareSpec) -> Option<String> {
	spec.mount.as_deref().map(|letter| letter.trim_end_matches('\\').to_owned())
}

#[cfg(windows)]
pub fn map(spec: &ShareSpec) -> Result<PathBuf> {
	use std::ptr::null_mut;
	use windows_sys::Win32::NetworkManagement::WNet::{NETRESOURCEW, RESOURCETYPE_DISK, WNetAddConnection4W};
	use windows_sys::Win32::Security::Authentication::Identity::{
		SspiEncodeStringsAsAuthIdentity, SspiFreeAuthIdentity, SspiLocalFree, SspiMarshalAuthIdentity,
	};
	let unc = spec.unc();
	let local = local_name(spec);
	let mut local_w = local.as_deref().map(wide);
	let mut remote_w = wide(&unc);
	let user_w = wide(&spec.user);
	let domain_w = wide("");
	let password_w = wide(&spec.secret);
	let mut identity = null_mut();
	let hr = unsafe { SspiEncodeStringsAsAuthIdentity(user_w.as_ptr(), domain_w.as_ptr(), password_w.as_ptr(), &mut identity) };
	if hr < 0 {
		bail!("SspiEncodeStringsAsAuthIdentity failed: 0x{:08X}", hr as u32);
	}
	let mut length = 0u32;
	let mut auth = null_mut();
	let hr = unsafe { SspiMarshalAuthIdentity(identity, &mut length, &mut auth) };
	unsafe { SspiFreeAuthIdentity(identity) };
	if hr < 0 {
		bail!("SspiMarshalAuthIdentity failed: 0x{:08X}", hr as u32);
	}
	let resource = NETRESOURCEW {
		dwType: RESOURCETYPE_DISK,
		lpLocalName: local_w.as_mut().map_or(null_mut(), |w| w.as_mut_ptr()),
		lpRemoteName: remote_w.as_mut_ptr(),
		..Default::default()
	};
	let option = transport_option(spec.port);
	let status =
		unsafe { WNetAddConnection4W(null_mut(), &resource, auth.cast(), length, 0, option.as_ptr(), option.len() as u32) };
	unsafe { SspiLocalFree(auth.cast()) };
	if status != 0 {
		return Err(os_failure(status as i32, format!("WNetAddConnection4W {unc} failed")));
	}
	Ok(match local {
		Some(letter) => PathBuf::from(format!(r"{letter}\")),
		None => PathBuf::from(unc),
	})
}

#[cfg(windows)]
pub fn unmap(spec: &ShareSpec) -> Result<()> {
	use windows_sys::Win32::NetworkManagement::WNet::WNetCancelConnection2W;
	let target = local_name(spec).unwrap_or_else(|| spec.unc());
	let target_w = wide(&target);
	let status = unsafe { WNetCancelConnection2W(target_w.as_ptr(), 0, 1) };
	if status != 0 {
		return Err(os_failure(status as i32, format!("WNetCancelConnection2W {target} failed")));
	}
	Ok(())
}

#[cfg(target_os = "linux")]
fn cifs_mount(spec: &ShareSpec, mount: &str) -> Command {
	let mut command = Command::new("mount");
	command
		.args(["-t", "cifs"])
		.arg(format!("//{}/{}", spec.server, spec.share))
		.arg(mount)
		.arg("-o")
		.arg(format!("port={},username={},vers=3.1.1,seal,noperm", spec.port, spec.user))
		.env("PASSWD_FD", "0")
		.env_remove("PASSWD")
		.env_remove("PASSWD_FILE")
		.env_remove("SBX_GUESTFS_SECRET");
	command
}

#[cfg(target_os = "linux")]
fn secret_stdin(secret: &str) -> Result<std::io::PipeReader> {
	use std::io::Write;
	let (reader, mut writer) = std::io::pipe().context("creating the password pipe")?;
	writer.write_all(secret.as_bytes()).context("writing the password pipe")?;
	Ok(reader)
}

#[cfg(target_os = "linux")]
pub fn map(spec: &ShareSpec) -> Result<PathBuf> {
	let Some(mount) = &spec.mount else {
		bail!("a Linux guest needs a mount point for the share");
	};
	std::fs::create_dir_all(mount).with_context(|| format!("creating the mount point {mount}"))?;
	run(cifs_mount(spec, mount).stdin(secret_stdin(&spec.secret)?), "mount -t cifs")?;
	Ok(PathBuf::from(mount))
}

#[cfg(target_os = "linux")]
pub fn unmap(spec: &ShareSpec) -> Result<()> {
	let Some(mount) = &spec.mount else {
		bail!("a Linux guest needs a mount point for the share");
	};
	rustix::mount::unmount(mount.as_str(), rustix::mount::UnmountFlags::empty())
		.map_err(std::io::Error::from)
		.with_context(|| format!("unmounting {mount}"))?;
	Ok(())
}

#[cfg(test)]
mod option_tests {
	use super::*;

	#[test]
	fn a_failure_carries_the_os_code_through_its_context() {
		let error = os_failure(1219, "WNetAddConnection4W \\\\s\\ws failed".to_owned()).context("mapping");
		assert_eq!(os_code(&error), Some(1219));
		let value = failure("map", &error);
		assert_eq!(value["failed"], "map");
		assert_eq!(value["code"], 1219);
		assert!(value["message"].as_str().unwrap().starts_with("mapping: WNetAddConnection4W"));
		assert!(value["message"].as_str().unwrap().contains("(os error 1219)"));
	}

	#[test]
	fn a_failure_without_an_os_error_has_a_null_code() {
		let error = anyhow::anyhow!("reading SBX_GUESTFS_SECRET");
		assert_eq!(
			serde_json::to_string(&failure("map", &error)).unwrap(),
			r#"{"code":null,"failed":"map","message":"reading SBX_GUESTFS_SECRET"}"#
		);
	}

	#[test]
	fn the_errno_comes_from_mount_cifs_output() {
		assert_eq!(mount_errno("mount error(13): Permission denied\nRefer to the mount.cifs(8) manual page"), Some(13));
		assert_eq!(mount_errno("mount: /ws: bad option; for several filesystems"), None);
	}

	#[test]
	fn the_transport_option_matches_the_sdk_layout() {
		let option = transport_option(8446);
		assert_eq!(
			option,
			[0x54, 0x72, 0x61, 0x50, 24, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xfe, 0x20, 0, 0, 0, 0, 1, 0, 0, 0]
		);
	}
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
	use super::*;

	#[test]
	fn a_linux_map_failure_reports_its_errno() {
		let mut spec = spec();
		spec.mount = Some("/dev/null/ws".to_owned());
		let error = map(&spec).unwrap_err();
		assert_eq!(os_code(&error), Some(rustix::io::Errno::NOTDIR.raw_os_error()));
		assert!(format!("{error:#}").starts_with("creating the mount point /dev/null/ws: "));
	}

	#[test]
	fn errors_that_mean_the_share_is_lost() {
		use rustix::io::Errno;
		let lost = |e: Errno| share_lost(&std::io::Error::from_raw_os_error(e.raw_os_error()));
		for e in [Errno::NOENT, Errno::NOTDIR, Errno::STALE, Errno::ACCESS, Errno::PERM, Errno::IO, Errno::CONNREFUSED, Errno::NOTCONN, Errno::KEYEXPIRED] {
			assert!(lost(e), "{e:?}");
		}
		for e in [Errno::AGAIN, Errno::INTR, Errno::TIMEDOUT, Errno::HOSTDOWN, Errno::CONNABORTED, Errno::CONNRESET] {
			assert!(!lost(e), "{e:?}");
		}
		assert!(!share_lost(&std::io::Error::from(std::io::ErrorKind::TimedOut)));
	}

	fn spec() -> ShareSpec {
		ShareSpec {
			server: "10.0.2.2".to_owned(),
			share: "ws".to_owned(),
			port: 8446,
			user: "sbx".to_owned(),
			secret: "s3cr,et pass".to_owned(),
			mount: Some("/ws".to_owned()),
		}
	}

	#[test]
	fn the_mount_command_line_has_no_secret() {
		let command = cifs_mount(&spec(), "/ws");
		let args: Vec<String> = command.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
		assert_eq!(args, ["-t", "cifs", "//10.0.2.2/ws", "/ws", "-o", "port=8446,username=sbx,vers=3.1.1,seal,noperm"]);
		assert!(args.iter().all(|a| !a.contains("s3cr")));
		let envs: Vec<(String, Option<String>)> = command
			.get_envs()
			.map(|(k, v)| (k.to_string_lossy().into_owned(), v.map(|v| v.to_string_lossy().into_owned())))
			.collect();
		assert!(envs.contains(&("PASSWD_FD".to_owned(), Some("0".to_owned()))));
		for removed in ["PASSWD", "PASSWD_FILE", "SBX_GUESTFS_SECRET"] {
			assert!(envs.contains(&(removed.to_owned(), None)), "{removed} is not removed");
		}
	}

	#[test]
	fn the_secret_reaches_the_child_on_stdin_as_is() {
		let output = Command::new("cat").stdin(secret_stdin("s3cr,et pass").unwrap()).output().unwrap();
		assert!(output.status.success());
		assert_eq!(output.stdout, b"s3cr,et pass");
	}
}
