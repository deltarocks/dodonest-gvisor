use std::ffi::OsString;
use std::fs::File;
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::os::unix::process::parent_id;
use std::path::PathBuf;
use std::process::Command;
use std::process::ExitCode;
use std::sync::atomic::AtomicI32;
use std::sync::atomic::Ordering;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use clap::Args;
use clap::Parser;
use clap::Subcommand;

#[derive(Parser)]
#[command(name = "sbx-run")]
struct Cli {
    #[command(subcommand)]
    mode: Mode,
}

#[derive(Subcommand)]
enum Mode {
    Run {
        #[arg(long)]
        die_with_parent: bool,
        #[arg(long)]
        cgroup: Option<PathBuf>,
        #[arg(last = true, required = true)]
        command: Vec<OsString>,
    },
    Enter {
        #[arg(long)]
        target: i32,
        #[arg(long)]
        user: bool,
        #[arg(long)]
        net: bool,
        #[arg(long)]
        pid: bool,
        #[arg(last = true, required = true)]
        command: Vec<OsString>,
    },
    Unshare(UnshareArgs),
}

#[derive(Args)]
struct UnshareArgs {
    #[arg(long)]
    net: bool,
    #[arg(long)]
    pid: bool,
    #[arg(long)]
    mount_proc: bool,
    #[arg(long)]
    map_root_user: bool,
    #[arg(long)]
    wait_stdin: bool,
    #[arg(last = true, required = true)]
    command: Vec<OsString>,
}

static CHILD: AtomicI32 = AtomicI32::new(0);

fn os_error(what: String) -> anyhow::Error {
    anyhow::Error::new(std::io::Error::last_os_error()).context(what)
}

fn die_with_parent() -> Result<()> {
    let parent = parent_id();
    if unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong) } != 0 {
        return Err(os_error("setting the parent death signal".into()));
    }
    if parent_id() != parent {
        bail!("the parent exited before sbx-run started");
    }
    Ok(())
}

fn exec(command: &[OsString]) -> anyhow::Error {
    let error = Command::new(&command[0]).args(&command[1..]).exec();
    anyhow::Error::new(error).context(format!("executing {}", command[0].to_string_lossy()))
}

extern "C" fn forward(signal: libc::c_int) {
    let child = CHILD.load(Ordering::Relaxed);
    if child > 0 {
        unsafe { libc::kill(child, signal) };
    }
}

fn fork_and_wait(command: &[OsString], prepare: impl FnOnce() -> Result<()>) -> Result<ExitCode> {
    let child = unsafe { libc::fork() };
    if child == -1 {
        return Err(os_error("forking".into()));
    }
    if child == 0 {
        let error = match die_with_parent().and_then(|()| prepare()) {
            Ok(()) => exec(command),
            Err(error) => error,
        };
        eprintln!("sbx-run: {error:#}");
        unsafe { libc::_exit(127) };
    }
    CHILD.store(child, Ordering::Relaxed);
    for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        unsafe { libc::signal(signal, forward as *const () as libc::sighandler_t) };
    }
    let mut status = 0;
    while unsafe { libc::waitpid(child, &mut status, 0) } != child {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EINTR) {
            return Err(anyhow::Error::new(error).context("waiting for the command"));
        }
    }
    if libc::WIFSIGNALED(status) {
        let signal = libc::WTERMSIG(status);
        unsafe {
            libc::signal(signal, libc::SIG_DFL);
            libc::kill(libc::getpid(), signal);
        }
        return Ok(ExitCode::from((128 + signal) as u8));
    }
    Ok(ExitCode::from(libc::WEXITSTATUS(status) as u8))
}

fn run(die: bool, cgroup: Option<PathBuf>, command: &[OsString]) -> Result<ExitCode> {
    if let Some(dir) = cgroup {
        std::fs::write(dir.join("cgroup.procs"), "0")
            .with_context(|| format!("joining the cgroup {}", dir.display()))?;
    }
    if die {
        die_with_parent()?;
    }
    Err(exec(command))
}

fn enter(target: i32, user: bool, net: bool, pid: bool, command: &[OsString]) -> Result<ExitCode> {
    let wanted = [
        (user, "user", libc::CLONE_NEWUSER),
        (net, "net", libc::CLONE_NEWNET),
        (pid, "pid_for_children", libc::CLONE_NEWPID),
    ];
    let mut namespaces = Vec::new();
    for (_, name, flag) in wanted.into_iter().filter(|(on, ..)| *on) {
        let path = format!("/proc/{target}/ns/{name}");
        let file = File::open(&path).with_context(|| format!("opening {path}"))?;
        namespaces.push((file, name, flag));
    }
    for (file, name, flag) in &namespaces {
        if unsafe { libc::setns(file.as_raw_fd(), *flag) } != 0 {
            return Err(os_error(format!(
                "entering the {name} namespace of {target}"
            )));
        }
    }
    drop(namespaces);
    if pid {
        fork_and_wait(command, || Ok(()))
    } else {
        Err(exec(command))
    }
}

fn wait_for_start() -> Result<()> {
    let mut byte = 0u8;
    loop {
        match unsafe { libc::read(0, (&mut byte as *mut u8).cast(), 1) } {
            1 => return Ok(()),
            0 => bail!("stdin closed before the start signal"),
            _ => {
                let error = std::io::Error::last_os_error();
                if error.raw_os_error() != Some(libc::EINTR) {
                    return Err(anyhow::Error::new(error).context("waiting for the start signal"));
                }
            }
        }
    }
}

fn detach_stdin() -> Result<()> {
    let null = File::open("/dev/null").context("opening /dev/null")?;
    if unsafe { libc::dup2(null.as_raw_fd(), 0) } == -1 {
        return Err(os_error("detaching stdin".into()));
    }
    Ok(())
}

fn mount_proc() -> Result<()> {
    let flags = libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC;
    let result = unsafe {
        libc::mount(
            c"proc".as_ptr(),
            c"/proc".as_ptr(),
            c"proc".as_ptr(),
            flags,
            std::ptr::null(),
        )
    };
    if result != 0 {
        return Err(os_error("mounting /proc".into()));
    }
    Ok(())
}

fn unshare(args: UnshareArgs) -> Result<ExitCode> {
    let uid = unsafe { libc::geteuid() };
    let gid = unsafe { libc::getegid() };
    let mut flags = libc::CLONE_NEWUSER;
    if args.net {
        flags |= libc::CLONE_NEWNET;
    }
    if args.pid {
        flags |= libc::CLONE_NEWPID;
    }
    if args.mount_proc {
        flags |= libc::CLONE_NEWNS;
    }
    if unsafe { libc::unshare(flags) } != 0 {
        return Err(os_error("unsharing namespaces".into()));
    }
    if args.map_root_user {
        std::fs::write("/proc/self/setgroups", "deny").context("denying setgroups")?;
        std::fs::write("/proc/self/uid_map", format!("0 {uid} 1")).context("mapping the user")?;
        std::fs::write("/proc/self/gid_map", format!("0 {gid} 1")).context("mapping the group")?;
    }
    if args.mount_proc {
        let result = unsafe {
            libc::mount(
                std::ptr::null(),
                c"/".as_ptr(),
                std::ptr::null(),
                libc::MS_REC | libc::MS_PRIVATE,
                std::ptr::null(),
            )
        };
        if result != 0 {
            return Err(os_error("making mounts private".into()));
        }
    }
    if args.wait_stdin {
        wait_for_start()?;
    }
    fork_and_wait(&args.command, || {
        if args.wait_stdin {
            detach_stdin()?;
        }
        if args.mount_proc {
            mount_proc()?;
        }
        Ok(())
    })
}

fn main() -> ExitCode {
    let result = match Cli::parse().mode {
        Mode::Run {
            die_with_parent,
            cgroup,
            command,
        } => run(die_with_parent, cgroup, &command),
        Mode::Enter {
            target,
            user,
            net,
            pid,
            command,
        } => enter(target, user, net, pid, &command),
        Mode::Unshare(args) => unshare(args),
    };
    match result {
        Ok(code) => code,
        Err(error) => {
            eprintln!("sbx-run: {error:#}");
            ExitCode::from(127)
        }
    }
}
