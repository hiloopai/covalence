use std::path::{Path, PathBuf};

use covalence_cas_vfs::host::{self, Kind, Require, Source};
use covalence_lib_cli::clap::{self, Args, Subcommand};
use covalence_lib_error::miette::{IntoDiagnostic, Result, miette};

#[derive(Args)]
#[command(about = "Hash and copy local filesystem trees")]
pub(super) struct Tree {
    #[command(subcommand)]
    command: Action,
}

#[derive(Args)]
struct Capture {
    /// Reject a source that cannot supply a point-in-time cut.
    #[arg(long)]
    point_in_time: bool,
    /// Assert that the entire source stays unchanged for the capture.
    #[arg(long)]
    quiescent: bool,
}

impl Capture {
    fn require(&self) -> Require {
        if self.point_in_time {
            Require::PointInTime
        } else {
            Require::Scan
        }
    }
}

#[derive(Subcommand)]
enum Action {
    /// Hash a directory or regular file without opening a destination store.
    Hash {
        path: PathBuf,
        /// Name the layout manifest of a multi-chunk file instead of its bytes.
        #[arg(long)]
        layout: bool,
        #[command(flatten)]
        capture: Capture,
    },
    /// Copy and verify missing blocks in a local SQLite store.
    Copy {
        path: PathBuf,
        /// The destination, in sqlite:/path/to/store.db form.
        #[arg(long)]
        to: String,
        /// The stable ID to reuse if the reply is lost.
        #[arg(long)]
        request_id: String,
        #[command(flatten)]
        capture: Capture,
    },
}

impl Tree {
    pub(super) fn run(self) -> Result<()> {
        match self.command {
            Action::Hash {
                path,
                layout,
                capture,
            } => {
                let result = host::hash(&path, capture.require(), capture.quiescent, layout)
                    .into_diagnostic()?;
                let kind = match result.kind {
                    Kind::TreeRoot => "root",
                    Kind::FileBytes => "file-bytes",
                    Kind::LayoutManifest => "layout-manifest",
                };
                println!(
                    "{kind}: {}\nconsistency: {}\nwrites: 0 blocks, 0 bytes",
                    result.cid, result.consistency
                );
            }
            Action::Copy {
                path,
                to,
                request_id,
                capture,
            } => {
                let path_to = to
                    .strip_prefix("sqlite:")
                    .filter(|p| !p.is_empty())
                    .ok_or_else(|| {
                        miette!("expected a local sqlite:/path/to/store.db destination")
                    })?;
                let result = host::copy_to(
                    Path::new(path_to),
                    Source::Host(&path),
                    &request_id,
                    capture.require(),
                    capture.quiescent,
                )
                .into_diagnostic()?;
                println!(
                    "root: {}\nconsistency: {}\noriginal copy payload: {} blocks, {} bytes\ndurability: local-sqlite-wal-full",
                    result.root, result.consistency, result.copied.blocks, result.copied.bytes
                );
            }
        }
        Ok(())
    }
}
