use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::Parser;
use smb_server::{Access, LocalFsBackend, Share, SmbServer};

#[derive(Parser)]
#[command(version, about = "Serve one directory to one VM over SMB")]
struct Cli {
	#[arg(long)]
	dir: PathBuf,
	#[arg(long, default_value = "127.0.0.1:8446")]
	listen: SocketAddr,
	#[arg(long, default_value = "ws")]
	share: String,
	#[arg(long)]
	user: String,
	#[arg(long)]
	leases: bool,
}

fn secret(value: Result<String, std::env::VarError>) -> Result<String> {
	let secret = value.context("reading SBX_SHARE_SECRET")?;
	if secret.is_empty() {
		bail!("SBX_SHARE_SECRET is empty");
	}
	Ok(secret)
}

#[tokio::main]
async fn main() -> Result<()> {
	tracing_subscriber::fmt()
		.with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
		.with_writer(std::io::stderr)
		.init();
	let cli = Cli::parse();
	let secret = secret(std::env::var("SBX_SHARE_SECRET"))?;
	let backend = LocalFsBackend::new(&cli.dir)?.watch_host_changes(true).case_insensitive();
	let share = Share::new(cli.share, backend)
		.user(cli.user.clone(), Access::ReadWrite)
		.leases(cli.leases)
		.change_notify(true);
	let server = SmbServer::builder()
		.listen(cli.listen)
		.user(cli.user, secret)
		.require_signing(true)
		.logon_throttle(0, Duration::ZERO)
		.share(share)
		.build()?;
	server.bind().await?;
	eprintln!("serving {} on {}", cli.dir.display(), cli.listen);
	tokio::select! {
		served = server.serve() => served?,
		_ = tokio::signal::ctrl_c() => {}
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;
	use clap::CommandFactory;

	#[test]
	fn no_argument_takes_the_secret() {
		assert!(Cli::command().get_arguments().all(|a| !a.get_id().as_str().contains("secret")));
		let args = ["sbx-share", "--dir", "/srv", "--user", "u", "--secret", "s3cret"];
		assert!(Cli::try_parse_from(args).is_err());
		assert!(Cli::try_parse_from(&args[..5]).is_ok());
	}

	#[test]
	fn the_secret_comes_from_the_environment_and_is_not_empty() {
		assert_eq!(secret(Ok("s3cret".to_owned())).unwrap(), "s3cret");
		assert!(secret(Ok(String::new())).is_err());
		assert!(secret(Err(std::env::VarError::NotPresent)).is_err());
	}
}
