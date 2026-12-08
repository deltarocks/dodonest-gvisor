use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{Context, Result};
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize)]
pub struct Layout {
	pub root: PathBuf,
	pub backing: PathBuf,
	pub owned: Vec<String>,
	#[serde(default)]
	pub local: Option<PathBuf>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "event", rename_all = "kebab-case")]
pub enum Event {
	Applied { api: String },
	Changed { kind: String, paths: Vec<PathBuf> },
	Remade { dir: PathBuf },
	Error { message: String },
}

impl Layout {
	pub fn owned_paths(&self) -> Vec<PathBuf> {
		self.owned.iter().map(|name| self.root.join(name)).collect()
	}
}

#[cfg(windows)]
pub fn apply(layout: &Layout) -> Result<String> {
	crate::bindlink::remove(&layout.root)?;
	std::fs::create_dir_all(&layout.root).with_context(|| format!("creating {}", layout.root.display()))?;
	let owned = layout.owned_paths();
	for dir in &owned {
		std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
	}
	let exceptions: Vec<&std::path::Path> = owned.iter().map(PathBuf::as_path).collect();
	let api = crate::bindlink::create(&layout.root, &layout.backing, &exceptions)?;
	Ok(format!("{api:?}"))
}

#[cfg(windows)]
pub fn remove(layout: &Layout) -> Result<bool> {
	crate::bindlink::remove(&layout.root)
}

#[cfg(target_os = "linux")]
fn local_dir(layout: &Layout, name: &str) -> Result<PathBuf> {
	let Some(local) = &layout.local else {
		anyhow::bail!("a Linux layout needs a local directory for the VM-owned directories");
	};
	Ok(local.join(name))
}

#[cfg(target_os = "linux")]
pub fn apply(layout: &Layout) -> Result<String> {
	use rustix::mount::mount_bind;
	remove(layout)?;
	std::fs::create_dir_all(&layout.root)?;
	mount_bind(&layout.backing, &layout.root).with_context(|| format!("binding {}", layout.root.display()))?;
	for name in &layout.owned {
		let local = local_dir(layout, name)?;
		std::fs::create_dir_all(&local)?;
		let target = layout.root.join(name);
		std::fs::create_dir_all(&target)?;
		mount_bind(&local, &target).with_context(|| format!("binding {}", target.display()))?;
	}
	Ok("bind-mount".to_owned())
}

#[cfg(target_os = "linux")]
pub fn remove(layout: &Layout) -> Result<bool> {
	use rustix::mount::{UnmountFlags, unmount};
	let mut removed = false;
	for name in layout.owned.iter().rev() {
		removed |= unmount(layout.root.join(name), UnmountFlags::DETACH).is_ok();
	}
	removed |= unmount(&layout.root, UnmountFlags::DETACH).is_ok();
	Ok(removed)
}

pub struct LayoutWatch {
	stop: Arc<AtomicBool>,
	thread: Option<JoinHandle<()>>,
}

impl Drop for LayoutWatch {
	fn drop(&mut self) {
		self.stop.store(true, Ordering::Relaxed);
		if let Some(thread) = self.thread.take() {
			let _ = thread.join();
		}
	}
}

fn arm(watcher: &mut RecommendedWatcher, dirs: &[PathBuf], events: &Sender<Event>) {
	for dir in dirs {
		if let Err(e) = watcher.watch(dir, RecursiveMode::Recursive) {
			let _ = events.send(Event::Error { message: format!("watching {}: {e}", dir.display()) });
		}
	}
}

pub fn watch(layout: Layout, events: Sender<Event>, poll: Duration) -> Result<LayoutWatch> {
	let mut watcher = crate::owned::watcher(events.clone())?;
	let owned = layout.owned_paths();
	arm(&mut watcher, &owned, &events);
	let stop = Arc::new(AtomicBool::new(false));
	let stopped = stop.clone();
	let thread = std::thread::spawn(move || {
		while !stopped.load(Ordering::Relaxed) {
			std::thread::sleep(poll);
			let missing: Vec<PathBuf> = owned.iter().filter(|dir| !dir.is_dir()).cloned().collect();
			if missing.is_empty() {
				continue;
			}
			for dir in &owned {
				let _ = watcher.unwatch(dir);
			}
			match apply(&layout) {
				Ok(_) => {
					for dir in missing {
						let _ = events.send(Event::Remade { dir });
					}
					arm(&mut watcher, &owned, &events);
				}
				Err(e) => {
					let _ = events.send(Event::Error { message: format!("re-making the layout: {e:#}") });
				}
			}
		}
	});
	Ok(LayoutWatch { stop, thread: Some(thread) })
}

#[cfg(windows)]
pub fn api() -> Result<String> {
	Ok(format!("{:?}", crate::bindlink::api()?))
}
