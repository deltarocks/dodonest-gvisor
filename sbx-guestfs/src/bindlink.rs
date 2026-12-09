use std::ffi::{OsStr, c_void};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::{Result, bail};
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

use crate::linked::{Linked, Mapping, instance_volume, matching, no_instance_on, parse_mappings, unc_nt};

type CreateBindLink = unsafe extern "system" fn(*const u16, *const u16, u32, u32, *const *const u16) -> i32;
type RemoveBindLink = unsafe extern "system" fn(*const u16) -> i32;
type BfSetupFilter =
	unsafe extern "system" fn(*mut c_void, u32, *const u16, *const u16, *const *const u16, u32) -> i32;
type BfRemoveMapping = unsafe extern "system" fn(*mut c_void, *const u16) -> i32;
type BfGetMappings = unsafe extern "system" fn(u32, *mut c_void, *const u16, *mut c_void, *mut u32, *mut c_void) -> i32;

const BINDFLT_FLAG_USE_CURRENT_SILO_MAPPING: u32 = 0x4;
const BINDFLT_GET_MAPPINGS_FLAG_VOLUME: u32 = 0x1;
const INSTANCE_NOT_FOUND: u32 = windows_sys::Win32::Foundation::ERROR_FLT_INSTANCE_NOT_FOUND as u32;
const NO_MORE_ITEMS: u32 = 0x8007_0000 | windows_sys::Win32::Foundation::ERROR_NO_MORE_ITEMS;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Api {
	CreateBindLink,
	BfSetupFilter,
}

struct Functions {
	api: Api,
	create: Option<CreateBindLink>,
	remove: Option<RemoveBindLink>,
	setup: Option<BfSetupFilter>,
	unmap: Option<BfRemoveMapping>,
	get_mappings: Option<BfGetMappings>,
}

fn wide(s: &OsStr) -> Vec<u16> {
	s.encode_wide().chain(Some(0)).collect()
}

fn functions() -> Result<&'static Functions> {
	static FUNCTIONS: OnceLock<Option<Functions>> = OnceLock::new();
	let found = FUNCTIONS.get_or_init(|| unsafe {
		let module = LoadLibraryW(wide(OsStr::new("bindfltapi.dll")).as_ptr());
		if module.is_null() {
			return None;
		}
		let find = |name: &[u8]| GetProcAddress(module, name.as_ptr());
		let create = find(b"CreateBindLink\0").map(|f| std::mem::transmute::<_, CreateBindLink>(f));
		let remove = find(b"RemoveBindLink\0").map(|f| std::mem::transmute::<_, RemoveBindLink>(f));
		let setup = find(b"BfSetupFilter\0").map(|f| std::mem::transmute::<_, BfSetupFilter>(f));
		let unmap = find(b"BfRemoveMapping\0").map(|f| std::mem::transmute::<_, BfRemoveMapping>(f));
		let get_mappings = find(b"BfGetMappings\0").map(|f| std::mem::transmute::<_, BfGetMappings>(f));
		let forced = std::env::var("SBX_GUESTFS_API").is_ok_and(|v| v == "bf-setup-filter");
		let api = match (create, remove, setup, unmap) {
			(Some(_), Some(_), _, _) if !forced => Api::CreateBindLink,
			(_, _, Some(_), Some(_)) => Api::BfSetupFilter,
			_ => return None,
		};
		Some(Functions { api, create, remove, setup, unmap, get_mappings })
	});
	match found {
		Some(f) => Ok(f),
		None => bail!("bindfltapi.dll has neither CreateBindLink nor BfSetupFilter"),
	}
}

pub fn api() -> Result<Api> {
	Ok(functions()?.api)
}

fn check(hr: i32, what: &str, path: &Path) -> Result<()> {
	if hr >= 0 {
		return Ok(());
	}
	let context = format!("{what} {} failed: 0x{:08X}", path.display(), hr as u32);
	match hr as u32 {
		hr if hr & 0xFFFF_0000 == 0x8007_0000 => Err(crate::share::os_failure((hr & 0xFFFF) as i32, context)),
		_ => Err(anyhow::anyhow!(context)),
	}
}

pub fn create(virtual_path: &Path, backing_path: &Path, exceptions: &[&Path]) -> Result<Api> {
	let f = functions()?;
	let virtual_w = wide(virtual_path.as_os_str());
	let backing_w = wide(backing_path.as_os_str());
	let exceptions_w: Vec<Vec<u16>> = exceptions.iter().map(|p| wide(p.as_os_str())).collect();
	let pointers: Vec<*const u16> = exceptions_w.iter().map(|w| w.as_ptr()).collect();
	let list = if pointers.is_empty() { std::ptr::null() } else { pointers.as_ptr() };
	let hr = unsafe {
		match f.api {
			Api::CreateBindLink => (f.create.unwrap())(virtual_w.as_ptr(), backing_w.as_ptr(), 0, pointers.len() as u32, list),
			Api::BfSetupFilter => (f.setup.unwrap())(
				std::ptr::null_mut(),
				BINDFLT_FLAG_USE_CURRENT_SILO_MAPPING,
				virtual_w.as_ptr(),
				backing_w.as_ptr(),
				list,
				pointers.len() as u32,
			),
		}
	};
	check(hr, "creating the bind link", virtual_path)?;
	Ok(f.api)
}

pub fn remove(virtual_path: &Path) -> Result<bool> {
	let f = functions()?;
	let virtual_w = wide(virtual_path.as_os_str());
	let hr = unsafe {
		match f.api {
			Api::CreateBindLink => (f.remove.unwrap())(virtual_w.as_ptr()),
			Api::BfSetupFilter => (f.unmap.unwrap())(std::ptr::null_mut(), virtual_w.as_ptr()),
		}
	};
	const NOT_FOUND: [u32; 3] = [0x8007_0002, 0x8007_0490, 0x8007_0057];
	if NOT_FOUND.contains(&(hr as u32)) {
		return Ok(false);
	}
	check(hr, "removing the bind link", virtual_path)?;
	Ok(true)
}

fn from_wide(buf: &[u16]) -> String {
	let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
	String::from_utf16_lossy(&buf[..end])
}

fn volume_of(path: &Path) -> Option<(String, String)> {
	use windows_sys::Win32::Storage::FileSystem::{GetVolumeNameForVolumeMountPointW, GetVolumePathNameW, QueryDosDeviceW};
	let path_w = wide(path.as_os_str());
	let mut volume = [0u16; 512];
	if unsafe { GetVolumePathNameW(path_w.as_ptr(), volume.as_mut_ptr(), volume.len() as u32) } == 0 {
		return None;
	}
	let volume = from_wide(&volume);
	let mut name = [0u16; 128];
	if unsafe { GetVolumeNameForVolumeMountPointW(wide(OsStr::new(&volume)).as_ptr(), name.as_mut_ptr(), name.len() as u32) } == 0 {
		return None;
	}
	let name = from_wide(&name);
	let short = name.strip_prefix(r"\\?\")?.trim_end_matches('\\');
	let mut device = [0u16; 512];
	if unsafe { QueryDosDeviceW(wide(OsStr::new(short)).as_ptr(), device.as_mut_ptr(), device.len() as u32) } == 0 {
		return None;
	}
	Some((volume, from_wide(&device)))
}

pub fn nt_path(path: &Path) -> Option<String> {
	if let Some(nt) = path.to_str().and_then(unc_nt) {
		return Some(nt);
	}
	let absolute = std::path::absolute(path).ok()?;
	let (volume, device) = volume_of(absolute.parent().unwrap_or(&absolute))?;
	let rest = absolute.to_str()?.get(volume.len()..)?.trim_end_matches('\\');
	Some(if rest.is_empty() { device } else { format!(r"{device}\{rest}") })
}

fn bindflt_volumes() -> Option<Vec<String>> {
	use windows_sys::Win32::Foundation::HANDLE;
	use windows_sys::Win32::Storage::InstallableFileSystems::{
		FilterInstanceFindClose, FilterInstanceFindFirst, FilterInstanceFindNext, InstanceFullInformation,
	};
	struct Find(HANDLE);
	impl Drop for Find {
		fn drop(&mut self) {
			unsafe { FilterInstanceFindClose(self.0) };
		}
	}
	let name = wide(OsStr::new("bindflt"));
	let mut buf = vec![0u8; 4096];
	let mut returned = 0u32;
	let mut handle = std::ptr::null_mut();
	let hr = unsafe {
		FilterInstanceFindFirst(name.as_ptr(), InstanceFullInformation, buf.as_mut_ptr().cast(), buf.len() as u32, &mut returned, &mut handle)
	};
	if hr as u32 == NO_MORE_ITEMS {
		return Some(Vec::new());
	}
	if hr < 0 {
		return None;
	}
	let find = Find(handle);
	let mut volumes = Vec::new();
	loop {
		volumes.push(instance_volume(buf.get(..returned as usize)?)?);
		let hr = unsafe { FilterInstanceFindNext(find.0, InstanceFullInformation, buf.as_mut_ptr().cast(), buf.len() as u32, &mut returned) };
		if hr as u32 == NO_MORE_ITEMS {
			return Some(volumes);
		}
		if hr < 0 {
			return None;
		}
	}
}

pub fn mappings(volume: &Path, device: &str) -> Result<Option<Vec<Mapping>>> {
	let Some(get) = functions()?.get_mappings else {
		return Ok(None);
	};
	if bindflt_volumes().is_some_and(|volumes| no_instance_on(&volumes, device)) {
		return Ok(Some(Vec::new()));
	}
	let volume_w = wide(volume.as_os_str());
	let mut buf = vec![0u8; 4096];
	for _ in 0..4 {
		let mut size = buf.len() as u32;
		let hr = unsafe {
			get(
				BINDFLT_GET_MAPPINGS_FLAG_VOLUME,
				std::ptr::null_mut(),
				volume_w.as_ptr(),
				std::ptr::null_mut(),
				&mut size,
				buf.as_mut_ptr().cast(),
			)
		};
		match hr as u32 {
			0..0x8000_0000 => {
				buf.truncate(size as usize);
				return Ok(Some(parse_mappings(&buf)?));
			}
			0x8007_007A | 0x8007_00EA => buf.resize((size as usize).max(buf.len() * 2), 0),
			INSTANCE_NOT_FOUND => return Ok(Some(Vec::new())),
			other => bail!("BfGetMappings {} failed: 0x{other:08X}", volume.display()),
		}
	}
	bail!("BfGetMappings {} keeps asking for a larger buffer", volume.display())
}

pub fn volume_serial(path: &Path) -> Option<u32> {
	use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
	use windows_sys::Win32::Storage::FileSystem::{
		BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_DELETE, FILE_SHARE_READ,
		FILE_SHARE_WRITE, GetFileInformationByHandle, OPEN_EXISTING,
	};
	let path_w = wide(path.as_os_str());
	let handle = unsafe {
		CreateFileW(
			path_w.as_ptr(),
			0,
			FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
			std::ptr::null(),
			OPEN_EXISTING,
			FILE_FLAG_BACKUP_SEMANTICS,
			std::ptr::null_mut(),
		)
	};
	if handle == INVALID_HANDLE_VALUE {
		return None;
	}
	let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
	let ok = unsafe { GetFileInformationByHandle(handle, &mut info) };
	unsafe { CloseHandle(handle) };
	(ok != 0).then_some(info.dwVolumeSerialNumber)
}

pub fn linked(root: &Path, backing: &Path, owned: &[PathBuf]) -> Linked {
	let Ok(root) = std::path::absolute(root) else {
		return Linked::Unknown(format!("{} has no absolute form", root.display()));
	};
	let (Some(root_nt), Some((volume, device))) = (nt_path(&root), root.parent().and_then(volume_of)) else {
		return Linked::Unknown(format!("{} has no device path", root.display()));
	};
	let list = match mappings(Path::new(&volume), &device) {
		Ok(Some(list)) => list,
		Ok(None) => return Linked::Unknown("bindfltapi.dll has no BfGetMappings".to_owned()),
		Err(e) => return Linked::Unknown(format!("{e:#}")),
	};
	let state = matching(&list, &root_nt, nt_path(backing).as_deref());
	if state != Linked::Correct {
		return state;
	}
	let Some(local) = root.parent().and_then(volume_serial) else {
		return Linked::Unknown(format!("the volume of {} cannot be read", root.display()));
	};
	match owned.iter().find(|dir| volume_serial(dir) != Some(local)) {
		Some(dir) => Linked::Other(format!("missing the exception {}", dir.display())),
		None => Linked::Correct,
	}
}

pub fn guard(root: &Path, on: bool) -> Result<()> {
	let mut icacls = std::process::Command::new("icacls.exe");
	icacls.arg(root);
	if on {
		icacls.args(["/deny", "*S-1-1-0:(WD,AD)"]);
	} else {
		icacls.args(["/remove:d", "*S-1-1-0"]);
	}
	let output = icacls.stdin(std::process::Stdio::null()).output()?;
	if !output.status.success() {
		bail!(
			"icacls {} {} failed ({}): {}",
			root.display(),
			if on { "/deny" } else { "/remove:d" },
			output.status,
			String::from_utf8_lossy(&output.stdout).trim()
		);
	}
	Ok(())
}
