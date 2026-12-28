use std::ffi::OsStr;
use std::ffi::OsString;
use std::fs::OpenOptions;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;
use std::process::Output;
use std::process::Stdio;

use rustix::pty::OpenptFlags;

const MEMBERS: &str = r#""cwd":"/","user":{"uid":1,"gid":2}"#;

fn on_path(name: &str) -> PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|dir| dir.join(name))
        .find(|path| path.is_file())
        .unwrap_or_else(|| panic!("{name} is not on PATH"))
}

fn exec(env: &[&OsStr], client: &[&str], args: &[&OsStr]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_sbx-run"));
    command.env_clear().stdin(Stdio::null());
    command.args(["exec", "--members", MEMBERS]);
    for pair in env {
        let mut flag = OsString::from("--env=");
        flag.push(pair);
        command.arg(flag);
    }
    command.args(["--client-args", &client.len().to_string(), "--"]);
    command
        .arg(on_path(client[0]))
        .args(&client[1..])
        .args(args);
    command
}

fn spec(env: &[&OsStr], args: &[&OsStr]) -> Command {
    exec(env, &["cat", "/dev/fd/9"], args)
}

fn output(command: &mut Command) -> Output {
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn expected(terminal: bool, args: &[&[u8]], env: &[&[u8]]) -> Vec<u8> {
    let list = |values: &[&[u8]]| {
        values
            .iter()
            .map(|value| [b"\"", *value, b"\""].concat())
            .collect::<Vec<_>>()
            .join(&b","[..])
    };
    [
        format!("{{\"terminal\":{terminal},\"args\":[").as_bytes(),
        &list(args),
        b"],\"env\":[",
        &list(env),
        b"],",
        MEMBERS.as_bytes(),
        b"}",
    ]
    .concat()
}

#[track_caller]
fn assert_bytes(actual: &[u8], expected: &[u8]) {
    assert_eq!(
        actual.escape_ascii().to_string(),
        expected.escape_ascii().to_string()
    );
}

#[test]
fn keeps_every_byte_of_arguments_and_variables() {
    let bytes: Vec<u8> = (1..=255).collect();
    let mut escaped = Vec::new();
    for byte in 1..=255u8 {
        match byte {
            1..32 => escaped.extend(format!("\\u00{byte:02x}").bytes()),
            b'"' => escaped.extend(b"\\\""),
            b'\\' => escaped.extend(b"\\\\"),
            _ => escaped.push(byte),
        }
    }
    let pair = [b"A=", &bytes[..]].concat();
    let output = output(
        spec(
            &[OsStr::from_bytes(&pair)],
            &[
                OsStr::from_bytes(&bytes),
                OsStr::new(""),
                OsStr::new("--"),
                OsStr::new("--env=x"),
                OsStr::from_bytes(b"a\xe2\x82b"),
            ],
        )
        .env("IN3PRE3_SANDBOX_ENV", "TOKEN")
        .env("TOKEN", OsStr::from_bytes(&bytes)),
    );
    assert_bytes(
        &output.stdout,
        &expected(
            false,
            &[&escaped, b"", b"--", b"--env=x", b"a\xe2\x82b"],
            &[
                &[b"A=", &escaped[..]].concat(),
                &[b"TOKEN=", &escaped[..]].concat(),
            ],
        ),
    );
}

#[test]
fn adds_only_the_named_variables_after_the_given_ones() {
    let output = output(
        spec(&[OsStr::new("HOME=/static"), OsStr::new("-X=1")], &[])
            .env("IN3PRE3_SANDBOX_ENV", " HOME\t GONE\n")
            .env("HOME", "/passed=x")
            .env("OTHER", "x"),
    );
    assert_bytes(
        &output.stdout,
        &expected(false, &[], &[b"HOME=/static", b"-X=1", b"HOME=/passed=x"]),
    );
}

#[test]
fn rejects_invalid_names() {
    for name in ["NOT-A-NAME", "1A", "A=B", "\u{e9}", "OK *"] {
        let output = spec(&[], &[])
            .env("IN3PRE3_SANDBOX_ENV", name)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(125), "{name}");
        assert_eq!(output.stdout, b"");
        assert!(String::from_utf8_lossy(&output.stderr).contains("is not a variable name"));
    }
}

#[test]
fn hands_over_a_spec_larger_than_a_pipe() {
    let arg = "x".repeat(100_000);
    let output = output(&mut spec(&[], &[OsStr::new(&arg); 8]));
    assert_bytes(&output.stdout, &expected(false, &[arg.as_bytes(); 8], &[]));
}

#[test]
fn sets_terminal_when_stdin_is_one() {
    let master = rustix::pty::openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).unwrap();
    rustix::pty::grantpt(&master).unwrap();
    rustix::pty::unlockpt(&master).unwrap();
    let name = rustix::pty::ptsname(&master, Vec::new()).unwrap();
    let terminal = OpenOptions::new()
        .read(true)
        .write(true)
        .open(OsStr::from_bytes(name.to_bytes()))
        .unwrap();
    let output = output(spec(&[], &[OsStr::new("true")]).stdin(terminal));
    assert_bytes(&output.stdout, &expected(true, &[b"true"], &[]));
}

#[test]
fn starts_the_client_with_an_empty_environment() {
    let output = output(
        exec(&[OsStr::new("A=1")], &["env"], &[])
            .env("IN3PRE3_SANDBOX_ENV", "TOKEN")
            .env("TOKEN", "secret"),
    );
    assert_eq!(output.stdout, b"");
}

#[test]
fn keeps_passed_descriptors_open_and_replaces_the_one_of_the_spec() {
    for occupied in [false, true] {
        let (reader, mut writer) = std::io::pipe().unwrap();
        writer.write_all(b"passed|").unwrap();
        drop(writer);
        let mut command = exec(&[], &["cat", "/dev/fd/5", "/dev/fd/9"], &[]);
        let source = reader.as_raw_fd();
        unsafe {
            command.pre_exec(move || {
                let last = if occupied { 9 } else { 8 };
                for fd in (3..=last).filter(|fd| *fd != source) {
                    if libc::dup2(source, fd) == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                Ok(())
            })
        };
        let output = output(&mut command);
        assert_bytes(
            &output.stdout,
            &[&b"passed|"[..], &expected(false, &[], &[])].concat(),
        );
    }
}
