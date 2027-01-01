use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::{
	Error,
	format::{self, Listing, Trace, VERSION},
};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Outcome {
	Found,
	Missing,
}

#[derive(Default)]
struct Seen {
	found: bool,
	missing: bool,
	made: bool,
	written: bool,
	removed: bool,
	now: Option<Outcome>,
	opened: bool,
	epoch: u64,
}

pub struct Recorder {
	skip: Vec<Vec<u8>>,
	seen: HashMap<Box<[u8]>, Seen>,
	skipped_opens: HashSet<Box<[u8]>>,
	listed: HashSet<(Vec<u8>, BTreeSet<Vec<u8>>, bool)>,
	epoch: u64,
}

fn below(path: &[u8], dir: &[u8]) -> bool {
	path.strip_prefix(dir)
		.is_some_and(|rest| rest.is_empty() || rest[0] == b'/')
}

pub fn tidy(path: &mut Vec<u8>) {
	let mut out = 0;
	let mut at = 0;
	while at < path.len() {
		let end = path[at..]
			.iter()
			.position(|b| *b == b'/')
			.map_or(path.len(), |n| at + n);
		if end > at && &path[at..end] != b"." {
			path[out] = b'/';
			path.copy_within(at..end, out + 1);
			out += 1 + end - at;
		}
		at = end + 1;
	}
	if out == 0 {
		path[0] = b'/';
		out = 1;
	}
	path.truncate(out);
}

impl Recorder {
	pub fn new(skip: impl IntoIterator<Item = Vec<u8>>) -> Self {
		Self {
			skip: skip
				.into_iter()
				.filter(|dir| dir.starts_with(b"/"))
				.map(|mut dir| {
					tidy(&mut dir);
					dir
				})
				.collect(),
			seen: HashMap::new(),
			skipped_opens: HashSet::new(),
			listed: HashSet::new(),
			epoch: 0,
		}
	}

	pub(crate) fn skips(&self, path: &[u8]) -> bool {
		self.skip.iter().any(|dir| below(path, dir))
			&& !path.split(|b| *b == b'/').any(|part| part == b"..")
	}

	fn of(&mut self, path: &[u8]) -> &mut Seen {
		if !self.seen.contains_key(path) {
			self.seen.insert(path.into(), Seen::default());
		}
		let seen = self.seen.get_mut(path).expect("inserted above");
		if seen.epoch != self.epoch {
			seen.epoch = self.epoch;
			seen.now = None;
			seen.opened = false;
		}
		seen
	}

	fn current(&self, path: &[u8]) -> Option<&Seen> {
		self.seen.get(path).filter(|seen| seen.epoch == self.epoch)
	}

	pub(crate) fn knows_look(&self, path: &[u8]) -> bool {
		self.current(path).is_some_and(|seen| seen.now.is_some())
	}

	pub(crate) fn knows_open(&self, path: &[u8], writes: bool, creates: bool) -> bool {
		if self.skips(path) {
			return !writes && !creates && self.skipped_opens.contains(path);
		}
		self.current(path).is_some_and(|seen| match seen.now {
			Some(Outcome::Missing) => !creates,
			Some(Outcome::Found) => {
				seen.opened && (!writes || seen.written) && (!creates || seen.made)
			}
			None => false,
		})
	}

	pub(crate) fn looked(&mut self, path: &[u8], outcome: Outcome) {
		if self.skips(path) {
			return;
		}
		let seen = self.of(path);
		seen.now = Some(outcome);
		match outcome {
			Outcome::Found => seen.found = true,
			Outcome::Missing => seen.missing = true,
		}
	}

	pub(crate) fn opened(&mut self, path: &[u8], real: Option<&[u8]>, writes: bool, creates: bool) {
		if self.skips(path) {
			self.skipped_opens.insert(path.into());
		} else {
			self.looked(path, Outcome::Found);
			let seen = self.of(path);
			seen.opened = true;
			seen.written |= writes;
			seen.made |= creates;
		}
		if let Some(real) = real {
			self.looked(real, Outcome::Found);
		}
	}

	pub(crate) fn open_missed(&mut self, path: &[u8]) {
		if self.skips(path) {
			self.skipped_opens.insert(path.into());
		}
		self.looked(path, Outcome::Missing);
	}

	pub(crate) fn wrote(&mut self, path: &[u8]) {
		if !self.skips(path) {
			self.of(path).written = true;
		}
	}

	pub(crate) fn made(&mut self, path: &[u8]) {
		if self.skips(path) {
			return;
		}
		let seen = self.of(path);
		seen.made = true;
		seen.now = None;
		seen.opened = false;
	}

	pub(crate) fn removed(&mut self, path: &[u8]) {
		if self.skips(path) {
			return;
		}
		let seen = self.of(path);
		seen.removed = true;
		seen.now = None;
		seen.opened = false;
	}

	pub(crate) fn tree_changed(&mut self) {
		self.epoch += 1;
	}

	pub(crate) fn listed(&mut self, dir: Vec<u8>, names: BTreeSet<Vec<u8>>, complete: bool) {
		if !self.skips(&dir) {
			self.listed.insert((dir, names, complete));
		}
	}

	pub fn trace(self) -> Trace {
		let seen: BTreeMap<_, _> = self.seen.into_iter().collect();
		let paths = |kind: fn(&Seen) -> bool| {
			seen.iter()
				.filter(|(_, seen)| kind(seen))
				.map(|(path, _)| path.to_vec())
				.collect()
		};
		let mut listed: Vec<_> = self.listed.into_iter().collect();
		listed.sort();
		Trace {
			version: VERSION,
			found: paths(|seen| seen.found),
			missing: paths(|seen| seen.missing),
			made: paths(|seen| seen.made),
			written: paths(|seen| seen.written),
			removed: paths(|seen| seen.removed),
			listed: listed
				.into_iter()
				.map(|(dir, names, complete)| Listing {
					dir,
					names: names.into_iter().collect(),
					complete,
				})
				.collect(),
		}
	}

	pub fn encode(self) -> Result<Vec<u8>, Error> {
		format::encode(&self.trace())
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn recorder() -> Recorder {
		Recorder::new([b"/nix/store/".to_vec()])
	}

	#[test]
	fn paths_lose_only_empty_and_dot_parts() {
		for (given, want) in [
			("/a//b/./c/", "/a/b/c"),
			("/a/../b", "/a/../b"),
			("//", "/"),
			("/.", "/"),
			("/a/.b", "/a/.b"),
		] {
			let mut path = given.as_bytes().to_vec();
			tidy(&mut path);
			assert_eq!(String::from_utf8(path).unwrap(), want);
		}
	}

	#[test]
	fn skipped_folders_leave_nothing_but_what_is_reached_through_them() {
		let mut r = recorder();
		r.looked(b"/nix/store/a", Outcome::Found);
		r.looked(b"/nix/storeroom", Outcome::Found);
		r.looked(b"/nix/store/../../w", Outcome::Found);
		assert!(!r.knows_open(b"/nix/store/link", false, false));
		r.opened(b"/nix/store/link", Some(b"/w/b"), false, false);
		assert!(r.knows_open(b"/nix/store/link", false, false));
		assert_eq!(
			r.trace().found,
			[
				b"/nix/store/../../w".to_vec(),
				b"/nix/storeroom".to_vec(),
				b"/w/b".to_vec()
			]
		);
	}

	#[test]
	fn what_is_known_is_looked_at_again_once_it_was_made_removed_or_its_tree_moved() {
		let mut r = recorder();
		r.looked(b"/w/a", Outcome::Missing);
		assert!(r.knows_look(b"/w/a"));
		assert!(!r.knows_open(b"/w/a", true, true));
		r.made(b"/w/a");
		assert!(!r.knows_look(b"/w/a"));
		r.looked(b"/w/a", Outcome::Found);
		assert!(!r.knows_open(b"/w/a", false, false));
		r.removed(b"/w/a");
		assert!(!r.knows_look(b"/w/a"));
		r.looked(b"/w/b", Outcome::Found);
		r.tree_changed();
		assert!(!r.knows_look(b"/w/b"));
		let trace = r.trace();
		assert_eq!(trace.found, [b"/w/a".to_vec(), b"/w/b".to_vec()]);
		assert_eq!(trace.missing, [b"/w/a".to_vec()]);
		assert_eq!(trace.made, [b"/w/a".to_vec()]);
		assert_eq!(trace.removed, [b"/w/a".to_vec()]);
	}
}
