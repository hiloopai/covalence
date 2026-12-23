//! Serve one operator-selected backend.

use std::{fs, net::SocketAddr, path::PathBuf};

use covalence_app_relay::{
    Limits,
    host::{Tunnel, router},
};
use covalence_lib_cli::clap::{self, Parser, Subcommand};
use covalence_lib_error::BoxError;

/// Relay a single agent behind a trusted TLS ingress.
#[derive(Parser)]
struct Args {
    /// Address to bind. Use a private interface behind a TLS ingress.
    #[arg(long, default_value = "127.0.0.1:8080")]
    bind: SocketAddr,
    /// Private file holding the incoming bearer token.
    #[arg(long)]
    token_file: PathBuf,
    #[command(subcommand)]
    backend: Mode,
}

#[derive(Subcommand)]
enum Mode {
    /// Run a command with a clean environment inside the guest.
    #[cfg(unix)]
    Exec {
        /// Program and arguments, without shell expansion.
        #[arg(required = true, trailing_var_arg = true)]
        argv: Vec<String>,
    },
    /// Connect to a second relay through a provider's encrypted port.
    Tunnel {
        /// Upstream WebSocket URL, including /agent.
        url: String,
        /// Private file holding the separate upstream bearer token.
        #[arg(long)]
        upstream_token_file: PathBuf,
    },
}

#[tokio::main]
async fn main() -> Result<(), BoxError> {
    let args = Args::parse();
    let token = fs::read_to_string(args.token_file)?;
    let limits = Limits::default();
    let app = match args.backend {
        #[cfg(unix)]
        Mode::Exec { argv } => {
            use covalence_lib_process::{Argv, Command};
            router(Command::new(Argv::new(argv)?), &token, limits)?
        }
        Mode::Tunnel {
            url,
            upstream_token_file,
        } => router(
            Tunnel::new(&url, &fs::read_to_string(upstream_token_file)?)?,
            &token,
            limits,
        )?,
    };
    axum::serve(tokio::net::TcpListener::bind(args.bind).await?, app).await?;
    Ok(())
}
