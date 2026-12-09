use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;
use smb_server::{ConfigHandle, HostChange, SmbPath};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::OwnedWriteHalf;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot};

pub const MAX_LINE: usize = 1 << 20;

#[derive(Debug, PartialEq, Eq)]
pub enum Notice {
	Changes(Vec<HostChange>),
	Lost,
}

pub enum Item {
	Notice(Notice),
	Synced(oneshot::Sender<()>),
}

#[derive(Debug)]
pub struct Parsed {
	pub notice: Option<Notice>,
	pub sync: Option<serde_json::Number>,
	pub problems: Vec<String>,
}

#[derive(Deserialize)]
struct Message {
	#[serde(default)]
	changes: Option<Vec<Entry>>,
	#[serde(default)]
	overflow: bool,
	#[serde(default)]
	sync: Option<serde_json::Number>,
}

#[derive(Deserialize)]
struct Entry {
	action: String,
	path: String,
	#[serde(default)]
	from: Option<String>,
}

pub fn share_path(rel: &str) -> Result<SmbPath, String> {
	let bad = |why: &str| Err(format!("path {rel:?} {why}"));
	if rel.is_empty() {
		return bad("is empty");
	}
	if rel.starts_with('/') {
		return bad("is not relative to the served directory");
	}
	if rel.contains('\\') {
		return bad("holds a backslash");
	}
	if rel.split('/').any(|c| c.is_empty() || c == "." || c == "..") {
		return bad("has an empty, `.` or `..` component");
	}
	rel.parse().or_else(|_| bad("names an entry a client cannot name"))
}

fn directory(dir: &Path, rel: &str) -> Option<bool> {
	std::fs::symlink_metadata(dir.join(rel)).ok().map(|m| m.is_dir())
}

fn change(entry: &Entry, dir: &Path) -> Result<HostChange, String> {
	let path = share_path(&entry.path)?;
	if entry.action != "renamed" && entry.from.is_some() {
		return Err(format!("{} {:?} has a `from`", entry.action, entry.path));
	}
	Ok(match entry.action.as_str() {
		"added" => HostChange::Added { path, directory: directory(dir, &entry.path) },
		"removed" => HostChange::Removed { path, directory: None },
		"modified" => HostChange::Modified { path },
		"renamed" => {
			let Some(from) = &entry.from else {
				return Err(format!("renamed {:?} has no `from`", entry.path));
			};
			HostChange::Renamed { from: share_path(from)?, to: path, directory: directory(dir, &entry.path) }
		}
		other => return Err(format!("unknown action {other:?} for {:?}", entry.path)),
	})
}

pub fn parse(line: &str, dir: &Path) -> Result<Parsed, String> {
	let message: Message = serde_json::from_str(line).map_err(|e| format!("not a notify message: {e}"))?;
	if let Some(sync) = &message.sync
		&& !(sync.is_i64() || sync.is_u64())
	{
		return Err(format!("sync {sync} is not an integer"));
	}
	let mut problems = Vec::new();
	let notice = if message.overflow {
		Some(Notice::Lost)
	} else if let Some(entries) = &message.changes {
		let mut changes = Vec::with_capacity(entries.len());
		for entry in entries {
			match change(entry, dir) {
				Ok(change) => changes.push(change),
				Err(problem) => problems.push(problem),
			}
		}
		Some(Notice::Changes(changes))
	} else if message.sync.is_none() {
		return Err("neither changes, overflow nor sync".to_owned());
	} else {
		None
	};
	Ok(Parsed { notice, sync: message.sync, problems })
}

pub fn bind(path: &Path) -> anyhow::Result<UnixListener> {
	use anyhow::Context;
	use std::os::unix::fs::{FileTypeExt, PermissionsExt};
	match std::fs::symlink_metadata(path) {
		Ok(md) if md.file_type().is_socket() => {
			std::fs::remove_file(path).with_context(|| format!("removing the stale {}", path.display()))?;
		}
		Ok(_) => anyhow::bail!("{} exists and is not a socket", path.display()),
		Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
		Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
	}
	let listener = UnixListener::bind(path).with_context(|| format!("listening on {}", path.display()))?;
	std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
		.with_context(|| format!("making {} private", path.display()))?;
	Ok(listener)
}

pub async fn listen(listener: UnixListener, dir: PathBuf, items: mpsc::UnboundedSender<Item>) {
	loop {
		match listener.accept().await {
			Ok((stream, _)) => {
				tokio::spawn(connection(stream, dir.clone(), items.clone()));
			}
			Err(e) => {
				eprintln!("notify socket: accepting a connection failed: {e}");
				tokio::time::sleep(Duration::from_millis(100)).await;
			}
		}
	}
}

async fn answer(mut write: OwnedWriteHalf, mut pending: mpsc::UnboundedReceiver<(serde_json::Number, oneshot::Receiver<()>)>) {
	while let Some((sync, done)) = pending.recv().await {
		if done.await.is_err() || write.write_all(format!("{{\"synced\":{sync}}}\n").as_bytes()).await.is_err() {
			return;
		}
	}
}

async fn connection(stream: UnixStream, dir: PathBuf, items: mpsc::UnboundedSender<Item>) {
	let (read, write) = stream.into_split();
	let (replies, pending) = mpsc::unbounded_channel();
	tokio::spawn(answer(write, pending));
	let mut reader = BufReader::new(read);
	let mut line = Vec::new();
	loop {
		line.clear();
		match (&mut reader).take(MAX_LINE as u64 + 1).read_until(b'\n', &mut line).await {
			Ok(0) => return,
			Ok(_) => {}
			Err(e) => {
				eprintln!("notify socket: reading failed: {e}");
				return;
			}
		}
		if line.len() > MAX_LINE {
			eprintln!("notify socket: a line longer than {MAX_LINE} bytes is taken as an overflow");
			let _ = items.send(Item::Notice(Notice::Lost));
			while line.last() != Some(&b'\n') {
				line.clear();
				match (&mut reader).take(MAX_LINE as u64).read_until(b'\n', &mut line).await {
					Ok(0) | Err(_) => return,
					Ok(_) => {}
				}
			}
			continue;
		}
		let Ok(text) = std::str::from_utf8(&line) else {
			eprintln!("notify socket: skipped a line that is not UTF-8");
			continue;
		};
		let text = text.trim();
		if text.is_empty() {
			continue;
		}
		match parse(text, &dir) {
			Ok(parsed) => {
				for problem in parsed.problems {
					eprintln!("notify socket: skipped a change: {problem}");
				}
				if let Some(notice) = parsed.notice
					&& items.send(Item::Notice(notice)).is_err()
				{
					return;
				}
				if let Some(sync) = parsed.sync {
					let (done, synced) = oneshot::channel();
					if items.send(Item::Synced(done)).is_err() || replies.send((sync, synced)).is_err() {
						return;
					}
				}
			}
			Err(e) => eprintln!("notify socket: skipped a line: {e}"),
		}
	}
}

pub async fn apply(mut items: mpsc::UnboundedReceiver<Item>, config: ConfigHandle, share: String) {
	while let Some(item) = items.recv().await {
		let reported = match item {
			Item::Synced(done) => {
				let _ = done.send(());
				Ok(())
			}
			Item::Notice(Notice::Changes(changes)) if changes.is_empty() => Ok(()),
			Item::Notice(Notice::Changes(changes)) => config.report_host_changes(&share, &changes).await,
			Item::Notice(Notice::Lost) => config.report_host_changes_lost(&share).await,
		};
		if let Err(e) = reported {
			eprintln!("notify socket: reporting to share {share} failed: {e}");
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use tokio::io::AsyncWriteExt;

	fn p(s: &str) -> SmbPath {
		s.parse().unwrap()
	}

	#[test]
	fn paths_stay_inside_the_share() {
		assert_eq!(share_path("src/lib.rs").unwrap(), p("src\\lib.rs"));
		for bad in ["", "/etc/passwd", "../outside", "a/../b", "a/./b", "./a", "a//b", "a/", "a\\b", "a:b", "a*", "a\nb", ".."] {
			assert!(share_path(bad).is_err(), "{bad:?} accepted");
		}
	}

	#[test]
	fn a_message_becomes_host_changes_with_the_kind_of_entry_on_disk() {
		let dir = std::env::temp_dir().join(format!("sbx-share-notify-{}", std::process::id()));
		let _ = std::fs::remove_dir_all(&dir);
		std::fs::create_dir_all(dir.join("d")).unwrap();
		std::fs::write(dir.join("f"), b"x").unwrap();
		let line = r#"{"changes":[
			{"action":"added","path":"d"},
			{"action":"added","path":"f"},
			{"action":"added","path":"gone"},
			{"action":"removed","path":"d/old"},
			{"action":"modified","path":"f"},
			{"action":"renamed","from":"e","path":"d"},
			{"action":"renamed","path":"f"},
			{"action":"modified","path":"f","from":"g"},
			{"action":"touched","path":"f"},
			{"action":"added","path":"../escape"}
		],"extra":1}"#
			.replace(['\n', '\t'], "");
		let Parsed { notice, sync, problems } = parse(&line, &dir).unwrap();
		std::fs::remove_dir_all(&dir).unwrap();
		assert_eq!(sync, None);
		assert_eq!(
			notice.unwrap(),
			Notice::Changes(vec![
				HostChange::Added { path: p("d"), directory: Some(true) },
				HostChange::Added { path: p("f"), directory: Some(false) },
				HostChange::Added { path: p("gone"), directory: None },
				HostChange::Removed { path: p("d\\old"), directory: None },
				HostChange::Modified { path: p("f") },
				HostChange::Renamed { from: p("e"), to: p("d"), directory: Some(true) },
			])
		);
		assert_eq!(problems.len(), 4, "{problems:?}");
		assert!(problems[3].contains("../escape"), "{problems:?}");
	}

	#[test]
	fn overflow_wins_sync_takes_integers_and_other_lines_are_errors() {
		let dir = Path::new("/nonexistent");
		let notice = |line: &str| parse(line, dir).unwrap().notice;
		let sync = |line: &str| parse(line, dir).unwrap().sync.map(|n| n.to_string());
		assert_eq!(notice(r#"{"overflow":true,"changes":[{"action":"added","path":"a"}]}"#), Some(Notice::Lost));
		assert_eq!(notice(r#"{"changes":[]}"#), Some(Notice::Changes(vec![])));
		assert_eq!(notice(r#"{"sync":7}"#), None);
		assert_eq!(sync(r#"{"sync":7}"#).as_deref(), Some("7"));
		assert_eq!(sync(r#"{"sync":-3}"#).as_deref(), Some("-3"));
		assert_eq!(sync(r#"{"sync":18446744073709551615}"#).as_deref(), Some("18446744073709551615"));
		assert_eq!(notice(r#"{"changes":[],"sync":1}"#), Some(Notice::Changes(vec![])));
		for bad in ["not json", "{}", r#"{"sync":1.5}"#, r#"{"sync":"1"}"#, r#"{"changes":[{"path":"a"}]}"#, r#"{"changes":"a"}"#] {
			assert!(parse(bad, dir).is_err(), "{bad} accepted");
		}
	}

	#[tokio::test]
	async fn the_socket_takes_lines_in_order_and_an_overlong_one_as_an_overflow() {
		let dir = std::env::temp_dir().join(format!("sbx-share-socket-{}", std::process::id()));
		let _ = std::fs::remove_dir_all(&dir);
		std::fs::create_dir_all(&dir).unwrap();
		let socket = dir.join("notify.sock");
		std::fs::write(&socket, b"").unwrap();
		assert!(bind(&socket).is_err());
		std::fs::remove_file(&socket).unwrap();
		drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());
		let listener = bind(&socket).unwrap();
		use std::os::unix::fs::PermissionsExt;
		assert_eq!(std::fs::metadata(&socket).unwrap().permissions().mode() & 0o777, 0o600);

		let (tx, mut rx) = mpsc::unbounded_channel();
		let task = tokio::spawn(listen(listener, dir.clone(), tx));
		let mut client = UnixStream::connect(&socket).await.unwrap();
		let long = format!("{{\"changes\":[],\"pad\":\"{}\"}}\n", "x".repeat(MAX_LINE));
		let text = format!(
			"{}\nnot json\n{}\n{long}\n{}",
			r#"{"changes":[{"action":"added","path":"a"}]}"#,
			r#"{"changes":[{"action":"removed","path":"../b"},{"action":"removed","path":"b"}]}"#,
			r#"{"overflow":true}"#,
		);
		client.write_all(text.as_bytes()).await.unwrap();
		client.shutdown().await.unwrap();
		let mut got = Vec::new();
		while got.len() < 4 {
			match tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.unwrap().unwrap() {
				Item::Notice(notice) => got.push(notice),
				Item::Synced(_) => panic!("no sync was sent"),
			}
		}
		task.abort();
		std::fs::remove_dir_all(&dir).unwrap();
		assert_eq!(
			got,
			[
				Notice::Changes(vec![HostChange::Added { path: p("a"), directory: None }]),
				Notice::Changes(vec![HostChange::Removed { path: p("b"), directory: None }]),
				Notice::Lost,
				Notice::Lost,
			]
		);
	}

	#[tokio::test]
	async fn a_sync_is_answered_in_order_once_the_lines_before_it_are_applied() {
		let dir = std::env::temp_dir().join(format!("sbx-share-sync-{}", std::process::id()));
		let _ = std::fs::remove_dir_all(&dir);
		std::fs::create_dir_all(&dir).unwrap();
		let socket = dir.join("notify.sock");
		let (tx, mut rx) = mpsc::unbounded_channel();
		let task = tokio::spawn(listen(bind(&socket).unwrap(), dir.clone(), tx));
		let mut client = UnixStream::connect(&socket).await.unwrap();
		client
			.write_all(b"{\"changes\":[{\"action\":\"added\",\"path\":\"a\"}]}\n{\"sync\":7}\n{\"changes\":[],\"sync\":-3}\n")
			.await
			.unwrap();
		client.shutdown().await.unwrap();
		let mut next = async || tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.unwrap().unwrap();
		assert!(matches!(next().await, Item::Notice(Notice::Changes(_))));
		let Item::Synced(first) = next().await else { panic!("no sync") };
		assert!(matches!(next().await, Item::Notice(Notice::Changes(_))));
		let Item::Synced(second) = next().await else { panic!("no second sync") };
		let mut answers = BufReader::new(client);
		let mut line = String::new();
		assert!(tokio::time::timeout(Duration::from_millis(200), answers.read_line(&mut line)).await.is_err());
		second.send(()).unwrap();
		assert!(tokio::time::timeout(Duration::from_millis(200), answers.read_line(&mut line)).await.is_err());
		first.send(()).unwrap();
		for want in ["{\"synced\":7}\n", "{\"synced\":-3}\n"] {
			line.clear();
			tokio::time::timeout(Duration::from_secs(5), answers.read_line(&mut line)).await.unwrap().unwrap();
			assert_eq!(line, want);
		}
		line.clear();
		assert_eq!(answers.read_line(&mut line).await.unwrap(), 0);
		task.abort();
		std::fs::remove_dir_all(&dir).unwrap();
	}
}
