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
use covalence_proto_milawa_corpus::{ingest_stage_dir, ingest_with_switches, verify_corpus};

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
    /// Ingest the 13 canonical stage files of a Proofs/ directory in export order.
    ///
    /// The root equals `ingest` over the files' concatenation in the same order.
    IngestDir {
        /// Directory holding utilities.events through user.events.
        dir: PathBuf,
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
    /// Check a publish-dry-run TSV against the pack and print a JSON report.
    ///
    /// Checks every key, size and local digest, and that the TSV lists exactly
    /// manifest.car and its linked packs. With --online, also reads each key
    /// from the endpoint and checks the BLAKE3 digest of every object found.
    PublishVerify {
        /// Pack output directory.
        output: PathBuf,
        /// TSV written by publish-dry-run.
        tsv: PathBuf,
        /// Read every key from the endpoint with curl.
        #[arg(long)]
        online: bool,
        /// Base URL of the public CAS read endpoint.
        #[arg(long, default_value = pack::PUBLIC_ENDPOINT)]
        endpoint: String,
        /// Per-request timeout in seconds.
        #[arg(long, default_value_t = 30)]
        timeout: u64,
        /// Fail if any object is missing from the endpoint.
        #[arg(long, requires = "online")]
        require_published: bool,
    },
    /// Benchmark the checked-in synthetic corpus.
    Bench,
}

fn ordinals(boundaries: Option<PathBuf>) -> Result<Vec<usize>> {
    let Some(path) = boundaries else {
        return Ok(Vec::new());
    };
    Ok(fs::read_to_string(path)?
        .split_whitespace()
        .map(str::parse)
        .collect::<std::result::Result<Vec<_>, _>>()?)
}

fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Ingest {
            input,
            store,
            boundaries,
        } => {
            let export = fs::read_to_string(input)?;
            let ordinals = ordinals(boundaries)?;
            fs::create_dir_all(&store)?;
            let corpus = ingest_with_switches(
                directory::DirectoryCas(store).into_dyn(),
                &export,
                &ordinals,
            )?;
            println!("{}", corpus.root);
        }
        Command::IngestDir {
            dir,
            store,
            boundaries,
        } => {
            let ordinals = ordinals(boundaries)?;
            fs::create_dir_all(&store)?;
            let corpus =
                ingest_stage_dir(directory::DirectoryCas(store).into_dyn(), &dir, &ordinals)?;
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
        Command::PublishVerify {
            output,
            tsv,
            online,
            endpoint,
            timeout,
            require_published,
        } => pack::publish_verify(&pack::PublishVerify {
            output: &output,
            tsv: &tsv,
            endpoint: online.then_some(endpoint.as_str()),
            timeout,
            require_published,
        })?,
        Command::Bench => bench::run()?,
    }
    Ok(())
}
