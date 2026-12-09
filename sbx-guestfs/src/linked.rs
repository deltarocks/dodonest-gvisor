use std::path::{Component, Path, PathBuf};

use anyhow::{Result, bail};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Linked {
	No,
	Correct,
	Other(String),
	Unknown(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mapping {
	pub virtual_root: String,
	pub targets: Vec<String>,
}

fn u32_at(buf: &[u8], at: usize) -> Result<u32> {
	match buf.get(at..at + 4) {
		Some(b) => Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]])),
		None => bail!("bind filter mappings end early at {at}"),
	}
}

fn utf16_at(buf: &[u8], offset: u32, length: u32) -> Result<String> {
	let (offset, length) = (offset as usize, length as usize);
	let Some(bytes) = buf.get(offset..offset + length) else {
		bail!("bind filter mapping string at {offset}+{length} is outside the reply");
	};
	let units: Vec<u16> = bytes.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect();
	Ok(String::from_utf16_lossy(&units))
}

pub fn parse_mappings(buf: &[u8]) -> Result<Vec<Mapping>> {
	let count = u32_at(buf, 8)? as usize;
	let mut mappings = Vec::with_capacity(count);
	for i in 0..count {
		let entry = 12 + i * 20;
		let virtual_root = utf16_at(buf, u32_at(buf, entry + 4)?, u32_at(buf, entry)?)?;
		let target_count = u32_at(buf, entry + 12)? as usize;
		let targets_at = u32_at(buf, entry + 16)? as usize;
		let mut targets = Vec::with_capacity(target_count);
		for t in 0..target_count {
			let target = targets_at + t * 8;
			targets.push(utf16_at(buf, u32_at(buf, target + 4)?, u32_at(buf, target)?)?);
		}
		mappings.push(Mapping { virtual_root, targets });
	}
	Ok(mappings)
}

pub fn instance_volume(entry: &[u8]) -> Option<String> {
	if u32_at(entry, 0).ok()? != 0 {
		return None;
	}
	let field = |at: usize| entry.get(at..at + 2).map(|b| u32::from(u16::from_le_bytes([b[0], b[1]])));
	utf16_at(entry, field(14)?, field(12)?).ok()
}

pub fn no_instance_on(volumes: &[String], device: &str) -> bool {
	let nt = |name: &str| name.get(..8).is_some_and(|prefix| prefix.eq_ignore_ascii_case(r"\Device\"));
	nt(device) && volumes.iter().all(|volume| nt(volume) && !same_nt(volume, device))
}

pub fn unc_nt(path: &str) -> Option<String> {
	let rest = path.strip_prefix(r"\\?\UNC\").or_else(|| path.strip_prefix(r"\\").filter(|r| !r.starts_with(r"?\")))?;
	Some(format!(r"\Device\Mup\{}", rest.trim_end_matches('\\')))
}

pub fn same_nt(a: &str, b: &str) -> bool {
	a.trim_end_matches('\\').eq_ignore_ascii_case(b.trim_end_matches('\\'))
}

pub fn matching(mappings: &[Mapping], root_nt: &str, backing_nt: Option<&str>) -> Linked {
	let Some(mapping) = mappings.iter().find(|m| same_nt(&m.virtual_root, root_nt)) else {
		return Linked::No;
	};
	match (backing_nt, mapping.targets.as_slice()) {
		(Some(backing), [target]) if same_nt(target, backing) => Linked::Correct,
		(_, targets) => Linked::Other(format!("linked to {}", targets.join(", "))),
	}
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mount {
	pub device: String,
	pub root: PathBuf,
	pub point: PathBuf,
}

fn unescape(field: &str) -> String {
	let bytes = field.as_bytes();
	let mut out = Vec::with_capacity(bytes.len());
	let mut i = 0;
	while i < bytes.len() {
		if bytes[i] == b'\\' && i + 3 < bytes.len() && bytes[i + 1..i + 4].iter().all(|b| (b'0'..=b'7').contains(b)) {
			out.push((bytes[i + 1] - b'0') * 64 + (bytes[i + 2] - b'0') * 8 + (bytes[i + 3] - b'0'));
			i += 4;
		} else {
			out.push(bytes[i]);
			i += 1;
		}
	}
	String::from_utf8_lossy(&out).into_owned()
}

pub fn parse_mountinfo(text: &str) -> Vec<Mount> {
	text.lines()
		.filter_map(|line| {
			let mut fields = line.split(' ');
			let (_, _, device, root, point) = (fields.next()?, fields.next()?, fields.next()?, fields.next()?, fields.next()?);
			Some(Mount { device: device.to_owned(), root: PathBuf::from(unescape(root)), point: PathBuf::from(unescape(point)) })
		})
		.collect()
}

fn top_at<'a>(mounts: &'a [Mount], point: &Path) -> Option<&'a Mount> {
	mounts.iter().rev().find(|m| m.point == point)
}

fn source_of(mounts: &[Mount], path: &Path) -> Option<(String, PathBuf)> {
	let mount = mounts
		.iter()
		.filter(|m| path.starts_with(&m.point))
		.max_by_key(|m| m.point.components().count())?;
	let below = path.strip_prefix(&mount.point).ok()?;
	let root = if below.as_os_str().is_empty() { mount.root.clone() } else { mount.root.join(below) };
	Some((mount.device.clone(), root))
}

fn normal(path: &Path) -> PathBuf {
	let mut out = PathBuf::new();
	for c in path.components() {
		match c {
			Component::CurDir => {}
			Component::ParentDir => {
				out.pop();
			}
			c => out.push(c),
		}
	}
	out
}

pub fn mounted(mounts: &[Mount], root: &Path, backing: &Path, owned: &[(PathBuf, PathBuf)]) -> Linked {
	let (root, backing) = (normal(root), normal(backing));
	let Some(top) = top_at(mounts, &root) else {
		return Linked::No;
	};
	if source_of(mounts, &backing) != Some((top.device.clone(), top.root.clone())) {
		return Linked::Other(format!("it holds {} of device {}", top.root.display(), top.device));
	}
	for (dir, local) in owned {
		let (dir, local) = (normal(dir), normal(local));
		let Some(top) = top_at(mounts, &dir) else {
			return Linked::Other(format!("{} is not mounted", dir.display()));
		};
		if source_of(mounts, &local) != Some((top.device.clone(), top.root.clone())) {
			return Linked::Other(format!("{} is not {}", dir.display(), local.display()));
		}
	}
	Linked::Correct
}

#[cfg(test)]
mod tests {
	use super::*;

	const REPLY: [u8; 174] = [
		0xae, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0x40, 0, 0, 0, 0x20, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0x60, 0, 0, 0, b'\\', 0,
		b'D', 0, b'e', 0, b'v', 0, b'i', 0, b'c', 0, b'e', 0, b'\\', 0, b'H', 0, b'a', 0, b'r', 0, b'd', 0, b'd', 0, b'i', 0,
		b's', 0, b'k', 0, b'V', 0, b'o', 0, b'l', 0, b'u', 0, b'm', 0, b'e', 0, b'6', 0, b'\\', 0, b't', 0, b'7', 0, b'5', 0,
		b'\\', 0, b'r', 0, b'o', 0, b'o', 0, b't', 0, 0x46, 0, 0, 0, 0x68, 0, 0, 0, b'\\', 0, b'D', 0, b'e', 0, b'v', 0, b'i',
		0, b'c', 0, b'e', 0, b'\\', 0, b'M', 0, b'u', 0, b'p', 0, b'\\', 0, b'1', 0, b'9', 0, b'2', 0, b'.', 0, b'1', 0, b'6',
		0, b'8', 0, b'.', 0, b'4', 0, b'9', 0, b'.', 0, b'1', 0, b'\\', 0, b'w', 0, b's', 0, b'\\', 0, b'p', 0, b'r', 0, b'o',
		0, b'j', 0, b'e', 0, b'c', 0, b't', 0,
	];

	#[test]
	fn reads_a_bind_filter_mapping_list() {
		let mappings = parse_mappings(&REPLY).unwrap();
		assert_eq!(
			mappings,
			[Mapping {
				virtual_root: r"\Device\HarddiskVolume6\t75\root".to_owned(),
				targets: vec![r"\Device\Mup\192.168.49.1\ws\project".to_owned()],
			}]
		);
		assert_eq!(parse_mappings(&[12, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]).unwrap(), []);
		assert!(parse_mappings(&REPLY[..100]).is_err());
	}

	fn instance_entry(volume: &str) -> Vec<u8> {
		let names = ["bindflt Instance", "409800", volume, "bindflt"];
		let mut entry = vec![0u8; 20];
		let mut strings = Vec::new();
		for (i, name) in names.iter().enumerate() {
			let bytes: Vec<u8> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
			entry[4 + i * 4..6 + i * 4].copy_from_slice(&(bytes.len() as u16).to_le_bytes());
			entry[6 + i * 4..8 + i * 4].copy_from_slice(&((20 + strings.len()) as u16).to_le_bytes());
			strings.extend(bytes);
		}
		entry.extend(strings);
		entry
	}

	#[test]
	fn reads_the_volume_of_a_filter_instance() {
		assert_eq!(instance_volume(&instance_entry(r"\Device\HarddiskVolume6")).as_deref(), Some(r"\Device\HarddiskVolume6"));
		assert_eq!(instance_volume(&instance_entry(r"\Device\HarddiskVolume6")[..40]), None);
		assert_eq!(instance_volume(&[0; 10]), None);
		let mut chained = instance_entry(r"\Device\HarddiskVolume6");
		chained[0] = 112;
		assert_eq!(instance_volume(&chained), None);
	}

	#[test]
	fn bindflt_without_an_instance_on_the_volume_is_told_apart() {
		let device = r"\Device\HarddiskVolume6";
		let volumes = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
		assert!(no_instance_on(&[], device));
		assert!(no_instance_on(&volumes(&[r"\Device\HarddiskVolume3"]), device));
		assert!(!no_instance_on(&volumes(&[r"\Device\HarddiskVolume3", r"\device\harddiskvolume6"]), device));
		assert!(!no_instance_on(&volumes(&["D:"]), device));
		assert!(!no_instance_on(&[], "D:"));
	}

	#[test]
	fn a_unc_backing_is_a_mup_path() {
		assert_eq!(unc_nt(r"\\192.168.49.1\ws\project").as_deref(), Some(r"\Device\Mup\192.168.49.1\ws\project"));
		assert_eq!(unc_nt(r"\\?\UNC\sbx-share\ws\project\").as_deref(), Some(r"\Device\Mup\sbx-share\ws\project"));
		assert_eq!(unc_nt(r"D:\ws\project"), None);
		assert_eq!(unc_nt(r"\\?\D:\ws"), None);
	}

	#[test]
	fn a_mapping_matches_root_and_backing() {
		let mappings = parse_mappings(&REPLY).unwrap();
		let root = r"\Device\HarddiskVolume6\T75\Root";
		assert_eq!(matching(&mappings, root, Some(r"\Device\Mup\192.168.49.1\WS\project\")), Linked::Correct);
		assert!(matches!(matching(&mappings, root, Some(r"\Device\Mup\192.168.49.1\ws\other")), Linked::Other(_)));
		assert!(matches!(matching(&mappings, root, None), Linked::Other(_)));
		assert_eq!(matching(&mappings, r"\Device\HarddiskVolume6\t75\elsewhere", None), Linked::No);
	}

	const MOUNTINFO: &str = "\
22 1 259:2 / / rw,relatime - btrfs /dev/root rw
40 22 0:60 / /mnt/ws rw,relatime - cifs //10.0.2.2/ws rw
41 22 259:2 /var/vm/local/target /var/vm/local/target rw - btrfs /dev/root rw
50 22 0:60 /project /ws/project rw,relatime - cifs //10.0.2.2/ws rw
51 50 259:2 /var/vm/local/target /ws/project/target rw,relatime - btrfs /dev/root rw
60 22 259:2 /tmp/with\\040space /mnt/with\\040space rw - btrfs /dev/root rw
";

	#[test]
	fn a_bind_mount_layout_is_read_from_mountinfo() {
		let mounts = parse_mountinfo(MOUNTINFO);
		assert_eq!(mounts[5].point, PathBuf::from("/mnt/with space"));
		let owned = [(PathBuf::from("/ws/project/target"), PathBuf::from("/var/vm/local/target"))];
		assert_eq!(mounted(&mounts, Path::new("/ws/project"), Path::new("/mnt/ws/project"), &owned), Linked::Correct);
		assert!(matches!(mounted(&mounts, Path::new("/ws/project"), Path::new("/mnt/ws/other"), &owned), Linked::Other(_)));
		let other_local = [(PathBuf::from("/ws/project/target"), PathBuf::from("/var/vm/elsewhere"))];
		assert!(matches!(
			mounted(&mounts, Path::new("/ws/project"), Path::new("/mnt/ws/project"), &other_local),
			Linked::Other(_)
		));
		let unmounted = [(PathBuf::from("/ws/project/cache"), PathBuf::from("/var/vm/local/cache"))];
		assert!(matches!(
			mounted(&mounts, Path::new("/ws/project"), Path::new("/mnt/ws/project"), &unmounted),
			Linked::Other(_)
		));
		assert_eq!(mounted(&mounts, Path::new("/ws/other"), Path::new("/mnt/ws/project"), &owned), Linked::No);
	}
}
