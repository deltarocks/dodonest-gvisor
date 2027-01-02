mod end;
mod run;
mod tree;

use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt as _;
use std::process::ExitCode;

const USAGE: &str = "usage: sbx-keep run -- COMMAND...
       sbx-keep end VARIABLE=VALUE
       sbx-keep end VARIABLE=PREFIX* [--except VARIABLE=PREFIX*]";

fn main() -> ExitCode {
    let args: Vec<Vec<u8>> = std::env::args_os()
        .skip(1)
        .map(OsString::into_vec)
        .collect();
    let args: Vec<&[u8]> = args.iter().map(Vec::as_slice).collect();
    let result = match args.as_slice() {
        [b"run", b"--", command @ ..] if !command.is_empty() => run::run(command),
        [b"end", tag] => end::end(tag, None),
        [b"end", tag, b"--except", except] => end::end(tag, Some(except)),
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(code) => code,
        Err(e) => {
            eprintln!("sbx-keep: {e}");
            ExitCode::from(125)
        }
    }
}
