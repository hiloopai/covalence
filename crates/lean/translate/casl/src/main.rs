//! `casl-lean`: parse CASL libraries, build the SQLite IR, and emit Lean development graphs.
//! Design: docs/HetsImport.md.

use covalence_lib_cli::clap;
use covalence_lib_error::miette;
use std::path::PathBuf;

use clap::{Parser, Subcommand};
use miette::{IntoDiagnostic, Result};

use covalence_lean_translate_casl::{coverage, db, emit, parser, printer, vendor};

#[derive(Parser)]
#[command(about = "Parse CASL (Hets-lib), build the SQLite IR, and emit Lean development graphs")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Parse one .casl file and print its AST as JSON.
    Parse { file: PathBuf },
    /// Parse, print and re-parse every .casl file under a directory; fail on any mismatch.
    Roundtrip { dir: PathBuf },
    /// Check vendor/hets-lib against its manifest.
    VendorCheck {
        #[arg(long, default_value = "vendor/hets-lib")]
        vendor: PathBuf,
    },
    /// Build the SQLite database from vendor/hets-lib. Refuses to overwrite.
    Db {
        out: PathBuf,
        #[arg(long, default_value = "vendor/hets-lib")]
        vendor: PathBuf,
    },
    /// Emit the Lean module of a vendored file (e.g. Basic/Algebra_I.casl) to stdout.
    Lean { db: PathBuf, path: String },
    /// Print the coverage table of CASL constructs.
    Coverage,
}

fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Parse { file } => {
            let src = std::fs::read_to_string(&file).into_diagnostic()?;
            let lib = parser::parse(&src)?;
            println!("{}", serde_json::to_string_pretty(&lib).into_diagnostic()?);
        }
        Command::Roundtrip { dir } => {
            for entry in std::fs::read_dir(&dir).into_diagnostic()? {
                let path = entry.into_diagnostic()?.path();
                if path.extension().is_some_and(|e| e == "casl") {
                    let src = std::fs::read_to_string(&path).into_diagnostic()?;
                    let lib = parser::parse(&src)?;
                    let again = parser::parse(&printer::print_library(&lib))?;
                    if lib != again {
                        miette::bail!("round trip failed for {}", path.display());
                    }
                }
            }
        }
        Command::VendorCheck { vendor } => {
            let m = vendor::check(&vendor)?;
            println!("{} files match {} @ {}", m.files.len(), m.source, m.commit);
        }
        Command::Db { out, vendor } => {
            if out.exists() {
                miette::bail!("{} exists; refusing to overwrite", out.display());
            }
            let conn = db::open(Some(&out))?;
            db::build(&conn, &vendor)?;
        }
        Command::Lean {
            db: path,
            path: file,
        } => {
            let conn = db::open(Some(&path))?;
            print!("{}", emit::emit_module(&conn, &file)?);
        }
        Command::Coverage => {
            for (construct, status, note) in coverage::COVERAGE {
                println!("{construct}\t{status:?}\t{note}");
            }
        }
    }
    Ok(())
}
