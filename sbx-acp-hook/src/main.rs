use std::process::ExitCode;

use sbx_acp_hook::auth::ClientAuth;
use sbx_acp_hook::cli::{self, Command};
use sbx_acp_hook::hook::run_hook;
use sbx_acp_hook::relay::run_relay;

fn main() -> ExitCode {
    let command = match cli::parse(std::env::args().skip(1), |k| std::env::var(k).ok()) {
        Ok(cmd) => cmd,
        Err(e) => {
            eprintln!("sbx-acp-hook: {e}");
            return ExitCode::from(2);
        }
    };

    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("sbx-acp-hook: runtime error: {e}");
            return ExitCode::FAILURE;
        }
    };

    let code = match command {
        Command::Hook(args) => match ClientAuth::from_key_file(&args.secret_file) {
            Ok(auth) => match rt.block_on(run_hook(
                &args.socket,
                &auth,
                tokio::io::stdin(),
                tokio::io::stdout(),
            )) {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("sbx-acp-hook: {e}");
                    ExitCode::FAILURE
                }
            },
            Err(e) => {
                eprintln!("sbx-acp-hook: {e}");
                ExitCode::FAILURE
            }
        },
        Command::Relay(args) => match ClientAuth::from_key_file(&args.secret_file) {
            Ok(auth) => match rt.block_on(run_relay(
                &args.socket,
                &auth,
                tokio::io::stdin(),
                tokio::io::stdout(),
            )) {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("sbx-acp-hook: {e}");
                    ExitCode::FAILURE
                }
            },
            Err(e) => {
                eprintln!("sbx-acp-hook: {e}");
                ExitCode::FAILURE
            }
        },
    };

    rt.shutdown_background();
    code
}
