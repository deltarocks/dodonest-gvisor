use std::collections::HashMap;
use std::fs;
use std::io::Result;

use libc::pid_t;

use crate::run::NAME;

pub struct Process {
    pub parent: pid_t,
    pub group: pid_t,
    pub keeper: bool,
}

fn process(pid: pid_t) -> Option<Process> {
    let stat = fs::read(format!("/proc/{pid}/stat")).ok()?;
    let open = stat.iter().position(|&b| b == b'(')?;
    let close = stat.iter().rposition(|&b| b == b')')?;
    let rest = str::from_utf8(stat.get(close + 2..)?).ok()?;
    let mut fields = rest.split(' ');
    if matches!(fields.next()?, "Z" | "X") {
        return None;
    }
    Some(Process {
        parent: fields.next()?.parse().ok()?,
        group: fields.next()?.parse().ok()?,
        keeper: &stat[open + 1..close] == NAME.to_bytes(),
    })
}

pub fn below(root: impl Fn(pid_t, &Process) -> bool) -> Result<HashMap<pid_t, Process>> {
    let own = std::process::id() as pid_t;
    let mut all = HashMap::new();
    for entry in fs::read_dir("/proc")? {
        let Some(pid) = entry?.file_name().to_str().and_then(|n| n.parse().ok()) else {
            continue;
        };
        if pid != own
            && let Some(found) = process(pid)
        {
            all.insert(pid, found);
        }
    }
    let mut children: HashMap<pid_t, Vec<pid_t>> = HashMap::new();
    for (&pid, process) in &all {
        children.entry(process.parent).or_default().push(pid);
    }
    let mut queue: Vec<pid_t> = all
        .iter()
        .filter(|&(&pid, process)| root(pid, process))
        .map(|(&pid, _)| pid)
        .collect();
    let mut found = HashMap::new();
    while let Some(pid) = queue.pop() {
        if let Some(process) = all.remove(&pid) {
            found.insert(pid, process);
            queue.extend(children.remove(&pid).unwrap_or_default());
        }
    }
    Ok(found)
}
