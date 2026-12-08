use std::path::PathBuf;
use std::process::Command;

use anyhow::{Context, Result, bail};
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

fn run(command: &mut Command, what: &str) -> Result<String> {
	let output = command.output().with_context(|| format!("starting {what}"))?;
	let text = String::from_utf8_lossy(&output.stdout).into_owned() + &String::from_utf8_lossy(&output.stderr);
	if !output.status.success() {
		bail!("{what} failed ({}): {}", output.status, text.trim());
	}
	Ok(text)
}

#[cfg(windows)]
pub fn map(spec: &ShareSpec) -> Result<PathBuf> {
	let unc = spec.unc();
	let mut net = Command::new("net.exe");
	net.arg("use");
	if let Some(letter) = &spec.mount {
		net.arg(letter);
	}
	net.arg(&unc)
		.arg(format!("/TCPPORT:{}", spec.port))
		.arg(format!("/user:{}", spec.user))
		.arg(&spec.secret)
		.arg("/persistent:no");
	run(&mut net, "net use")?;
	Ok(match &spec.mount {
		Some(letter) => PathBuf::from(format!(r"{}\", letter.trim_end_matches('\\'))),
		None => PathBuf::from(unc),
	})
}

#[cfg(windows)]
pub fn unmap(spec: &ShareSpec) -> Result<()> {
	let target = spec.mount.clone().unwrap_or_else(|| spec.unc());
	run(Command::new("net.exe").args(["use", &target, "/delete", "/y"]), "net use /delete")?;
	Ok(())
}

#[cfg(target_os = "linux")]
pub fn map(spec: &ShareSpec) -> Result<PathBuf> {
	let Some(mount) = &spec.mount else {
		bail!("a Linux guest needs a mount point for the share");
	};
	std::fs::create_dir_all(mount)?;
	let options = format!(
		"port={},username={},password={},vers=3.1.1,seal,noperm",
		spec.port, spec.user, spec.secret
	);
	run(
		Command::new("mount")
			.args(["-t", "cifs"])
			.arg(format!("//{}/{}", spec.server, spec.share))
			.arg(mount)
			.args(["-o", &options]),
		"mount -t cifs",
	)?;
	Ok(PathBuf::from(mount))
}

#[cfg(target_os = "linux")]
pub fn unmap(spec: &ShareSpec) -> Result<()> {
	let Some(mount) = &spec.mount else {
		bail!("a Linux guest needs a mount point for the share");
	};
	rustix::mount::unmount(mount.as_str(), rustix::mount::UnmountFlags::empty())?;
	Ok(())
}
