use std::{ffi::OsString, fs::File, io::Write, path::PathBuf, process::ExitCode};

use clap::Parser;
use sbx_trace::Recorder;

/// Run a command and record which files it read, looked for, listed, made, wrote and removed
#[derive(Parser)]
#[command(version)]
struct Args {
	/// Where the trace is written, as the Trace of schema/trace.pds; it is emptied and kept open
	/// while the command runs, and stays empty when there is no trace
	#[arg(long)]
	out: PathBuf,
	/// A folder whose files are left out, unless they are links to somewhere else
	#[arg(long)]
	skip: Vec<PathBuf>,
	#[arg(last = true, required = true)]
	command: Vec<OsString>,
}

#[cfg(unix)]
fn main() -> ExitCode {
	use std::os::unix::ffi::OsStringExt;

	let args = Args::parse();
	let mut out = match File::create(&args.out) {
		Ok(out) => out,
		Err(e) => {
			eprintln!("sbx-trace: {}: {e}", args.out.display());
			return ExitCode::from(125);
		}
	};
	let mut recorder = Recorder::new(
		args.skip
			.into_iter()
			.map(|dir| dir.into_os_string().into_vec()),
	);
	let command = args.command.into_iter().map(OsString::into_vec).collect();
	let (code, followed) = match sbx_trace::run(command, &mut recorder) {
		Ok(ended) => ended,
		Err(e) => {
			eprintln!("sbx-trace: {e}");
			return ExitCode::from(125);
		}
	};
	let written = followed.and_then(|()| recorder.encode()).and_then(|trace| {
		out.write_all(&trace)
			.map_err(|e| sbx_trace::Error::System("writing the trace", e))
	});
	if let Err(e) = written {
		eprintln!("sbx-trace: no trace: {e}");
	}
	ExitCode::from(code)
}
