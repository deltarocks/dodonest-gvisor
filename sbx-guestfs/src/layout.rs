use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::thread::{JoinHandle, Thread};
use std::time::{Duration, Instant};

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
	ShareLost { backing: PathBuf, code: Option<i32>, message: String },
}

pub const SHARE_CHECK: Duration = Duration::from_secs(5);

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
	share_check: Thread,
}

impl Drop for LayoutWatch {
	fn drop(&mut self) {
		self.stop.store(true, Ordering::Relaxed);
		self.share_check.unpark();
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

fn check_share(
	backing: PathBuf,
	probe: impl Fn(&Path) -> std::io::Result<()> + Send + 'static,
	every: Duration,
	events: Sender<Event>,
	stop: Arc<AtomicBool>,
) -> Result<Thread> {
	let thread = std::thread::Builder::new().name("share-check".to_owned()).spawn(move || {
		loop {
			let due = Instant::now() + every;
			while let Some(left) = due.checked_duration_since(Instant::now()).filter(|d| !d.is_zero()) {
				if stop.load(Ordering::Relaxed) {
					return;
				}
				std::thread::park_timeout(left);
			}
			if stop.load(Ordering::Relaxed) {
				return;
			}
			let Err(e) = probe(&backing) else { continue };
			if !crate::share::share_lost(&e) {
				continue;
			}
			let lost = Event::ShareLost { backing: backing.clone(), code: e.raw_os_error(), message: e.to_string() };
			if events.send(lost).is_err() {
				return;
			}
		}
	})?;
	Ok(thread.thread().clone())
}

pub fn watch(layout: Layout, events: Sender<Event>, poll: Duration, share_check: Duration) -> Result<LayoutWatch> {
	let mut watcher = crate::owned::watcher(events.clone())?;
	let owned = layout.owned_paths();
	arm(&mut watcher, &owned, &events);
	let stop = Arc::new(AtomicBool::new(false));
	let share_check = check_share(
		layout.backing.clone(),
		|backing| std::fs::metadata(backing).map(drop),
		share_check,
		events.clone(),
		stop.clone(),
	)?;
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
	Ok(LayoutWatch { stop, thread: Some(thread), share_check })
}

#[cfg(windows)]
pub fn api() -> Result<String> {
	Ok(format!("{:?}", crate::bindlink::api()?))
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::sync::atomic::AtomicUsize;
	use std::sync::mpsc;

	struct Scratch(PathBuf);

	impl Scratch {
		fn new(name: &str) -> Self {
			let dir = std::env::temp_dir().join(format!("sbx-guestfs-{name}-{}", std::process::id()));
			let _ = std::fs::remove_dir_all(&dir);
			std::fs::create_dir_all(&dir).unwrap();
			Scratch(dir)
		}
	}

	impl Drop for Scratch {
		fn drop(&mut self) {
			let _ = std::fs::remove_dir_all(&self.0);
		}
	}

	fn shares_lost(rx: &mpsc::Receiver<Event>, within: Duration) -> Vec<(PathBuf, Option<i32>)> {
		let until = Instant::now() + within;
		let mut lost = Vec::new();
		while let Some(left) = until.checked_duration_since(Instant::now()) {
			match rx.recv_timeout(left) {
				Ok(Event::ShareLost { backing, code, .. }) => lost.push((backing, code)),
				Ok(Event::Remade { dir }) => panic!("remade {}", dir.display()),
				Ok(_) => {}
				Err(_) => break,
			}
		}
		lost
	}

	#[test]
	fn a_backing_that_disappears_is_reported_while_the_owned_dirs_stay() {
		let scratch = Scratch::new("lost");
		let backing = scratch.0.join("backing");
		let root = scratch.0.join("root");
		std::fs::create_dir_all(&backing).unwrap();
		std::fs::create_dir_all(root.join("target")).unwrap();
		let layout = Layout { root: root.clone(), backing: backing.clone(), owned: vec!["target".to_owned()], local: None };
		let (tx, rx) = mpsc::channel();
		let _watch = watch(layout, tx, Duration::from_millis(20), Duration::from_millis(20)).unwrap();
		assert!(shares_lost(&rx, Duration::from_millis(200)).is_empty());
		std::fs::remove_dir(&backing).unwrap();
		let lost = shares_lost(&rx, Duration::from_millis(300));
		assert!(!lost.is_empty());
		assert!(lost.iter().all(|(b, code)| *b == backing && *code == Some(rustix::io::Errno::NOENT.raw_os_error())));
		assert!(root.join("target").is_dir());
	}

	#[test]
	fn a_blocked_check_holds_back_the_next_one_and_reports_nothing_meanwhile() {
		let (release_tx, release_rx) = mpsc::channel::<()>();
		let release_rx = std::sync::Mutex::new(release_rx);
		let calls = Arc::new(AtomicUsize::new(0));
		let active = Arc::new(AtomicUsize::new(0));
		let most = Arc::new(AtomicUsize::new(0));
		let (counted, running, peak) = (calls.clone(), active.clone(), most.clone());
		let probe = move |_: &Path| {
			counted.fetch_add(1, Ordering::SeqCst);
			let now = running.fetch_add(1, Ordering::SeqCst) + 1;
			peak.fetch_max(now, Ordering::SeqCst);
			let _ = release_rx.lock().unwrap().recv_timeout(Duration::from_secs(5));
			running.fetch_sub(1, Ordering::SeqCst);
			Err(std::io::Error::from_raw_os_error(rustix::io::Errno::NOENT.raw_os_error()))
		};
		let (tx, rx) = mpsc::channel();
		let stop = Arc::new(AtomicBool::new(false));
		let thread = check_share(PathBuf::from("/backing"), probe, Duration::from_millis(5), tx, stop.clone()).unwrap();
		assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
		assert_eq!(calls.load(Ordering::SeqCst), 1);
		release_tx.send(()).unwrap();
		assert!(matches!(rx.recv_timeout(Duration::from_secs(1)), Ok(Event::ShareLost { .. })));
		release_tx.send(()).unwrap();
		stop.store(true, Ordering::SeqCst);
		thread.unpark();
		drop(release_tx);
		assert_eq!(most.load(Ordering::SeqCst), 1);
	}

	#[test]
	fn transient_errors_report_nothing() {
		let probe = |_: &Path| Err(std::io::Error::from_raw_os_error(rustix::io::Errno::TIMEDOUT.raw_os_error()));
		let (tx, rx) = mpsc::channel();
		let stop = Arc::new(AtomicBool::new(false));
		let thread = check_share(PathBuf::from("/backing"), probe, Duration::from_millis(5), tx, stop.clone()).unwrap();
		assert!(rx.recv_timeout(Duration::from_millis(100)).is_err());
		stop.store(true, Ordering::SeqCst);
		thread.unpark();
	}

	#[test]
	fn the_share_lost_event_has_its_documented_form() {
		let event = Event::ShareLost { backing: PathBuf::from("/ws/project"), code: Some(2), message: "No such file or directory (os error 2)".to_owned() };
		assert_eq!(
			serde_json::to_string(&event).unwrap(),
			r#"{"event":"share-lost","backing":"/ws/project","code":2,"message":"No such file or directory (os error 2)"}"#
		);
	}
}
