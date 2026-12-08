use serde::Serialize;

#[derive(Clone, Debug, Default, Serialize)]
pub struct VolumeState {
	pub dev_drive: bool,
	pub allowed: Vec<String>,
	pub attached: Vec<String>,
	pub changed: bool,
	pub restart_needed: bool,
}

pub fn parse_devdrv_query(text: &str) -> VolumeState {
	let mut state = VolumeState {
		dev_drive: text.contains("trusted developer volume")
			|| (text.contains("developer volume") && !text.contains("not a developer volume")),
		..VolumeState::default()
	};
	let mut section: Option<&mut Vec<String>> = None;
	for line in text.lines() {
		let trimmed = line.trim();
		if trimmed.is_empty() {
			continue;
		}
		if !line.starts_with(char::is_whitespace) {
			section = if trimmed.starts_with("Filters allowed") {
				Some(&mut state.allowed)
			} else if trimmed.starts_with("Filters currently attached") {
				Some(&mut state.attached)
			} else {
				None
			};
			continue;
		}
		if let Some(list) = section.as_mut() {
			list.extend(trimmed.split(',').map(|f| f.trim().to_owned()).filter(|f| !f.is_empty()));
		}
	}
	state
}

#[cfg(windows)]
pub fn prepare(drive: char) -> anyhow::Result<VolumeState> {
	use anyhow::{Context, bail};
	use std::process::Command;
	let query = |drive: char| -> anyhow::Result<VolumeState> {
		let output = Command::new("fsutil.exe")
			.args(["devdrv", "query", &format!("{drive}:")])
			.output()
			.context("starting fsutil devdrv query")?;
		Ok(parse_devdrv_query(&String::from_utf8_lossy(&output.stdout)))
	};
	let mut state = query(drive)?;
	if state.allowed.iter().any(|f| f.eq_ignore_ascii_case("bindflt")) {
		return Ok(state);
	}
	let mut allowed = state.allowed.clone();
	allowed.push("bindflt".to_owned());
	let output = Command::new("fsutil.exe")
		.args(["devdrv", "setfiltersallowed", &allowed.join(",")])
		.output()
		.context("starting fsutil devdrv setfiltersallowed")?;
	if !output.status.success() {
		bail!(
			"fsutil devdrv setfiltersallowed failed: {}",
			String::from_utf8_lossy(&output.stdout).trim()
		);
	}
	state = query(drive)?;
	state.changed = true;
	state.restart_needed = true;
	Ok(state)
}

#[cfg(target_os = "linux")]
pub fn prepare(_drive: char) -> anyhow::Result<VolumeState> {
	Ok(VolumeState::default())
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn reads_a_dev_drive_with_bindflt_allowed() {
		let text = "This is a trusted developer volume.\nDeveloper volumes are protected by antivirus filter.\nFilters allowed on any developer volume:\n    bindflt\nFilters currently attached to this developer volume:\n    WdFilter\n";
		let state = parse_devdrv_query(text);
		assert!(state.dev_drive);
		assert_eq!(state.allowed, ["bindflt"]);
		assert_eq!(state.attached, ["WdFilter"]);
	}

	#[test]
	fn reads_a_plain_volume() {
		let state = parse_devdrv_query("This is not a developer volume.\n");
		assert!(!state.dev_drive);
		assert!(state.allowed.is_empty());
	}
}
