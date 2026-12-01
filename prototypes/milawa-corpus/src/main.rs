#![forbid(unsafe_code)]

#[path = "bin_support/bench.rs"]
mod bench;
#[path = "bin_support/directory.rs"]
mod directory;
#[path = "bin_support/pack.rs"]
mod pack;

use std::{error::Error, fs, path::PathBuf};

use covalence_cas_prolly::Map;
use covalence_cas_trait::Cas;
use covalence_lib_cid::{Bdasl, Cid};
use covalence_lib_cli::clap::{self, Parser, Subcommand};
use covalence_proto_milawa_corpus::e4_iface::CorpusReader;
use covalence_proto_milawa_corpus::{ingest_with_switches, verify_corpus};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

#[derive(Parser)]
#[command(about = "Store and verify a content-addressed Milawa corpus")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Ingest a UTF-8 export and print its root CID.
    Ingest {
        input: PathBuf,
        /// Directory of BLAKE3-named blocks.
        #[arg(long)]
        store: PathBuf,
        /// File of strictly increasing, zero-based epoch SWITCH ordinals.
        #[arg(long)]
        boundaries: Option<PathBuf>,
    },
    /// Verify the blocks reachable from a corpus root.
    Verify {
        root: Cid<Bdasl>,
        #[arg(long)]
        store: PathBuf,
    },
    /// Show declaration additions, changes and removals between levels.
    DiffLevels {
        root: Cid<Bdasl>,
        from: u32,
        to: u32,
        #[arg(long)]
        store: PathBuf,
    },
    /// Pack a Milawa source tree or exported level directories into Xorbs and CARv2.
    Pack {
        source: PathBuf,
        output: PathBuf,
        #[arg(long)]
        upstream_sha: String,
        /// Also write a self-contained bundle.car.
        #[arg(long)]
        bundle: bool,
    },
    /// Verify the CARv2 index, Xorb blocks, and exact source bytes.
    VerifyPack {
        source: PathBuf,
        output: PathBuf,
        #[arg(long)]
        upstream_sha: String,
        /// Verify bundle.car using its embedded packs.
        #[arg(long)]
        bundle: bool,
    },
    /// Verify the package and print a C3 R2 upload manifest as TSV.
    PublishDryRun {
        source: PathBuf,
        output: PathBuf,
        #[arg(long)]
        upstream_sha: String,
    },
    /// Benchmark the checked-in synthetic corpus.
    Bench,
}

fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Ingest {
            input,
            store,
            boundaries,
        } => {
            let export = fs::read_to_string(input)?;
            let ordinals = if let Some(path) = boundaries {
                fs::read_to_string(path)?
                    .split_whitespace()
                    .map(str::parse)
                    .collect::<std::result::Result<Vec<_>, _>>()?
            } else {
                Vec::new()
            };
            fs::create_dir_all(&store)?;
            let corpus = ingest_with_switches(
                directory::DirectoryCas(store).into_dyn(),
                &export,
                &ordinals,
            )?;
            println!("{}", corpus.root);
        }
        Command::Verify { root, store } => {
            let corpus = verify_corpus(directory::DirectoryCas(store).into_dyn(), root)?;
            println!(
                "{}: {} levels, {} events",
                corpus.root,
                corpus.levels.len(),
                corpus.event_count
            );
        }
        Command::DiffLevels {
            root,
            from,
            to,
            store,
        } => {
            let cas = directory::DirectoryCas(store).into_dyn();
            let a = cas.epoch(root, from)?.world;
            let b = cas.epoch(root, to)?.world;
            for change in
                Map::open(cas.clone(), a.declarations).diff_iter(&Map::open(cas, b.declarations))?
            {
                let change = change?;
                println!(
                    "{:?}\t{:?}\t{:?}",
                    std::str::from_utf8(&change.key)?,
                    change.old,
                    change.new
                );
            }
        }
        Command::Pack {
            source,
            output,
            upstream_sha,
            bundle,
        } => pack::pack(&source, &output, &upstream_sha, bundle)?,
        Command::VerifyPack {
            source,
            output,
            upstream_sha,
            bundle,
        } => pack::verify(&source, &output, &upstream_sha, bundle)?,
        Command::PublishDryRun {
            source,
            output,
            upstream_sha,
        } => pack::publish_dry_run(&source, &output, &upstream_sha)?,
        Command::Bench => bench::run()?,
    }
    Ok(())
}
