use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::time::UNIX_EPOCH;

use anyhow::{Context, Result};
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use serde::Serialize;

use crate::layout::Event;

#[derive(Clone, Debug, Serialize)]
pub struct Stat {
	pub path: PathBuf,
	pub is_dir: bool,
	pub size: u64,
	pub modified_ms: Option<u128>,
}

pub fn read(path: &Path) -> Result<Vec<u8>> {
	std::fs::read(path).with_context(|| format!("reading {}", path.display()))
}

pub fn stat(path: &Path) -> Result<Stat> {
	let meta = std::fs::metadata(path).with_context(|| format!("stat {}", path.display()))?;
	Ok(Stat {
		path: path.to_owned(),
		is_dir: meta.is_dir(),
		size: meta.len(),
		modified_ms: meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_millis()),
	})
}

pub(crate) fn watcher(events: Sender<Event>) -> Result<RecommendedWatcher> {
	Ok(notify::recommended_watcher(move |result: notify::Result<notify::Event>| {
		let event = match result {
			Ok(e) if e.kind.is_access() => return,
			Ok(e) => Event::Changed { kind: format!("{:?}", e.kind), paths: e.paths },
			Err(e) => Event::Error { message: e.to_string() },
		};
		let _ = events.send(event);
	})?)
}

pub fn watch(path: &Path, events: Sender<Event>) -> Result<RecommendedWatcher> {
	let mut watcher = watcher(events)?;
	watcher.watch(path, RecursiveMode::Recursive).with_context(|| format!("watching {}", path.display()))?;
	Ok(watcher)
}
