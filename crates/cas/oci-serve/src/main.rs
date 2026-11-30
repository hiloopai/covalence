use std::{net::SocketAddr, path::PathBuf, sync::Arc};

use covalence_cas_oci_serve::{Auth, Basic, RegistryServer, TokenIssuer};
use covalence_lib_cli::clap::{self, Parser};
use covalence_lib_error::BoxError;
use covalence_lib_sqlite::{Connection, rusqlite::OpenFlags};

#[derive(Parser)]
#[command(about = "Serve a private CAS-backed OCI registry")]
struct Args {
    #[arg(long, default_value = "127.0.0.1:5000")]
    bind: SocketAddr,
    #[arg(long, conflicts_with = "memory")]
    cas: Option<PathBuf>,
    #[arg(long)]
    memory: bool,
    #[arg(long)]
    basic_user: Option<String>,
    #[arg(long)]
    realm: Option<String>,
    #[arg(long, default_value = "covalence")]
    service: String,
    #[arg(long = "grant")]
    grants: Vec<String>,
    /// Admit a local verified import as REPOSITORY@DIGEST before serving.
    #[arg(long, conflicts_with = "memory")]
    admit: Vec<String>,
}

#[tokio::main]
async fn main() -> Result<(), BoxError> {
    let args = Args::parse();
    let login = args
        .basic_user
        .as_ref()
        .map(|user| {
            std::env::var("COVALENCE_REGISTRY_PASSWORD").map(|password| Basic::new(user, &password))
        })
        .transpose()?;
    let auth = match (args.realm, login) {
        (Some(realm), login) => {
            let key = std::env::var("COVALENCE_REGISTRY_TOKEN_KEY")?;
            let mut issuer = TokenIssuer::new(key.as_bytes(), &realm, &args.service)?;
            if let Some(login) = login {
                issuer = issuer.with_login(login, args.grants)?;
            }
            Auth::Bearer(issuer)
        }
        (None, Some(login)) => Auth::Basic(login),
        (None, None) => Auth::Anonymous,
    };
    let dir = args.cas.unwrap_or_else(|| PathBuf::from("registry"));
    let registry = if args.memory {
        RegistryServer::memory(auth)?
    } else {
        RegistryServer::open(&dir, auth)?
    };
    if !args.admit.is_empty() {
        let catalog =
            Connection::open_with_flags(dir.join("images.db"), OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let root: String =
            catalog.query_row("SELECT root FROM rosetta WHERE id=0", [], |row| row.get(0))?;
        let root = root.parse()?;
        for import in &args.admit {
            let (repo, digest) = import.split_once('@').ok_or("expected REPOSITORY@DIGEST")?;
            registry.admit_imported(&repo.parse()?, &digest.parse()?, root)?;
        }
    }
    let listener = tokio::net::TcpListener::bind(args.bind).await?;
    eprintln!("Listening on {}", listener.local_addr()?);
    Arc::new(registry).serve(listener).await?;
    Ok(())
}
