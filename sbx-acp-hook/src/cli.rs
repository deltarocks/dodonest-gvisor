use std::path::PathBuf;

use thiserror::Error;

pub const DEFAULT_SOCKET: &str = "./hook.sock";
pub const SOCKET_ENV: &str = "ACP_HOOK_SOCKET";
pub const SECRET_FILE_ENV: &str = "ACP_HOOK_SECRET_FILE";
pub const RELAY_SOCKET_ENV: &str = "ACP_RELAY_SOCKET";
pub const RELAY_SECRET_FILE_ENV: &str = "ACP_RELAY_SECRET_FILE";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Hook(HookArgs),
    Relay(RelayArgs),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookArgs {
    pub socket: PathBuf,
    pub secret_file: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelayArgs {
    pub socket: PathBuf,
    pub secret_file: PathBuf,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum CliError {
    #[error("missing subcommand (expected 'hook' or 'relay')")]
    MissingSubcommand,
    #[error("unknown subcommand: {0} (expected 'hook' or 'relay')")]
    UnknownSubcommand(String),
    #[error("unknown flag: {0}")]
    UnknownFlag(String),
    #[error("missing value for {0}")]
    MissingValue(String),
    #[error("missing socket path; pass --socket or set {0}")]
    MissingSocket(&'static str),
    #[error("missing key file; pass --secret-file or set {0}")]
    MissingSecretFile(&'static str),
    #[error("secrets must not be passed in argv; use --secret-file")]
    SecretInArgv,
    #[error("unexpected positional argument: {0}")]
    UnexpectedArg(String),
}

pub fn parse<I, F>(args: I, mut get_env: F) -> Result<Command, CliError>
where
    I: IntoIterator<Item = String>,
    F: FnMut(&str) -> Option<String>,
{
    let mut iter = args.into_iter();
    let sub = iter.next().ok_or(CliError::MissingSubcommand)?;
    match sub.as_str() {
        "hook" => parse_hook(iter, &mut get_env).map(Command::Hook),
        "relay" => parse_relay(iter, &mut get_env).map(Command::Relay),
        other => Err(CliError::UnknownSubcommand(other.to_owned())),
    }
}

fn parse_common<I>(mut iter: I) -> Result<(Option<PathBuf>, Option<PathBuf>), CliError>
where
    I: Iterator<Item = String>,
{
    let mut socket: Option<PathBuf> = None;
    let mut secret_file: Option<PathBuf> = None;

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--socket" => {
                let val = iter.next().ok_or_else(|| CliError::MissingValue(arg))?;
                socket = Some(PathBuf::from(val));
            }
            "--secret-file" | "--token-file" => {
                let val = iter.next().ok_or_else(|| CliError::MissingValue(arg))?;
                secret_file = Some(PathBuf::from(val));
            }
            "--token" | "--secret" => return Err(CliError::SecretInArgv),
            other if other.starts_with("--token=") || other.starts_with("--secret=") => {
                return Err(CliError::SecretInArgv);
            }
            other if other.starts_with("--socket=") => {
                socket = Some(PathBuf::from(&other["--socket=".len()..]));
            }
            other if other.starts_with("--secret-file=") => {
                secret_file = Some(PathBuf::from(&other["--secret-file=".len()..]));
            }
            other if other.starts_with("--token-file=") => {
                secret_file = Some(PathBuf::from(&other["--token-file=".len()..]));
            }
            other if other.starts_with('-') => return Err(CliError::UnknownFlag(other.to_owned())),
            other => return Err(CliError::UnexpectedArg(other.to_owned())),
        }
    }

    Ok((socket, secret_file))
}

fn parse_hook<I, F>(iter: I, get_env: &mut F) -> Result<HookArgs, CliError>
where
    I: Iterator<Item = String>,
    F: FnMut(&str) -> Option<String>,
{
    let (socket, secret_file) = parse_common(iter)?;
    let socket = socket
        .or_else(|| {
            get_env(SOCKET_ENV)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
        .unwrap_or_else(|| PathBuf::from(DEFAULT_SOCKET));
    let secret_file = secret_file
        .or_else(|| {
            get_env(SECRET_FILE_ENV)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
        .ok_or(CliError::MissingSecretFile(SECRET_FILE_ENV))?;

    Ok(HookArgs {
        socket,
        secret_file,
    })
}

fn parse_relay<I, F>(iter: I, get_env: &mut F) -> Result<RelayArgs, CliError>
where
    I: Iterator<Item = String>,
    F: FnMut(&str) -> Option<String>,
{
    let (socket, secret_file) = parse_common(iter)?;
    let socket = socket
        .or_else(|| {
            get_env(RELAY_SOCKET_ENV)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
        .ok_or(CliError::MissingSocket(RELAY_SOCKET_ENV))?;
    let secret_file = secret_file
        .or_else(|| {
            get_env(RELAY_SECRET_FILE_ENV)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
        .ok_or(CliError::MissingSecretFile(RELAY_SECRET_FILE_ENV))?;

    Ok(RelayArgs {
        socket,
        secret_file,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vec_s(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn hook_defaults_to_cwd_socket_and_requires_secret_file() {
        assert_eq!(
            parse(vec_s(&["hook"]), |_| None),
            Err(CliError::MissingSecretFile(SECRET_FILE_ENV))
        );
        let cmd = parse(vec_s(&["hook", "--secret-file", "/tmp/k"]), |_| None).unwrap();
        assert_eq!(
            cmd,
            Command::Hook(HookArgs {
                socket: PathBuf::from("./hook.sock"),
                secret_file: PathBuf::from("/tmp/k"),
            })
        );
    }

    #[test]
    fn relay_requires_socket_and_secret_file() {
        assert_eq!(
            parse(vec_s(&["relay"]), |_| None),
            Err(CliError::MissingSocket(RELAY_SOCKET_ENV))
        );
        assert_eq!(
            parse(vec_s(&["relay", "--socket", "/tmp/s"]), |_| None),
            Err(CliError::MissingSecretFile(RELAY_SECRET_FILE_ENV))
        );
    }

    #[test]
    fn refuses_secret_in_argv() {
        assert_eq!(
            parse(vec_s(&["hook", "--token", "abc"]), |_| None),
            Err(CliError::SecretInArgv)
        );
        assert_eq!(
            parse(vec_s(&["hook", "--secret=abc"]), |_| None),
            Err(CliError::SecretInArgv)
        );
        assert_eq!(
            parse(vec_s(&["relay", "--token=abc"]), |_| None),
            Err(CliError::SecretInArgv)
        );
    }

    #[test]
    fn flags_override_env() {
        let cmd = parse(
            vec_s(&["hook", "--socket", "/a/b.sock", "--secret-file=/a/sec"]),
            |k| match k {
                SOCKET_ENV => Some("/env.sock".to_owned()),
                SECRET_FILE_ENV => Some("/env.sec".to_owned()),
                _ => None,
            },
        )
        .unwrap();
        assert_eq!(
            cmd,
            Command::Hook(HookArgs {
                socket: PathBuf::from("/a/b.sock"),
                secret_file: PathBuf::from("/a/sec"),
            })
        );
    }
}
