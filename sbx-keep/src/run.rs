use std::ffi::{CStr, CString};
use std::io::{Error, Result};
use std::process::ExitCode;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};
use std::{mem, ptr};

use libc::{c_int, pid_t};

use crate::tree::below;

pub const NAME: &CStr = c"sbx-keep";

const RELAYED: [c_int; 4] = [libc::SIGHUP, libc::SIGINT, libc::SIGQUIT, libc::SIGTERM];
const IGNORED: [c_int; 2] = [libc::SIGTSTP, libc::SIGPIPE];
const KILL_POLL_MS: c_int = 50;
const GIVE_UP: Duration = Duration::from_secs(10);

static RELAY: AtomicI32 = AtomicI32::new(-1);

#[cfg(target_os = "android")]
use libc::__errno as errno_location;
#[cfg(not(target_os = "android"))]
use libc::__errno_location as errno_location;

extern "C" fn relay(signal: c_int) {
    let byte = signal as u8;
    unsafe {
        let errno = *errno_location();
        libc::write(RELAY.load(Ordering::Relaxed), (&raw const byte).cast(), 1);
        *errno_location() = errno;
    }
}

extern "C" fn noticed(_: c_int) {}

fn check(result: c_int) -> Result<c_int> {
    if result == -1 {
        Err(Error::last_os_error())
    } else {
        Ok(result)
    }
}

fn set_signal(signal: c_int, action: libc::sighandler_t) {
    unsafe { libc::signal(signal, action) };
}

fn blocked(signals: &[c_int]) -> libc::sigset_t {
    unsafe {
        let mut set = mem::zeroed();
        let mut old = mem::zeroed();
        libc::sigemptyset(&mut set);
        for &signal in signals {
            libc::sigaddset(&mut set, signal);
        }
        libc::sigprocmask(libc::SIG_BLOCK, &set, &mut old);
        old
    }
}

fn set_mask(mask: &libc::sigset_t) {
    unsafe { libc::sigprocmask(libc::SIG_SETMASK, mask, ptr::null_mut()) };
}

fn pipe() -> Result<[c_int; 2]> {
    let mut ends = [0; 2];
    check(unsafe { libc::pipe2(ends.as_mut_ptr(), libc::O_CLOEXEC) })?;
    Ok(ends)
}

fn leave_stdio() -> Result<()> {
    let null = check(unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) })?;
    for fd in 0..3 {
        check(unsafe { libc::dup2(null, fd) })?;
    }
    if null > 2 {
        unsafe { libc::close(null) };
    }
    Ok(())
}

fn fork() -> Result<pid_t> {
    check(unsafe { libc::fork() })
}

fn quit(code: c_int) -> ! {
    unsafe { libc::_exit(code) }
}

fn command(args: &[CString], mask: &libc::sigset_t) -> ! {
    unsafe { libc::setpgid(0, 0) };
    if unsafe { libc::isatty(0) } == 1 {
        set_signal(libc::SIGTTOU, libc::SIG_IGN);
        unsafe { libc::tcsetpgrp(0, libc::getpgrp()) };
        set_signal(libc::SIGTTOU, libc::SIG_DFL);
    }
    for signal in RELAYED.into_iter().chain(IGNORED).chain([libc::SIGCHLD]) {
        set_signal(signal, libc::SIG_DFL);
    }
    set_mask(mask);
    let mut argv: Vec<_> = args.iter().map(|arg| arg.as_ptr()).collect();
    argv.push(ptr::null());
    unsafe { libc::execvp(argv[0], argv.as_ptr()) };
    let error = Error::last_os_error();
    eprintln!("sbx-keep: {}: {error}", args[0].to_string_lossy());
    quit(if error.raw_os_error() == Some(libc::ENOENT) {
        127
    } else {
        126
    })
}

fn pass_on(signal: c_int, main: Option<pid_t>) {
    if let Some(main) = main {
        unsafe { libc::kill(-main, signal) };
    }
    let own = std::process::id() as pid_t;
    let orphans = below(|pid, process| process.parent == own && Some(pid) != main);
    for (pid, process) in orphans.unwrap_or_default() {
        if Some(process.group) != main {
            unsafe { libc::kill(pid, signal) };
        }
    }
}

fn kill_all() {
    let own = std::process::id() as pid_t;
    for pid in below(|_, process| process.parent == own)
        .unwrap_or_default()
        .keys()
    {
        unsafe { libc::kill(*pid, libc::SIGKILL) };
    }
}

fn keep(args: &[CString], signals: c_int, report: c_int, mask: &libc::sigset_t) -> Result<()> {
    check(unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) })?;
    for signal in RELAYED {
        set_signal(signal, libc::SIG_IGN);
    }
    set_signal(libc::SIGCHLD, noticed as *const () as libc::sighandler_t);
    let mut main = match fork()? {
        0 => command(args, mask),
        pid => Some(pid),
    };
    if let Some(main) = main {
        unsafe { libc::setpgid(main, main) };
    }
    unsafe { libc::setsid() };
    unsafe { libc::chdir(c"/".as_ptr()) };
    leave_stdio()?;
    let mut waiting = unsafe { mem::zeroed() };
    unsafe { libc::sigemptyset(&mut waiting) };
    let mut front = true;
    let mut killing: Option<Instant> = None;
    loop {
        let mut status: c_int = 0;
        loop {
            let pid = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
            if pid == -1 {
                let error = Error::last_os_error();
                return match error.raw_os_error() {
                    Some(libc::ECHILD) => Ok(()),
                    _ => Err(error),
                };
            }
            if pid == 0 {
                break;
            }
            if Some(pid) == main {
                main = None;
                let bytes = status.to_ne_bytes();
                unsafe { libc::write(report, bytes.as_ptr().cast(), bytes.len()) };
                unsafe { libc::close(report) };
            }
        }
        if killing.is_some_and(|since| since.elapsed() < GIVE_UP) {
            kill_all();
        } else {
            killing = None;
        }
        let pause = libc::timespec {
            tv_sec: 0,
            tv_nsec: libc::c_long::from(KILL_POLL_MS) * 1_000_000,
        };
        let mut poll = libc::pollfd {
            fd: if front { signals } else { -1 },
            events: libc::POLLIN,
            revents: 0,
        };
        let timeout = match killing {
            Some(_) => &raw const pause,
            None => ptr::null(),
        };
        if unsafe { libc::ppoll(&mut poll, 1, timeout, &waiting) } != 1 {
            continue;
        }
        let mut signal = 0u8;
        match unsafe { libc::read(signals, (&raw mut signal).cast(), 1) } {
            1 => pass_on(c_int::from(signal), main),
            0 => {
                front = false;
                if main.is_some() {
                    killing = Some(Instant::now());
                }
            }
            _ => {}
        }
    }
}

fn reported(from: c_int) -> Option<c_int> {
    let mut bytes = [0u8; mem::size_of::<c_int>()];
    loop {
        let read = unsafe { libc::read(from, bytes.as_mut_ptr().cast(), bytes.len()) };
        if read == -1 && Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        return (read == bytes.len() as isize).then(|| c_int::from_ne_bytes(bytes));
    }
}

fn die_of(signal: c_int) -> ! {
    let none = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    unsafe { libc::setrlimit(libc::RLIMIT_CORE, &none) };
    set_signal(signal, libc::SIG_DFL);
    let mut mask = unsafe { mem::zeroed() };
    unsafe { libc::sigemptyset(&mut mask) };
    set_mask(&mask);
    unsafe { libc::raise(signal) };
    quit(128 + signal)
}

pub fn run(args: &[&[u8]]) -> Result<ExitCode> {
    let args = args
        .iter()
        .map(|arg| CString::new(*arg))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    check(unsafe { libc::prctl(libc::PR_SET_NAME, NAME.as_ptr(), 0, 0, 0) })?;
    let [from, to] = pipe()?;
    let [signals, relayed] = pipe()?;
    let held: Vec<c_int> = RELAYED.into_iter().chain([libc::SIGCHLD]).collect();
    let mask = blocked(&held);
    for signal in IGNORED {
        set_signal(signal, libc::SIG_IGN);
    }
    if fork()? == 0 {
        unsafe { libc::close(from) };
        unsafe { libc::close(relayed) };
        quit(match keep(&args, signals, to, &mask) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("sbx-keep: {e}");
                125
            }
        });
    }
    unsafe { libc::close(to) };
    unsafe { libc::close(signals) };
    RELAY.store(relayed, Ordering::Relaxed);
    for signal in RELAYED {
        set_signal(signal, relay as *const () as libc::sighandler_t);
    }
    set_mask(&mask);
    leave_stdio()?;
    match reported(from) {
        Some(status) if libc::WIFSIGNALED(status) => die_of(libc::WTERMSIG(status)),
        Some(status) => Ok(ExitCode::from(libc::WEXITSTATUS(status) as u8)),
        None => die_of(libc::SIGKILL),
    }
}
