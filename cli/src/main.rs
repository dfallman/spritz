use clap::Parser;
use std::path::PathBuf;
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(name = "spritz")]
#[command(version)]
#[command(about = "Nano DLNA media server — run in any folder to share it on the network")]
struct Cli {
	/// Folders to serve (defaults to current directory)
	#[arg(value_name = "FOLDER")]
	folders: Vec<PathBuf>,

	/// Port to listen on
	#[arg(short, long, default_value_t = 8080)]
	port: u16,

	/// Address to bind (a specific interface IP on multi-homed hosts)
	#[arg(long, default_value = "0.0.0.0")]
	bind: std::net::IpAddr,

	/// Friendly name shown to DLNA clients
	#[arg(short, long, default_value = "Spritz Media Server")]
	name: String,

	/// Also answer devices outside the local network. There is no password:
	/// anyone who can reach this computer can browse and stream the folders.
	#[arg(long)]
	allow_remote: bool,

	/// Watch the folders and update the library when files change, without
	/// interrupting playback
	#[arg(long)]
	watch: bool,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
	tracing_subscriber::fmt()
		.without_time()
		.with_target(false)
		.with_env_filter(
			EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
		)
		.init();

	let cli = Cli::parse();

	let folders = if cli.folders.is_empty() {
		vec![std::env::current_dir()?]
	} else {
		cli.folders
	};

	for folder in &folders {
		if !folder.is_dir() {
			anyhow::bail!("{} is not a directory", folder.display());
		}
	}

	let options = api::ServeOptions {
		port: cli.port,
		bind: cli.bind,
		name: cli.name,
		folders,
		allow_remote: cli.allow_remote,
		watch: cli.watch,
	};
	if let Err(e) = api::start_server(options).await {
		tracing::error!("Server error: {e}");
		std::process::exit(1);
	}

	Ok(())
}
