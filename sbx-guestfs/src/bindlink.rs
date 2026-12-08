use std::ffi::{OsStr, c_void};
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::sync::OnceLock;

use anyhow::{Result, bail};
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

type CreateBindLink = unsafe extern "system" fn(*const u16, *const u16, u32, u32, *const *const u16) -> i32;
type RemoveBindLink = unsafe extern "system" fn(*const u16) -> i32;
type BfSetupFilter =
	unsafe extern "system" fn(*mut c_void, u32, *const u16, *const u16, *const *const u16, u32) -> i32;
type BfRemoveMapping = unsafe extern "system" fn(*mut c_void, *const u16) -> i32;

const BINDFLT_FLAG_USE_CURRENT_SILO_MAPPING: u32 = 0x4;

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
		let forced = std::env::var("SBX_GUESTFS_API").is_ok_and(|v| v == "bf-setup-filter");
		let api = match (create, remove, setup, unmap) {
			(Some(_), Some(_), _, _) if !forced => Api::CreateBindLink,
			(_, _, Some(_), Some(_)) => Api::BfSetupFilter,
			_ => return None,
		};
		Some(Functions { api, create, remove, setup, unmap })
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
	if hr < 0 {
		bail!("{what} {} failed: 0x{:08X}", path.display(), hr as u32);
	}
	Ok(())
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
