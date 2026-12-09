use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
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
	Applied { api: String, kept: bool },
	Changed { kind: String, paths: Vec<PathBuf> },
	Remade { dir: PathBuf },
	Error { message: String },
	ApplyFailed { code: Option<i32>, message: String },
	ShareLost { backing: PathBuf, code: Option<i32>, message: String, started_ms: u64 },
}

pub const SHARE_CHECK: Duration = Duration::from_secs(5);
pub const CREDENTIAL_WAIT: Duration = Duration::from_secs(60);

impl Layout {
	pub fn owned_paths(&self) -> Vec<PathBuf> {
		self.owned.iter().map(|name| self.root.join(name)).collect()
	}
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Applied {
	pub api: String,
	pub kept: bool,
}

impl From<Applied> for Event {
	fn from(a: Applied) -> Self {
		Event::Applied { api: a.api, kept: a.kept }
	}
}

fn replaceable(layout: &Layout, why: &str) -> Result<()> {
	std::fs::metadata(&layout.backing).map(drop).with_context(|| {
		format!(
			"{} is not this layout ({why}), and {} does not answer, so it stays as it is",
			layout.root.display(),
			layout.backing.display()
		)
	})
}

#[cfg(windows)]
pub fn apply(layout: &Layout) -> Result<Applied> {
	use crate::linked::Linked;
	let owned = layout.owned_paths();
	let api = format!("{:?}", crate::bindlink::api()?);
	match crate::bindlink::linked(&layout.root, &layout.backing, &owned) {
		Linked::Correct => return Ok(Applied { api, kept: true }),
		Linked::No => {}
		Linked::Other(why) | Linked::Unknown(why) => {
			replaceable(layout, &why)?;
			crate::bindlink::remove(&layout.root)?;
		}
	}
	let fresh = !layout.root.is_dir();
	if fresh || owned.iter().any(|dir| !dir.is_dir()) {
		if !fresh {
			crate::bindlink::guard(&layout.root, false)?;
		}
		std::fs::create_dir_all(&layout.root).with_context(|| format!("creating {}", layout.root.display()))?;
		for dir in &owned {
			std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
		}
		crate::bindlink::guard(&layout.root, true)?;
	}
	let exceptions: Vec<&std::path::Path> = owned.iter().map(PathBuf::as_path).collect();
	crate::bindlink::create(&layout.root, &layout.backing, &exceptions)?;
	Ok(Applied { api, kept: false })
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
pub fn apply(layout: &Layout) -> Result<Applied> {
	use crate::linked::{Linked, mounted, parse_mountinfo};
	use rustix::mount::mount_bind;
	let applied = |kept| Applied { api: "bind-mount".to_owned(), kept };
	let absolute = |p: &Path| std::path::absolute(p).with_context(|| format!("resolving {}", p.display()));
	let owned = layout
		.owned
		.iter()
		.map(|name| Ok((absolute(&layout.root.join(name))?, absolute(&local_dir(layout, name)?)?)))
		.collect::<Result<Vec<_>>>()?;
	let mountinfo = std::fs::read_to_string("/proc/self/mountinfo").context("reading /proc/self/mountinfo")?;
	match mounted(&parse_mountinfo(&mountinfo), &absolute(&layout.root)?, &absolute(&layout.backing)?, &owned) {
		Linked::Correct => return Ok(applied(true)),
		Linked::No => {}
		Linked::Other(why) | Linked::Unknown(why) => replaceable(layout, &why)?,
	}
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
	Ok(applied(false))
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
	mapped: Mapped,
}

#[derive(Clone)]
pub struct Mapped {
	generation: Arc<AtomicU64>,
	share_check: Thread,
}

impl Mapped {
	pub fn notify(&self) {
		self.generation.fetch_add(1, Ordering::SeqCst);
		self.share_check.unpark();
	}
}

pub fn announces_map(line: &str) -> bool {
	serde_json::from_str::<serde_json::Value>(line).is_ok_and(|value| value.get("mapped").is_some())
}

impl LayoutWatch {
	pub fn mapped(&self) -> Mapped {
		self.mapped.clone()
	}
}

impl Drop for LayoutWatch {
	fn drop(&mut self) {
		self.stop.store(true, Ordering::Relaxed);
		self.mapped.share_check.unpark();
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

pub fn unix_ms() -> u64 {
	std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

fn check_share(
	backing: PathBuf,
	probe: impl Fn(&Path) -> std::io::Result<()> + Send + 'static,
	every: Duration,
	credential_wait: Duration,
	events: Sender<Event>,
	stop: Arc<AtomicBool>,
	generation: Arc<AtomicU64>,
) -> Result<Thread> {
	let thread = std::thread::Builder::new().name("share-check".to_owned()).spawn(move || {
		let mut wait = every;
		let mut seen = generation.load(Ordering::SeqCst);
		loop {
			let due = Instant::now() + wait;
			while let Some(left) = due.checked_duration_since(Instant::now()).filter(|d| !d.is_zero()) {
				if stop.load(Ordering::Relaxed) {
					return;
				}
				if generation.load(Ordering::SeqCst) != seen {
					break;
				}
				std::thread::park_timeout(left);
			}
			if stop.load(Ordering::Relaxed) {
				return;
			}
			seen = generation.load(Ordering::SeqCst);
			let started_ms = unix_ms();
			let Err(e) = probe(&backing) else {
				wait = every;
				continue;
			};
			wait = if crate::share::credential_error(&e) { every.max(credential_wait) } else { every };
			if !crate::share::share_lost(&e) {
				continue;
			}
			let lost = Event::ShareLost { backing: backing.clone(), code: e.raw_os_error(), message: e.to_string(), started_ms };
			if events.send(lost).is_err() {
				return;
			}
		}
	})?;
	Ok(thread.thread().clone())
}

pub fn watch(
	layout: Layout,
	events: Sender<Event>,
	poll: Duration,
	share_check: Duration,
	apply_first: bool,
) -> Result<LayoutWatch> {
	let timing = Timing { poll, share_check, credential_wait: CREDENTIAL_WAIT };
	watch_with(layout, events, timing, apply_first, apply, |backing| std::fs::metadata(backing).map(drop))
}

struct Timing {
	poll: Duration,
	share_check: Duration,
	credential_wait: Duration,
}

fn watch_with(
	layout: Layout,
	events: Sender<Event>,
	timing: Timing,
	apply_first: bool,
	mut applier: impl FnMut(&Layout) -> Result<Applied> + Send + 'static,
	probe: impl Fn(&Path) -> std::io::Result<()> + Send + 'static,
) -> Result<LayoutWatch> {
	let mut watcher = crate::owned::watcher(events.clone())?;
	let owned = layout.owned_paths();
	if !apply_first {
		arm(&mut watcher, &owned, &events);
	}
	let stop = Arc::new(AtomicBool::new(false));
	let Timing { poll, share_check, credential_wait } = timing;
	let generation = Arc::new(AtomicU64::new(0));
	let share_check = check_share(
		layout.backing.clone(),
		probe,
		share_check,
		credential_wait,
		events.clone(),
		stop.clone(),
		generation.clone(),
	)?;
	let mapped = Mapped { generation: generation.clone(), share_check };
	let stopped = stop.clone();
	let thread = std::thread::spawn(move || {
		let mut applied = !apply_first;
		let mut held: Option<(Instant, u64)> = None;
		let mut first = true;
		while !stopped.load(Ordering::Relaxed) {
			if !first {
				std::thread::sleep(poll);
			}
			first = false;
			let missing: Vec<PathBuf> =
				if applied { owned.iter().filter(|dir| !dir.is_dir()).cloned().collect() } else { Vec::new() };
			if applied && missing.is_empty() {
				continue;
			}
			if held.is_some_and(|(until, seen)| Instant::now() < until && generation.load(Ordering::SeqCst) == seen) {
				continue;
			}
			for dir in &owned {
				let _ = watcher.unwatch(dir);
			}
			let seen = generation.load(Ordering::SeqCst);
			match applier(&layout) {
				Ok(done) => {
					held = None;
					if applied {
						for dir in missing {
							let _ = events.send(Event::Remade { dir });
						}
					} else {
						applied = true;
						let _ = events.send(Event::from(done));
					}
					arm(&mut watcher, &owned, &events);
				}
				Err(e) => {
					let what = if applied { "re-making the layout" } else { "applying the layout" };
					let code = crate::share::os_code(&e);
					if code.is_some_and(|c| crate::share::CREDENTIAL_ERRORS.contains(&c)) {
						held = Some((Instant::now() + credential_wait, seen));
					}
					let _ = events.send(Event::ApplyFailed { code, message: format!("{what}: {e:#}") });
				}
			}
		}
	});
	Ok(LayoutWatch { stop, thread: Some(thread), mapped })
}

#[cfg(windows)]
pub fn api() -> Result<String> {
	Ok(format!("{:?}", crate::bindlink::api()?))
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
	use super::*;
	use std::sync::atomic::AtomicUsize;
	use std::sync::mpsc;

	fn timing(poll: u64, share_check: u64, credential_wait: u64) -> Timing {
		Timing {
			poll: Duration::from_millis(poll),
			share_check: Duration::from_millis(share_check),
			credential_wait: Duration::from_millis(credential_wait),
		}
	}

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
		let _watch = watch(layout, tx, Duration::from_millis(20), Duration::from_millis(20), false).unwrap();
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
		let thread = check_share(PathBuf::from("/backing"), probe, Duration::from_millis(5), Duration::from_millis(5), tx, stop.clone(), Arc::new(AtomicU64::new(0))).unwrap();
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
	fn a_credential_error_slows_the_checks_until_one_succeeds() {
		let calls = Arc::new(AtomicUsize::new(0));
		let counted = calls.clone();
		let probe = move |_: &Path| {
			let n = counted.fetch_add(1, Ordering::SeqCst);
			match n {
				0 | 1 => Err(std::io::Error::from_raw_os_error(rustix::io::Errno::ACCESS.raw_os_error())),
				_ => Ok(()),
			}
		};
		let (tx, rx) = mpsc::channel();
		let stop = Arc::new(AtomicBool::new(false));
		let thread =
			check_share(PathBuf::from("/backing"), probe, Duration::from_millis(5), Duration::from_millis(300), tx, stop.clone(), Arc::new(AtomicU64::new(0)))
				.unwrap();
		assert!(matches!(rx.recv_timeout(Duration::from_secs(1)), Ok(Event::ShareLost { code: Some(13), .. })));
		std::thread::sleep(Duration::from_millis(150));
		assert_eq!(calls.load(Ordering::SeqCst), 1);
		assert!(matches!(rx.recv_timeout(Duration::from_secs(1)), Ok(Event::ShareLost { code: Some(13), .. })));
		std::thread::sleep(Duration::from_millis(500));
		assert!(calls.load(Ordering::SeqCst) > 10);
		stop.store(true, Ordering::SeqCst);
		thread.unpark();
	}

	fn credential_then_answers(blocked: Option<mpsc::Receiver<()>>) -> (Arc<AtomicUsize>, impl Fn(&Path) -> std::io::Result<()> + Send + 'static) {
		let calls = Arc::new(AtomicUsize::new(0));
		let counted = calls.clone();
		let blocked = std::sync::Mutex::new(blocked);
		let probe = move |_: &Path| {
			if counted.fetch_add(1, Ordering::SeqCst) > 0 {
				return Ok(());
			}
			if let Some(release) = blocked.lock().unwrap().as_ref() {
				let _ = release.recv_timeout(Duration::from_secs(5));
			}
			Err(std::io::Error::from_raw_os_error(rustix::io::Errno::ACCESS.raw_os_error()))
		};
		(calls, probe)
	}

	#[test]
	fn a_map_notice_ends_the_credential_back_off() {
		let (calls, probe) = credential_then_answers(None);
		let (tx, rx) = mpsc::channel();
		let stop = Arc::new(AtomicBool::new(false));
		let generation = Arc::new(AtomicU64::new(0));
		let thread = check_share(
			PathBuf::from("/backing"),
			probe,
			Duration::from_millis(5),
			Duration::from_secs(60),
			tx,
			stop.clone(),
			generation.clone(),
		)
		.unwrap();
		let mapped = Mapped { generation, share_check: thread.clone() };
		assert!(matches!(rx.recv_timeout(Duration::from_secs(1)), Ok(Event::ShareLost { code: Some(13), .. })));
		std::thread::sleep(Duration::from_millis(200));
		assert_eq!(calls.load(Ordering::SeqCst), 1);
		mapped.notify();
		std::thread::sleep(Duration::from_millis(300));
		assert!(calls.load(Ordering::SeqCst) > 10, "{} checks", calls.load(Ordering::SeqCst));
		assert!(rx.try_recv().is_err());
		stop.store(true, Ordering::SeqCst);
		thread.unpark();
	}

	#[test]
	fn a_map_notice_during_a_blocked_check_is_kept() {
		let (release, blocked) = mpsc::channel();
		let (calls, probe) = credential_then_answers(Some(blocked));
		let (tx, rx) = mpsc::channel();
		let stop = Arc::new(AtomicBool::new(false));
		let generation = Arc::new(AtomicU64::new(0));
		let thread = check_share(
			PathBuf::from("/backing"),
			probe,
			Duration::from_millis(5),
			Duration::from_secs(60),
			tx,
			stop.clone(),
			generation.clone(),
		)
		.unwrap();
		let mapped = Mapped { generation, share_check: thread.clone() };
		std::thread::sleep(Duration::from_millis(100));
		assert_eq!(calls.load(Ordering::SeqCst), 1);
		mapped.notify();
		release.send(()).unwrap();
		assert!(matches!(rx.recv_timeout(Duration::from_secs(1)), Ok(Event::ShareLost { code: Some(13), .. })));
		std::thread::sleep(Duration::from_millis(300));
		assert!(calls.load(Ordering::SeqCst) > 10, "{} checks", calls.load(Ordering::SeqCst));
		stop.store(true, Ordering::SeqCst);
		thread.unpark();
	}

	#[test]
	fn map_lines_are_told_apart() {
		assert!(announces_map(r#"{"mapped":"\\\\192.168.49.1\\remowt"}"#));
		assert!(announces_map(r#"{"mapped":"/ws"}"#));
		assert!(!announces_map(r#"{"unmapped":true}"#));
		assert!(!announces_map(r#"{"code":1326,"failed":"map","message":"m"}"#));
		assert!(!announces_map("mapped"));
		assert!(!announces_map(""));
	}

	#[test]
	fn credential_errors_are_told_apart() {
		use crate::share::credential_error;
		let os = |e: rustix::io::Errno| std::io::Error::from_raw_os_error(e.raw_os_error());
		assert!(credential_error(&os(rustix::io::Errno::ACCESS)));
		assert!(credential_error(&os(rustix::io::Errno::KEYEXPIRED)));
		assert!(!credential_error(&os(rustix::io::Errno::NOENT)));
		assert!(!credential_error(&os(rustix::io::Errno::TIMEDOUT)));
	}

	#[test]
	fn share_lost_carries_the_time_its_check_started() {
		let probe = |_: &Path| {
			std::thread::sleep(Duration::from_millis(300));
			Err(std::io::Error::from_raw_os_error(rustix::io::Errno::NOENT.raw_os_error()))
		};
		let (tx, rx) = mpsc::channel();
		let stop = Arc::new(AtomicBool::new(false));
		let before = unix_ms();
		let thread =
			check_share(PathBuf::from("/backing"), probe, Duration::from_millis(5), Duration::from_millis(5), tx, stop.clone(), Arc::new(AtomicU64::new(0))).unwrap();
		let Ok(Event::ShareLost { started_ms, .. }) = rx.recv_timeout(Duration::from_secs(2)) else { panic!("no share-lost") };
		let received = unix_ms();
		assert!(started_ms >= before, "{started_ms} < {before}");
		assert!(received - started_ms >= 290, "{received} - {started_ms}");
		stop.store(true, Ordering::SeqCst);
		thread.unpark();
	}

	#[test]
	fn transient_errors_report_nothing() {
		let probe = |_: &Path| Err(std::io::Error::from_raw_os_error(rustix::io::Errno::TIMEDOUT.raw_os_error()));
		let (tx, rx) = mpsc::channel();
		let stop = Arc::new(AtomicBool::new(false));
		let thread = check_share(PathBuf::from("/backing"), probe, Duration::from_millis(5), Duration::from_millis(5), tx, stop.clone(), Arc::new(AtomicU64::new(0))).unwrap();
		assert!(rx.recv_timeout(Duration::from_millis(100)).is_err());
		stop.store(true, Ordering::SeqCst);
		thread.unpark();
	}

	#[test]
	fn watch_keeps_applying_until_it_works_and_checks_the_share_meanwhile() {
		let scratch = Scratch::new("retry");
		let root = scratch.0.join("root");
		let layout = Layout { root: root.clone(), backing: scratch.0.join("backing"), owned: vec!["target".to_owned()], local: None };
		let attempts = Arc::new(AtomicUsize::new(0));
		let counted = attempts.clone();
		let made = root.join("target");
		let applier = move |_: &Layout| {
			if counted.fetch_add(1, Ordering::SeqCst) < 3 {
				anyhow::bail!("the share does not answer");
			}
			std::fs::create_dir_all(&made)?;
			Ok(Applied { api: "test".to_owned(), kept: false })
		};
		let probe = |_: &Path| Err(std::io::Error::from_raw_os_error(rustix::io::Errno::NOENT.raw_os_error()));
		let (tx, rx) = mpsc::channel();
		let _watch =
			watch_with(layout, tx, timing(10, 10, 10), true, applier, probe).unwrap();
		let mut errors = Vec::new();
		let mut lost = 0;
		let applied = loop {
			match rx.recv_timeout(Duration::from_secs(2)).unwrap() {
				Event::ApplyFailed { code, message } => errors.push((code, message)),
				Event::ShareLost { .. } => lost += 1,
				Event::Applied { kept, .. } => break kept,
				other => panic!("unexpected {other:?}"),
			}
		};
		assert!(!applied);
		assert_eq!(errors, vec![(None, "applying the layout: the share does not answer".to_owned()); 3]);
		assert!(lost > 0);
		assert_eq!(attempts.load(Ordering::SeqCst), 4);
		assert!(root.join("target").is_dir());
	}

	#[test]
	fn a_credential_error_holds_the_next_apply_back() {
		let scratch = Scratch::new("held");
		let root = scratch.0.join("root");
		let layout = Layout { root: root.clone(), backing: scratch.0.join("backing"), owned: vec!["target".to_owned()], local: None };
		let attempts = Arc::new(AtomicUsize::new(0));
		let counted = attempts.clone();
		let made = root.join("target");
		let applier = move |_: &Layout| {
			if counted.fetch_add(1, Ordering::SeqCst) == 0 {
				return Err(crate::share::os_failure(rustix::io::Errno::ACCESS.raw_os_error(), "creating the bind link failed".to_owned()));
			}
			std::fs::create_dir_all(&made)?;
			Ok(Applied { api: "test".to_owned(), kept: false })
		};
		let (tx, rx) = mpsc::channel();
		let _watch =
			watch_with(layout, tx, timing(10, 60_000, 400), true, applier, |_: &Path| Ok(())).unwrap();
		assert!(matches!(rx.recv_timeout(Duration::from_secs(1)), Ok(Event::ApplyFailed { code: Some(13), .. })));
		let failed = Instant::now();
		std::thread::sleep(Duration::from_millis(200));
		assert_eq!(attempts.load(Ordering::SeqCst), 1);
		assert!(matches!(rx.recv_timeout(Duration::from_secs(2)), Ok(Event::Applied { .. })));
		assert!(failed.elapsed() >= Duration::from_millis(350));
		assert_eq!(attempts.load(Ordering::SeqCst), 2);
	}

	#[test]
	fn a_map_notice_lifts_the_apply_hold() {
		let scratch = Scratch::new("lifted");
		let root = scratch.0.join("root");
		let layout = Layout { root: root.clone(), backing: scratch.0.join("backing"), owned: vec!["target".to_owned()], local: None };
		let attempts = Arc::new(AtomicUsize::new(0));
		let counted = attempts.clone();
		let made = root.join("target");
		let applier = move |_: &Layout| {
			if counted.fetch_add(1, Ordering::SeqCst) == 0 {
				return Err(crate::share::os_failure(rustix::io::Errno::ACCESS.raw_os_error(), "creating the bind link failed".to_owned()));
			}
			std::fs::create_dir_all(&made)?;
			Ok(Applied { api: "test".to_owned(), kept: false })
		};
		let (tx, rx) = mpsc::channel();
		let watch = watch_with(layout, tx, timing(10, 60_000, 60_000), true, applier, |_: &Path| Ok(())).unwrap();
		assert!(matches!(rx.recv_timeout(Duration::from_secs(1)), Ok(Event::ApplyFailed { code: Some(13), .. })));
		std::thread::sleep(Duration::from_millis(200));
		assert_eq!(attempts.load(Ordering::SeqCst), 1);
		watch.mapped().notify();
		assert!(matches!(rx.recv_timeout(Duration::from_secs(1)), Ok(Event::Applied { .. })));
		assert_eq!(attempts.load(Ordering::SeqCst), 2);
	}

	#[test]
	fn the_apply_failed_event_has_its_documented_form() {
		let error = crate::share::os_failure(53, "creating the bind link failed: 0x80070035".to_owned());
		let event = Event::ApplyFailed { code: crate::share::os_code(&error), message: format!("applying the layout: {error:#}") };
		let value = serde_json::to_value(&event).unwrap();
		assert_eq!(value["event"], "apply-failed");
		assert_eq!(value["code"], 53);
		assert!(value["message"].as_str().unwrap().starts_with("applying the layout: creating the bind link failed: 0x80070035: "));
		assert_eq!(value.as_object().unwrap().len(), 3);
	}

	#[test]
	fn the_applied_event_says_whether_the_layout_was_kept() {
		let event = Event::from(Applied { api: "CreateBindLink".to_owned(), kept: true });
		assert_eq!(serde_json::to_string(&event).unwrap(), r#"{"event":"applied","api":"CreateBindLink","kept":true}"#);
	}

	#[test]
	fn the_share_lost_event_has_its_documented_form() {
		let event = Event::ShareLost {
			backing: PathBuf::from("/ws/project"),
			code: Some(2),
			message: "No such file or directory (os error 2)".to_owned(),
			started_ms: 1796800000000,
		};
		assert_eq!(
			serde_json::to_string(&event).unwrap(),
			r#"{"event":"share-lost","backing":"/ws/project","code":2,"message":"No such file or directory (os error 2)","started_ms":1796800000000}"#
		);
	}
}
