use std::fs;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const KEEP: &str = env!("CARGO_BIN_EXE_sbx-keep");

fn tag(name: &str) -> String {
    format!("{}/{name}", std::process::id())
}

fn start(tag: &str, script: &str) -> Child {
    Command::new(KEEP)
        .args(["run", "--", "sh", "-c", script])
        .env("KEEP_TEST", tag)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .process_group(0)
        .spawn()
        .unwrap()
}

fn end(args: &[&str]) -> String {
    let out = Command::new(KEEP).arg("end").args(args).output().unwrap();
    assert!(out.status.success());
    String::from_utf8(out.stdout).unwrap()
}

fn runs(pid: &str) -> bool {
    fs::read_to_string(format!("/proc/{pid}/stat"))
        .is_ok_and(|stat| !stat[stat.rfind(')').unwrap()..].starts_with(") Z"))
}

const ESCAPE: &str =
    "sleep=$(command -v sleep); (env -i \"$sleep\" 300 > /dev/null & echo $!) | cat;";

fn line(child: &mut Child) -> String {
    let mut line = String::new();
    BufReader::new(child.stdout.as_mut().unwrap())
        .read_line(&mut line)
        .unwrap();
    line.trim().to_owned()
}

#[test]
fn an_orphan_without_the_tag_ends_while_the_command_runs() {
    let tag = tag("runs");
    let mut child = start(&tag, &format!("{ESCAPE} sleep 300"));
    let pid = line(&mut child);
    assert!(runs(&pid));
    assert_eq!(end(&[&format!("KEEP_TEST={tag}x")]), "0\n");
    assert!(runs(&pid));
    end(&[&format!("KEEP_TEST={tag}")]);
    assert!(!runs(&pid));
    assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGTERM));
}

#[test]
fn an_orphan_ends_after_the_command_did_and_holds_neither_its_exit_nor_its_output() {
    let tag = tag("left");
    let mut child = start(&tag, &format!("{ESCAPE} exit 7"));
    let pid = line(&mut child);
    let mut rest = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut rest)
        .unwrap();
    assert_eq!(child.wait().unwrap().code(), Some(7));
    assert!(runs(&pid));
    assert_eq!(
        end(&[
            &format!("KEEP_TEST={tag}*"),
            "--except",
            &format!("KEEP_TEST={tag}*")
        ]),
        "0\n"
    );
    assert!(runs(&pid));
    assert_eq!(end(&[&format!("KEEP_TEST={tag}*")]), "1\n");
    assert!(!runs(&pid));
}

const COUNTING: &str = "for s in HUP INT QUIT TERM; do trap \"echo $s\" $s; done; \
    trap 'echo end; exit 3' USR1; echo $$; while :; do sleep 0.05; done";

fn start_tty(tag: &str, script: &str) -> (Child, fs::File) {
    use std::os::fd::{FromRawFd as _, OwnedFd};
    let (mut ours, mut theirs) = (0, 0);
    let made = unsafe {
        libc::openpty(
            &mut ours,
            &mut theirs,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    assert_eq!(made, 0);
    unsafe { libc::fcntl(ours, libc::F_SETFD, libc::FD_CLOEXEC) };
    let theirs = unsafe { OwnedFd::from_raw_fd(theirs) };
    let mut command = Command::new(KEEP);
    command
        .args(["run", "--", "sh", "-c", script])
        .env("KEEP_TEST", tag)
        .stdin(theirs.try_clone().unwrap())
        .stdout(theirs.try_clone().unwrap())
        .stderr(theirs);
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            libc::ioctl(0, libc::TIOCSCTTY, 0);
            Ok(())
        })
    };
    (command.spawn().unwrap(), unsafe {
        fs::File::from_raw_fd(ours)
    })
}

fn stops_once(child: &mut Child, out: impl std::io::Read) {
    let mut out = BufReader::new(out)
        .lines()
        .map(|l| l.unwrap().trim().to_owned());
    let pid: i32 = out.next().unwrap().parse().unwrap();
    for (signal, name) in [
        (libc::SIGHUP, "HUP"),
        (libc::SIGINT, "INT"),
        (libc::SIGQUIT, "QUIT"),
        (libc::SIGTERM, "TERM"),
    ] {
        unsafe { libc::kill(-(child.id() as i32), signal) };
        assert_eq!(out.next().unwrap(), name);
    }
    std::thread::sleep(Duration::from_millis(300));
    unsafe { libc::kill(pid, libc::SIGUSR1) };
    assert_eq!(out.next().unwrap(), "end");
    assert_eq!(child.wait().unwrap().code(), Some(3));
}

#[test]
fn each_signal_reaches_the_command_once() {
    let mut child = start(&tag("once"), COUNTING);
    let out = child.stdout.take().unwrap();
    stops_once(&mut child, out);
}

#[test]
fn each_signal_reaches_a_command_in_a_terminal_once() {
    let (mut child, ours) = start_tty(&tag("tty"), COUNTING);
    stops_once(&mut child, ours);
}

#[test]
fn a_terminal_that_closes_or_gets_control_c_tells_the_command_once() {
    let dir = std::env::temp_dir().join(format!("keep-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let said = dir.join("said");
    let script = format!(
        "trap 'echo INT >> {0}' INT; trap 'echo HUP >> {0}; sleep 0.3; exit' HUP; echo up; while :; do sleep 0.05; done",
        said.display()
    );
    let (mut child, ours) = start_tty(&tag("close"), &script);
    let mut out = BufReader::new(ours);
    let mut up = String::new();
    out.read_line(&mut up).unwrap();
    out.get_mut().write_all(&[3]).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    drop(out);
    child.wait().unwrap();
    assert_eq!(fs::read_to_string(&said).unwrap(), "INT\nHUP\n");
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn an_orphan_hears_the_signals_of_the_job_once_and_one_still_owned_does_not() {
    let dir = std::env::temp_dir().join(format!("keep-orphan-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let said = dir.join("said");
    let tag = tag("orphan");
    let script = format!(
        "set -m; (env -i \"PATH=$PATH\" sh -c 'trap \"echo TERM >> {0}\" TERM; echo up; while :; do sleep 0.05; done' &); \
         sh -c 'trap \"echo owned >> {0}\" TERM; echo up; while :; do sleep 0.05; done' & \
         trap 'sleep 0.5; exit 4' TERM; while :; do sleep 0.05; done",
        said.display()
    );
    let mut child = start(&tag, &script);
    let mut out = BufReader::new(child.stdout.take().unwrap()).lines();
    out.next().unwrap().unwrap();
    out.next().unwrap().unwrap();
    std::thread::sleep(Duration::from_millis(200));
    unsafe { libc::kill(-(child.id() as i32), libc::SIGTERM) };
    assert_eq!(child.wait().unwrap().code(), Some(4));
    assert_eq!(fs::read_to_string(&said).unwrap(), "TERM\n");
    end(&[&format!("KEEP_TEST={tag}")]);
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn killing_what_was_started_kills_all_of_it() {
    let mut child = start(&tag("killed"), &format!("{ESCAPE} echo $$; sleep 300"));
    let mut out = BufReader::new(child.stdout.take().unwrap()).lines();
    let pids = [out.next().unwrap().unwrap(), out.next().unwrap().unwrap()];
    assert!(pids.iter().all(|pid| runs(pid.trim())));
    child.kill().unwrap();
    child.wait().unwrap();
    let started = Instant::now();
    while pids.iter().any(|pid| runs(pid.trim())) {
        assert!(started.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_keeper_survives_the_signals_of_its_command_and_kills_one_that_ignores_them() {
    let tag = tag("deaf");
    let mut child = start(&tag, "trap '' TERM; echo $$; while :; do sleep 1; done");
    let pid = line(&mut child);
    unsafe { libc::kill(-(child.id() as i32), libc::SIGTERM) };
    std::thread::sleep(Duration::from_millis(200));
    assert!(runs(&pid));
    end(&[&format!("KEEP_TEST={tag}")]);
    assert!(!runs(&pid));
    assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGKILL));
}

#[test]
fn the_command_reads_the_input_and_a_keeper_without_processes_exits() {
    let tag = tag("input");
    let mut child = start(&tag, "read x; echo \"got $x\"");
    child.stdin.take().unwrap().write_all(b"it\n").unwrap();
    assert_eq!(line(&mut child), "got it");
    assert!(child.wait().unwrap().success());
    let started = Instant::now();
    assert_eq!(end(&[&format!("KEEP_TEST={tag}")]), "0\n");
    assert!(started.elapsed() < Duration::from_secs(1));
}

#[test]
fn a_command_that_is_not_there_exits_with_127() {
    let out = Command::new(KEEP)
        .args(["run", "--", "no-such-command"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(127));
    assert!(String::from_utf8_lossy(&out.stderr).contains("no-such-command"));
}
