use std::ffi::OsString;
use std::fs::File;
use std::io::Write;
use std::os::fd::AsFd;
use std::os::fd::OwnedFd;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::os::unix::process::ExitStatusExt;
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
use rustix::io::retry_on_intr;
use rustix::mount::MountFlags;
use rustix::mount::MountPropagationFlags;
use rustix::pipe::PipeFlags;
use rustix::process::Pid;
use rustix::process::Signal;
use rustix::process::WaitOptions;
use rustix::process::WaitStatus;
use rustix::thread::LinkNameSpaceType;
use rustix::thread::UnshareFlags;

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
    #[arg(
        long,
        num_args = 1..,
        value_terminator = ";",
        allow_hyphen_values = true
    )]
    attach: Vec<OsString>,
    #[arg(last = true, required = true)]
    command: Vec<OsString>,
}

const FORWARDED: [Signal; 3] = [Signal::TERM, Signal::INT, Signal::HUP];

static CHILD: AtomicI32 = AtomicI32::new(0);

fn die_with_parent() -> std::io::Result<()> {
    let parent = parent_id();
    rustix::process::set_parent_process_death_signal(Some(Signal::KILL))?;
    if parent_id() != parent {
        return Err(rustix::io::Errno::SRCH.into());
    }
    Ok(())
}

fn exec(command: &[OsString]) -> anyhow::Error {
    let error = Command::new(&command[0]).args(&command[1..]).exec();
    anyhow::Error::new(error).context(format!("executing {}", command[0].to_string_lossy()))
}

enum Forked {
    Child,
    Parent(Pid),
}

fn fork() -> Result<Forked> {
    match unsafe { libc::fork() } {
        -1 => Err(anyhow::Error::new(std::io::Error::last_os_error()).context("forking")),
        0 => Ok(Forked::Child),
        pid => Ok(Forked::Parent(
            Pid::from_raw(pid).context("fork returned an invalid pid")?,
        )),
    }
}

fn exit_child(error: anyhow::Error) -> ! {
    eprintln!("sbx-run: {error:#}");
    unsafe { libc::_exit(127) }
}

enum Disposition {
    Forward,
    Default,
}

fn set_disposition(signal: Signal, disposition: Disposition) {
    let handler = match disposition {
        Disposition::Forward => forward as *const () as libc::sighandler_t,
        Disposition::Default => libc::SIG_DFL,
    };
    unsafe { libc::signal(signal.as_raw(), handler) };
}

extern "C" fn forward(signal: libc::c_int) {
    if let (Some(child), Some(signal)) = (
        Pid::from_raw(CHILD.load(Ordering::Relaxed)),
        Signal::from_named_raw(signal),
    ) {
        let _ = rustix::process::kill_process(child, signal);
    }
}

fn wait_child(child: Pid) -> Result<WaitStatus> {
    match retry_on_intr(|| rustix::process::waitpid(Some(child), WaitOptions::empty()))? {
        Some((_, status)) => Ok(status),
        None => bail!("waitpid returned no status"),
    }
}

fn spawn_and_wait(
    command: &[OsString],
    mut prepare: impl FnMut() -> std::io::Result<()> + Send + Sync + 'static,
) -> Result<ExitCode> {
    let mut spawn = Command::new(&command[0]);
    spawn.args(&command[1..]);
    unsafe {
        spawn.pre_exec(move || {
            die_with_parent()?;
            prepare()
        })
    };
    let mut child = spawn
        .spawn()
        .with_context(|| format!("starting {}", command[0].to_string_lossy()))?;
    CHILD.store(child.id() as i32, Ordering::Relaxed);
    for signal in FORWARDED {
        set_disposition(signal, Disposition::Forward);
    }
    let status = child.wait().context("waiting for the command")?;
    if let Some(raw) = status.signal() {
        if let Some(signal) = Signal::from_named_raw(raw) {
            set_disposition(signal, Disposition::Default);
            let _ = rustix::process::kill_process(rustix::process::getpid(), signal);
        }
        return Ok(ExitCode::from((128 + raw) as u8));
    }
    Ok(ExitCode::from(status.code().unwrap_or(127) as u8))
}

fn run(die: bool, cgroup: Option<PathBuf>, command: &[OsString]) -> Result<ExitCode> {
    if let Some(dir) = cgroup {
        std::fs::write(dir.join("cgroup.procs"), "0")
            .with_context(|| format!("joining the cgroup {}", dir.display()))?;
    }
    if die {
        die_with_parent().context("dying with the parent")?;
    }
    Err(exec(command))
}

fn enter(target: i32, user: bool, net: bool, pid: bool, command: &[OsString]) -> Result<ExitCode> {
    let wanted = [
        (user, "user", LinkNameSpaceType::User),
        (net, "net", LinkNameSpaceType::Network),
        (pid, "pid_for_children", LinkNameSpaceType::ProcessID),
    ];
    let mut namespaces = Vec::new();
    for (_, name, kind) in wanted.into_iter().filter(|(on, ..)| *on) {
        let path = format!("/proc/{target}/ns/{name}");
        let file = File::open(&path).with_context(|| format!("opening {path}"))?;
        if kind == LinkNameSpaceType::ProcessID {
            ensure_pid_init(target, &file)?;
        }
        namespaces.push((file, name, kind));
    }
    for (file, name, kind) in &namespaces {
        rustix::thread::move_into_link_name_space(file.as_fd(), Some(*kind))
            .with_context(|| format!("entering the {name} namespace of {target}"))?;
    }
    drop(namespaces);
    if pid {
        spawn_and_wait(command, || Ok(()))
    } else {
        Err(exec(command))
    }
}

fn ensure_pid_init(target: i32, namespace: &File) -> Result<()> {
    let wanted = namespace
        .metadata()
        .with_context(|| format!("reading the PID namespace of {target}"))?;
    let path = format!("/proc/{target}/task/{target}/children");
    let children = std::fs::read_to_string(&path).with_context(|| format!("reading {path}"))?;
    let has_init = children.split_whitespace().any(|child| {
        std::fs::metadata(format!("/proc/{child}/ns/pid"))
            .is_ok_and(|ns| ns.dev() == wanted.dev() && ns.ino() == wanted.ino())
    });
    if !has_init {
        bail!("the PID namespace of {target} has no init process yet");
    }
    Ok(())
}

struct Attach {
    helper: Pid,
    ready: OwnedFd,
}

impl Attach {
    fn fork(command: &[OsString]) -> Result<Self> {
        let holder = rustix::process::getpid();
        let (wait, ready) =
            rustix::pipe::pipe_with(PipeFlags::CLOEXEC).context("creating the attach pipe")?;
        let helper = match fork()? {
            Forked::Child => {
                drop(ready);
                let prepared = die_with_parent()
                    .context("dying with the holder")
                    .and_then(|()| wait_for_ready(&wait))
                    .and_then(|()| {
                        rustix::stdio::dup2_stdout(std::io::stderr())
                            .context("redirecting stdout to stderr")
                    });
                exit_child(match prepared {
                    Ok(()) => {
                        let mut command = command.to_vec();
                        command.push(holder.as_raw_nonzero().to_string().into());
                        exec(&command)
                    }
                    Err(error) => error,
                })
            }
            Forked::Parent(helper) => helper,
        };
        Ok(Self { helper, ready })
    }

    fn run(self) -> Result<()> {
        File::from(self.ready)
            .write_all(&[1])
            .context("signalling the attach helper")?;
        let status = wait_child(self.helper).context("waiting for the attach command")?;
        if status.exit_status() != Some(0) {
            bail!(
                "the attach command failed with status {:#x}",
                status.as_raw()
            );
        }
        Ok(())
    }
}

fn wait_for_ready(fd: &OwnedFd) -> Result<()> {
    let mut byte = [0u8];
    match retry_on_intr(|| rustix::io::read(fd, &mut byte)).context("waiting for the holder")? {
        0 => bail!("the holder exited before its namespaces were ready"),
        _ => Ok(()),
    }
}

fn mount_proc() -> std::io::Result<()> {
    Ok(rustix::mount::mount(
        c"proc",
        c"/proc",
        c"proc",
        MountFlags::NOSUID | MountFlags::NODEV | MountFlags::NOEXEC,
        None,
    )?)
}

fn unshare(args: UnshareArgs) -> Result<ExitCode> {
    let uid = rustix::process::geteuid().as_raw();
    let gid = rustix::process::getegid().as_raw();
    let mut flags = UnshareFlags::NEWUSER;
    if args.net {
        flags |= UnshareFlags::NEWNET;
    }
    if args.pid {
        flags |= UnshareFlags::NEWPID;
    }
    if args.mount_proc {
        flags |= UnshareFlags::NEWNS;
    }
    let attach = match args.attach.is_empty() {
        true => None,
        false => Some(Attach::fork(&args.attach)?),
    };
    unsafe { rustix::thread::unshare_unsafe(flags) }.context("unsharing namespaces")?;
    if args.map_root_user {
        std::fs::write("/proc/self/setgroups", "deny").context("denying setgroups")?;
        std::fs::write("/proc/self/uid_map", format!("0 {uid} 1")).context("mapping the user")?;
        std::fs::write("/proc/self/gid_map", format!("0 {gid} 1")).context("mapping the group")?;
    }
    if args.mount_proc {
        rustix::mount::mount_change(
            c"/",
            MountPropagationFlags::PRIVATE | MountPropagationFlags::REC,
        )
        .context("making mounts private")?;
    }
    if let Some(attach) = attach {
        attach.run()?;
    }
    let mount = args.mount_proc;
    spawn_and_wait(&args.command, move || match mount {
        true => mount_proc(),
        false => Ok(()),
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
