use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::Result;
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
	#[arg(long, env = "SBX_SHARE_SECRET", hide_env_values = true)]
	secret: String,
	#[arg(long)]
	leases: bool,
}

#[tokio::main]
async fn main() -> Result<()> {
	tracing_subscriber::fmt()
		.with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
		.with_writer(std::io::stderr)
		.init();
	let cli = Cli::parse();
	let backend = LocalFsBackend::new(&cli.dir)?.watch_host_changes(true).case_insensitive();
	let share = Share::new(cli.share, backend)
		.user(cli.user.clone(), Access::ReadWrite)
		.leases(cli.leases)
		.change_notify(true);
	let server = SmbServer::builder()
		.listen(cli.listen)
		.user(cli.user, cli.secret)
		.require_signing(true)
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
