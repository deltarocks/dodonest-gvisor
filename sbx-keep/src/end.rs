use std::collections::HashSet;
use std::fs;
use std::io::Result;
use std::process::ExitCode;
use std::thread::sleep;
use std::time::{Duration, Instant};

use libc::{c_int, pid_t};

use crate::tree::below;

const POLL: Duration = Duration::from_millis(50);
const GRACE: Duration = Duration::from_secs(3);
const GIVE_UP: Duration = Duration::from_secs(10);
const KEEPER_GRACE: Duration = Duration::from_secs(1);

fn matches(entry: &[u8], pattern: &[u8]) -> bool {
    match pattern.strip_suffix(b"*") {
        Some(prefix) => entry.starts_with(prefix),
        None => entry == pattern,
    }
}

fn tagged(pid: pid_t, tag: &[u8], except: Option<&[u8]>) -> bool {
    let name = tag
        .iter()
        .position(|&b| b == b'=')
        .map_or(tag, |at| &tag[..=at]);
    let Ok(environ) = fs::read(format!("/proc/{pid}/environ")) else {
        return false;
    };
    environ
        .split(|&b| b == 0)
        .find(|entry| entry.starts_with(name))
        .is_some_and(|entry| matches(entry, tag) && !except.is_some_and(|e| matches(entry, e)))
}

fn signal(pids: impl Iterator<Item = pid_t>, name: c_int, refused: &mut HashSet<pid_t>) {
    for pid in pids {
        if unsafe { libc::kill(pid, name) } == -1
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
        {
            refused.insert(pid);
        }
    }
}

pub fn end(tag: &[u8], except: Option<&[u8]>) -> Result<ExitCode> {
    let mut refused = HashSet::new();
    let find = || below(|pid, _| tagged(pid, tag, except));
    let mut left = find()?;
    let running: Vec<pid_t> = left
        .iter()
        .filter(|(_, p)| !p.keeper)
        .map(|(&pid, _)| pid)
        .collect();
    let count = running.len();
    signal(running.into_iter(), libc::SIGTERM, &mut refused);
    let deadline = Instant::now() + GRACE;
    let mut alone: Option<Instant> = None;
    while !left.is_empty() {
        let now = Instant::now();
        if now >= deadline + GIVE_UP {
            break;
        }
        let ours: Vec<pid_t> = left
            .iter()
            .filter(|(pid, p)| !p.keeper && !refused.contains(pid))
            .map(|(&pid, _)| pid)
            .collect();
        if !ours.is_empty() {
            alone = None;
            if now >= deadline {
                signal(ours.into_iter(), libc::SIGKILL, &mut refused);
            }
        } else if left.keys().any(|pid| refused.contains(pid)) {
            if now >= deadline {
                break;
            }
        } else if now.duration_since(*alone.get_or_insert(now)) >= KEEPER_GRACE {
            signal(left.keys().copied(), libc::SIGKILL, &mut refused);
        }
        sleep(POLL);
        left = find()?;
    }
    println!("{count}");
    let mut others: Vec<_> = left
        .iter()
        .filter(|(_, p)| !p.keeper)
        .map(|(pid, _)| pid)
        .collect();
    others.sort();
    for pid in &others {
        println!("{pid}");
    }
    Ok(ExitCode::SUCCESS)
}
