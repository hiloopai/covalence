//! The `cov` and `cog` command lines.
//!
//! `cog` is short for `cov git`: both parse the same `git` subcommands.
//!
//! ```
//! use covalence_app_cli::{Cog, Cov};
//! use covalence_lib_cli::clap::{Parser, error::ErrorKind};
//!
//! let Err(version) = Cog::try_parse_from(["cog", "--version"]) else { panic!() };
//! assert_eq!(version.kind(), ErrorKind::DisplayVersion);
//! assert_eq!(version.to_string(), concat!("cog ", env!("CARGO_PKG_VERSION"), "\n"));
//! let Err(git) = Cov::try_parse_from(["cov", "git"]) else { panic!() };
//! assert_eq!(git.kind(), ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand);
//! ```

#![deny(missing_docs)]

use covalence_lib_cli::clap::{self, Args, Parser, Subcommand};

use std::io::{self, Write};

use covalence_cas_profile::Store;
use covalence_lib_cid::Cid;
use covalence_lib_error::miette::{IntoDiagnostic, Result, miette};

#[cfg(unix)]
mod tree;

/// What `cov git --help` and `cog --help` say.
const GIT_ABOUT: &str = "Version control (`cog` is short for `cov git`)";

/// The `cov` command line.
// An explicit `about` keeps these doc comments out of `--help`.
#[derive(Parser)]
#[command(name = "cov", version, propagate_version = true, about = None)]
pub struct Cov {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    Git(Git),
    Cas(Cas),
    #[cfg(unix)]
    Tree(tree::Tree),
}

/// The `cog` command line: `cov git` under a shorter name.
#[derive(Parser)]
#[command(name = "cog", version, about = GIT_ABOUT)]
pub struct Cog {
    #[command(flatten)]
    git: Git,
}

#[derive(Args)]
#[command(about = GIT_ABOUT)]
struct Git {
    #[command(subcommand)]
    command: GitCommand,
}

#[derive(Subcommand)]
enum GitCommand {}

#[derive(Args)]
#[command(about = "Open named content-addressed stores")]
struct Cas {
    #[command(subcommand)]
    command: CasCommand,
}

#[derive(Subcommand)]
enum CasCommand {
    /// Create an S3 store ID or print the existing ID.
    Init {
        /// S3 location (`s3://bucket/prefix/`).
        location: String,
        /// Enrolled HTTPS origin of the S3 authority.
        #[arg(long)]
        endpoint: String,
        /// PEM CA certificate to trust for a private S3 authority.
        #[arg(long)]
        ca_certificate: Option<std::path::PathBuf>,
        /// AWS profile for the signing region and credentials.
        #[arg(long)]
        aws_profile: Option<String>,
    },
    /// Check a configured store's ID and print it.
    Open {
        /// Name or hexadecimal ID from the Covalence config.
        store: String,
    },
    /// Read and verify a BLAKE3 CID from a configured store.
    Get {
        /// Name or hexadecimal ID from the Covalence config.
        store: String,
        /// CID of the requested block.
        cid: Cid,
    },
}

impl Cov {
    /// Execute the requested command.
    pub fn run(self) -> Result<()> {
        let cas = match self.command {
            Command::Cas(cas) => cas,
            Command::Git(Git { command }) => match command {},
            #[cfg(unix)]
            Command::Tree(tree) => return tree.run(),
        };
        match cas.command {
            CasCommand::Init {
                location,
                endpoint,
                ca_certificate,
                aws_profile,
            } => println!(
                "{}",
                covalence_cas_profile::init(
                    &location,
                    &endpoint,
                    ca_certificate.as_deref(),
                    aws_profile,
                )
                .into_diagnostic()?
            ),
            CasCommand::Open { store } => {
                println!("{}", Store::open(&store).into_diagnostic()?.id())
            }
            CasCommand::Get { store, cid } => {
                let digest = cid
                    .raw_blake3()
                    .ok_or_else(|| miette!("expected a BLAKE3 CID"))?;
                let bytes = Store::open(&store)
                    .into_diagnostic()?
                    .get(digest.digest())
                    .into_diagnostic()?
                    .ok_or_else(|| miette!("missing block {cid}"))?;
                io::stdout().write_all(&bytes).into_diagnostic()?;
            }
        }
        Ok(())
    }
}
