use std::{
	collections::{BTreeSet, HashMap},
	ffi::CString,
	fs, io, mem, ptr,
	sync::atomic::{AtomicI32, Ordering},
};

use libc::{c_int, c_long, c_void, pid_t};
use linux_raw_sys::ptrace::{PTRACE_GET_SYSCALL_INFO, ptrace_syscall_info};

use super::{
	calls::{self, Call, Effect, Flags},
	filter::{FOREIGN, Filter},
	process,
};
use crate::{
	Error,
	record::{Outcome, Recorder},
};

const OPTIONS: c_int = libc::PTRACE_O_TRACESECCOMP
	| libc::PTRACE_O_TRACEFORK
	| libc::PTRACE_O_TRACEVFORK
	| libc::PTRACE_O_TRACECLONE
	| libc::PTRACE_O_TRACEEXEC
	| libc::PTRACE_O_TRACESYSGOOD
	| libc::PTRACE_O_EXITKILL;
const SYSCALL_STOP: c_int = libc::SIGTRAP | 0x80;
const NOT_STARTED: c_int = 127;

static COMMAND: AtomicI32 = AtomicI32::new(0);

extern "C" fn pass_on(signal: c_int) {
	unsafe { libc::kill(COMMAND.load(Ordering::Relaxed), signal) };
}

fn on_end(handler: libc::sighandler_t) {
	for signal in [libc::SIGTERM, libc::SIGHUP] {
		unsafe { libc::signal(signal, handler) };
	}
}

fn last(what: &'static str) -> Error {
	Error::System(what, io::Error::last_os_error())
}

enum Pending {
	Looks(Vec<(Effect, Vec<u8>)>),
	Open {
		path: Vec<u8>,
		writes: bool,
		creates: bool,
	},
	List {
		fd: u64,
		dir: Vec<u8>,
		buffer: u64,
		name_at: usize,
	},
}

struct Listing {
	dir: Vec<u8>,
	names: BTreeSet<Vec<u8>>,
}

struct Tracer<'r> {
	recorder: &'r mut Recorder,
	calls: Vec<Option<Call>>,
	pending: HashMap<pid_t, Pending>,
	listings: HashMap<(pid_t, u64), Listing>,
	foreign: Option<pid_t>,
	path: Vec<u8>,
}

#[cfg(target_env = "gnu")]
type Request = libc::c_uint;
#[cfg(not(target_env = "gnu"))]
type Request = c_int;

unsafe fn ptrace(request: Request, pid: pid_t, addr: usize, data: usize) -> c_long {
	unsafe { libc::ptrace(request, pid, addr as *mut c_void, data as *mut c_void) }
}

fn info(pid: pid_t) -> Option<ptrace_syscall_info> {
	let mut info: ptrace_syscall_info = unsafe { mem::zeroed() };
	let size = mem::size_of_val(&info);
	let got = unsafe {
		ptrace(
			PTRACE_GET_SYSCALL_INFO as Request,
			pid,
			size,
			&raw mut info as usize,
		)
	};
	(got > 0).then_some(info)
}

impl Tracer<'_> {
	fn path(&mut self, pid: pid_t, args: &[u64; 6], path: usize, at: Option<usize>) -> Option<()> {
		process::text(pid, args[path], &mut self.path)?;
		if self.path.is_empty() {
			return None;
		}
		process::absolute(pid, at.map(|at| args[at]), &mut self.path)
	}

	fn entered(&mut self, pid: pid_t) -> Option<Pending> {
		let info = info(pid)?;
		let seccomp = unsafe { info.__bindgen_anon_1.seccomp };
		if seccomp.ret_data == FOREIGN {
			self.foreign.get_or_insert(pid);
			return None;
		}
		let args = &seccomp.args;
		match (*self.calls.get(seccomp.nr as usize)?)? {
			Call::Open { path, at, flags } => {
				self.path(pid, args, path, at)?;
				let flags = match flags {
					Flags::Arg(at) => args[at],
					Flags::How(at) => {
						u64::from_ne_bytes(process::memory(pid, args[at], 8)?.try_into().ok()?)
					}
					#[cfg(target_arch = "x86_64")]
					Flags::Create => (libc::O_CREAT | libc::O_WRONLY | libc::O_TRUNC) as u64,
				} as c_int;
				let writes = flags & (libc::O_WRONLY | libc::O_RDWR | libc::O_TRUNC) != 0;
				let creates = flags & libc::O_CREAT != 0;
				(!self.recorder.knows_open(&self.path, writes, creates)).then(|| Pending::Open {
					path: self.path.clone(),
					writes,
					creates,
				})
			}
			Call::List { name_at } => {
				let dir = process::opened(pid, args[0] as i32 as i64)?;
				(!self.recorder.skips(&dir)).then_some(Pending::List {
					fd: args[0],
					dir,
					buffer: args[1],
					name_at,
				})
			}
			Call::Paths(paths) => {
				let mut all = Vec::new();
				for arg in paths {
					if self.path(pid, args, arg.path, arg.at).is_none()
						|| self.recorder.skips(&self.path)
						|| arg.effect == Effect::Look && self.recorder.knows_look(&self.path)
					{
						continue;
					}
					all.push((arg.effect, self.path.clone()));
				}
				(!all.is_empty()).then_some(Pending::Looks(all))
			}
		}
	}

	fn returned(&mut self, pid: pid_t, pending: Pending, result: Result<i64, c_int>) {
		let recorder = &mut *self.recorder;
		match pending {
			Pending::Open {
				path,
				writes,
				creates,
			} => match result {
				Ok(fd) => {
					let real = process::opened(pid, fd);
					recorder.opened(&path, real.as_deref(), writes, creates);
				}
				Err(libc::ENOENT) => recorder.open_missed(&path),
				Err(_) => {}
			},
			Pending::List {
				fd,
				dir,
				buffer,
				name_at,
			} => {
				let Ok(read) = result else { return };
				let key = (pid, fd);
				if self.listings.get(&key).is_some_and(|open| open.dir != dir) {
					let open = self.listings.remove(&key).expect("looked up above");
					recorder.listed(open.dir, open.names, false);
				}
				let mut open = self.listings.remove(&key).unwrap_or(Listing {
					dir,
					names: BTreeSet::new(),
				});
				if read == 0 {
					recorder.listed(open.dir, open.names, true);
					return;
				}
				if let Some(entries) = process::memory(pid, buffer, read as usize) {
					process::names(&entries, name_at, &mut open.names);
				}
				self.listings.insert(key, open);
			}
			Pending::Looks(paths) => {
				for (effect, path) in paths {
					match (effect, result) {
						(Effect::Look, Ok(_)) => recorder.looked(&path, Outcome::Found),
						(Effect::Look, Err(libc::ENOENT)) => {
							recorder.looked(&path, Outcome::Missing);
						}
						(_, Err(_)) => {}
						(Effect::Write, Ok(_)) => recorder.wrote(&path),
						(Effect::Make, Ok(_)) => recorder.made(&path),
						(Effect::Remove, Ok(_)) => recorder.removed(&path),
						(Effect::Link, Ok(_)) => {
							recorder.made(&path);
							recorder.tree_changed();
						}
						(Effect::Move, Ok(_)) => {
							recorder.made(&path);
							let at = std::os::unix::ffi::OsStrExt::from_bytes(path.as_slice());
							let moved: &std::ffi::OsStr = at;
							if fs::symlink_metadata(moved).is_ok_and(|found| !found.is_file()) {
								recorder.tree_changed();
							}
						}
					}
				}
			}
		}
	}

	fn ended(&mut self, pid: pid_t) {
		self.pending.remove(&pid);
		let open: Vec<_> = self
			.listings
			.extract_if(|(of, _), _| *of == pid)
			.map(|(_, listing)| listing)
			.collect();
		for Listing { dir, names } in open {
			self.recorder.listed(dir, names, false);
		}
	}

	fn go_on(&self, pid: pid_t, signal: c_int) {
		let request = if self.pending.contains_key(&pid) {
			libc::PTRACE_SYSCALL
		} else {
			libc::PTRACE_CONT
		};
		unsafe { ptrace(request, pid, 0, signal as usize) };
	}

	fn stopped(&mut self, pid: pid_t, status: c_int) {
		let signal = libc::WSTOPSIG(status);
		match status >> 16 {
			libc::PTRACE_EVENT_SECCOMP => {
				match self.entered(pid) {
					Some(pending) => self.pending.insert(pid, pending),
					None => self.pending.remove(&pid),
				};
				self.go_on(pid, 0);
			}
			libc::PTRACE_EVENT_EXEC => {
				let mut former: libc::c_ulong = 0;
				unsafe { ptrace(libc::PTRACE_GETEVENTMSG, pid, 0, &raw mut former as usize) };
				if let Some(pending) = self.pending.remove(&(former as pid_t)) {
					self.returned(pid, pending, Ok(0));
				}
				self.ended(pid);
				self.go_on(pid, 0);
			}
			libc::PTRACE_EVENT_STOP if signal != libc::SIGTRAP => {
				unsafe { ptrace(libc::PTRACE_LISTEN, pid, 0, 0) };
			}
			0 if signal == SYSCALL_STOP => {
				if let Some(pending) = self.pending.remove(&pid)
					&& let Some(info) = info(pid)
				{
					let exit = unsafe { info.__bindgen_anon_1.exit };
					let result = if exit.is_error != 0 {
						Err(-exit.rval as c_int)
					} else {
						Ok(exit.rval)
					};
					self.returned(pid, pending, result);
				}
				self.go_on(pid, 0);
			}
			0 => self.go_on(pid, signal),
			_ => self.go_on(pid, 0),
		}
	}

	fn follow(&mut self, command: pid_t) -> Result<u8, Error> {
		let mut code = 0;
		loop {
			let mut status = 0;
			let pid = unsafe { libc::waitpid(-1, &mut status, libc::__WALL) };
			if pid < 0 {
				match io::Error::last_os_error() {
					e if e.raw_os_error() == Some(libc::ECHILD) => return Ok(code),
					e if e.kind() == io::ErrorKind::Interrupted => continue,
					e => return Err(Error::System("waiting for the command", e)),
				}
			}
			if libc::WIFSTOPPED(status) {
				self.stopped(pid, status);
				continue;
			}
			self.ended(pid);
			if pid == command {
				on_end(libc::SIG_DFL);
				code = if libc::WIFSIGNALED(status) {
					128 + libc::WTERMSIG(status) as u8
				} else {
					libc::WEXITSTATUS(status) as u8
				};
			}
		}
	}
}

fn start(command: &[Vec<u8>]) -> Result<pid_t, Error> {
	let args = command
		.iter()
		.map(|arg| CString::new(arg.as_slice()))
		.collect::<Result<Vec<_>, _>>()?;
	let argv: Vec<_> = args
		.iter()
		.map(|arg| arg.as_ptr())
		.chain([ptr::null()])
		.collect();
	let filter = Filter::new();
	let mut gate = [0; 2];
	if unsafe { libc::pipe2(gate.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
		return Err(last("making a pipe"));
	}
	let pid = unsafe { libc::fork() };
	if pid < 0 {
		return Err(last("starting a process"));
	}
	if pid == 0 {
		unsafe {
			libc::close(gate[1]);
			let mut open = 0u8;
			if libc::read(gate[0], (&raw mut open).cast(), 1) == 1 {
				match filter.install() {
					Ok(()) => {
						libc::execvp(argv[0], argv.as_ptr());
						eprintln!(
							"sbx-trace: {} cannot be run: {}",
							args[0].to_string_lossy(),
							io::Error::last_os_error()
						);
					}
					Err(e) => eprintln!("sbx-trace: the seccomp filter was refused: {e}"),
				}
			}
			libc::_exit(NOT_STARTED);
		}
	}
	let seized = unsafe { ptrace(libc::PTRACE_SEIZE, pid, 0, OPTIONS as usize) };
	let refused = (seized != 0).then(|| last("tracing the command"));
	unsafe {
		if refused.is_none() {
			libc::write(gate[1], [1u8].as_ptr().cast(), 1);
		}
		libc::close(gate[0]);
		libc::close(gate[1]);
	}
	match refused {
		Some(e) => Err(e),
		None => Ok(pid),
	}
}

pub fn run(
	command: Vec<Vec<u8>>,
	recorder: &mut Recorder,
) -> Result<(u8, Result<(), Error>), Error> {
	let pid = start(&command)?;
	COMMAND.store(pid, Ordering::Relaxed);
	on_end(pass_on as extern "C" fn(c_int) as libc::sighandler_t);
	unsafe {
		for signal in [libc::SIGINT, libc::SIGQUIT] {
			libc::signal(signal, libc::SIG_IGN);
		}
	}
	let count = calls::all()
		.map(|(nr, _)| nr as usize + 1)
		.max()
		.unwrap_or(0);
	let mut known = vec![None; count];
	for (nr, call) in calls::all() {
		known[nr as usize] = Some(call);
	}
	let mut tracer = Tracer {
		recorder,
		calls: known,
		pending: HashMap::new(),
		listings: HashMap::new(),
		foreign: None,
		path: Vec::new(),
	};
	let code = tracer.follow(pid)?;
	let followed = tracer
		.foreign
		.map_or(Ok(()), |pid| Err(Error::Foreign(pid)));
	Ok((code, followed))
}
