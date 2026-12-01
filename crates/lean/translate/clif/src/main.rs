#![allow(dead_code)]
//! CLIF → Lean translator for COLORE: pinned raw `.clif` files (vendored under
//! `vendor/colore/`) → JSON ASTs → one SQLite database → generated Lean, deep (terms of
//! `Silmaril.Logic.CommonLogic`) and shallow (one `structure` per module).
//!
//! The parser and emitters are untrusted: the Lean kernel checks the generated terms and the
//! correspondence proofs, nothing else. Design: docs/CommonLogic.md.

use covalence_lib_cli::clap;
use covalence_lib_error::miette;
// Some parser/printer/symbol helpers are API used only by the integration tests.

mod ast;
mod coverage;
mod db;
mod emit;
mod iri;
mod lexer;
mod licence;
mod parser;
mod printer;
mod vendor;

use std::path::{Path, PathBuf};

use clap::{Parser, Subcommand, ValueEnum};
use miette::Result;

#[derive(Parser)]
#[command(about = "Parse CLIF, build the COLORE database, and emit Lean")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Clone, Copy, ValueEnum)]
enum Emitter {
    Deep,
    Shallow,
    /// Correspondence proofs between the deep and shallow modules (both must be emitted).
    Correspond,
}

#[derive(Subcommand)]
enum Command {
    /// Parse one .clif file and print its AST as JSON.
    Parse { file: PathBuf },
    /// Parse, print and re-parse every .clif file under a directory; fail on any mismatch.
    Roundtrip { dir: PathBuf },
    /// Classify a COLORE checkout at the pinned commit and vendor its CC BY-SA 4.0 files.
    Vendor {
        /// A checkout of <https://github.com/gruninger/colore> at the pinned commit.
        checkout: PathBuf,
        /// Destination (default: vendor/colore).
        #[arg(long)]
        dest: Option<PathBuf>,
    },
    /// Check vendor/colore against its manifest.
    VendorCheck,
    /// Build the SQLite database from vendor/colore. Refuses to overwrite.
    Db { out: PathBuf },
    /// Emit Lean modules from the database into Silmaril/Ontology/Colore/Generated/.
    Lean {
        db: PathBuf,
        #[arg(value_enum)]
        emitter: Emitter,
        /// Restrict to these families (default: all).
        #[arg(long)]
        family: Vec<String>,
    },
    /// Record per-module build results (a plean.sh log) in the database.
    Status { db: PathBuf, log: PathBuf },
    /// Write the coverage report (docs/CommonLogicCoverage.md) from the database.
    Coverage { db: PathBuf },
}

/// The repository root (two levels above this crate).
fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("repository root")
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let root = root();
    match cli.command {
        Command::Parse { file } => {
            let src = std::fs::read_to_string(&file)
                .map_err(|e| miette::miette!("read {}: {e}", file.display()))?;
            let doc = parser::parse_document(&db::colore_relative(&file), &src)
                .map_err(|e| miette::miette!("{}: {e}", file.display()))?;
            println!(
                "{}",
                serde_json::to_string_pretty(&doc).expect("serialize AST")
            );
            Ok(())
        }
        Command::Roundtrip { dir } => roundtrip(&dir),
        Command::Vendor { checkout, dest } => {
            let dest = dest.unwrap_or_else(|| root.join("vendor/colore"));
            let manifest = vendor::build_manifest(&checkout, &vendor::today_utc())?;
            vendor::vendor(&checkout, &dest, &manifest)
        }
        Command::VendorCheck => vendor::check(&root.join("vendor/colore")),
        Command::Db { out } => {
            if out.exists() {
                return Err(miette::miette!(
                    "{} exists; refusing to overwrite",
                    out.display()
                ));
            }
            // `CLIF_LEAN_VENDOR` overrides the vendor directory (development only).
            let vendor = std::env::var_os("CLIF_LEAN_VENDOR")
                .map_or_else(|| root.join("vendor/colore"), PathBuf::from);
            let conn = db::open(Some(&out))?;
            let s = db::build(&conn, &vendor)?;
            eprintln!(
                "{} files ({} vendored): {} ok, {} recovered, {} failed; \
                 {} round-trip mismatches; {} relation rows",
                s.files,
                s.vendored,
                s.ok,
                s.recovered,
                s.failed,
                s.roundtrip_mismatches,
                s.relations
            );
            Ok(())
        }
        Command::Lean {
            db,
            emitter,
            family,
        } => {
            use std::collections::BTreeMap;
            let conn = db::open(Some(&db))?;
            let mut docs = BTreeMap::new();
            for path in db::parsed_paths(&conn)? {
                let doc = db::load_document(&conn, &path)?;
                let prov = emit::Provenance {
                    path: path.clone(),
                    sha256: doc.sha256.clone(),
                    commit: vendor::COLORE_COMMIT.into(),
                    attribution: licence::attribution(doc.header.as_deref().unwrap_or("")),
                    dropped: doc.dropped_items(),
                    partial_imports: Vec::new(),
                };
                docs.insert(path, (doc, prov));
            }
            // Partial files in each import closure (the header and docstring name them).
            let graph = emit::shallow::import_graph(&docs);
            let partial: std::collections::BTreeSet<String> = docs
                .iter()
                .filter(|(_, (_, p))| !p.dropped.is_empty())
                .map(|(k, _)| k.clone())
                .collect();
            for (p, (_, prov)) in docs.iter_mut() {
                let reach = emit::shallow::closure_of(&graph, &|q| q == p);
                prov.partial_imports = reach
                    .into_iter()
                    .filter(|q| q != p && partial.contains(q))
                    .collect();
            }
            let selected = |p: &str| {
                family.is_empty() || iri::family(p).is_some_and(|f| family.iter().any(|g| g == f))
            };
            let (name, outcomes) = match emitter {
                Emitter::Deep => ("deep", emit::deep::emit_all(&docs, &selected)),
                Emitter::Shallow => ("shallow", emit::shallow::emit_all(&docs, &selected)),
                Emitter::Correspond => ("correspond", emit::correspond::emit_all(&docs, &selected)),
            };
            let (mut ok, mut bad) = (0, 0);
            for o in &outcomes {
                let (status, reason) = match &o.result {
                    Ok(f) => {
                        let dest = root.join(&f.path);
                        std::fs::create_dir_all(dest.parent().expect("parent"))
                            .map_err(|e| miette::miette!("{}: {e}", dest.display()))?;
                        std::fs::write(&dest, &f.contents)
                            .map_err(|e| miette::miette!("{}: {e}", dest.display()))?;
                        ok += 1;
                        ("emitted", None)
                    }
                    Err(e) => {
                        bad += 1;
                        ("unsupported", Some(emit::shallow::reason(e)))
                    }
                };
                let prov = &docs[&o.path].1;
                let partial = partial_description(prov);
                conn.execute(
                    "INSERT OR REPLACE INTO emission \
                     (path, emitter, module, status, reason, dropped, partial) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    rusqlite::params![
                        o.path,
                        name,
                        o.module.clone().unwrap_or_default(),
                        status,
                        reason,
                        prov.dropped.len() as i64,
                        partial
                    ],
                )
                .map_err(|e| miette::miette!("emission row for {}: {e}", o.path))?;
            }
            eprintln!("{name}: {ok} emitted, {bad} unsupported");
            if matches!(emitter, Emitter::Correspond) {
                // The handwritten proofs of COLORE's declared relations live in the main
                // library (`Silmaril/Ontology/Colore/Relations/`), not in this umbrella.
                let mut modules: Vec<&str> = outcomes
                    .iter()
                    .filter_map(|o| o.result.as_ref().ok().map(|f| f.module.as_str()))
                    .collect();
                modules.sort_unstable();
                let dest = root.join(emit::mangle::module_path(&format!(
                    "{}.Correspondence",
                    emit::mangle::LIB_ROOT
                )));
                std::fs::write(&dest, emit::correspond::umbrella(&modules))
                    .map_err(|e| miette::miette!("{}: {e}", dest.display()))?;
            }
            Ok(())
        }
        Command::Status { db, log } => {
            let conn = db::open(Some(&db))?;
            let text = std::fs::read_to_string(&log)
                .map_err(|e| miette::miette!("{}: {e}", log.display()))?;
            let imports_of = |m: &str| {
                std::fs::read_to_string(root.join(emit::mangle::module_path(m)))
                    .map(|c| emit::shallow::lean_imports(&c))
                    .unwrap_or_default()
            };
            let results = emit::shallow::build_status(&text, &imports_of);
            let mut n = 0;
            for (module, r) in &results {
                let (status, reason) = match r {
                    Ok(()) => ("builds", None),
                    Err(e) => ("fails", Some(e.as_str())),
                };
                n += conn
                    .execute(
                        "UPDATE emission SET status = ?1, reason = ?2 \
                         WHERE module = ?3 AND status IN ('emitted', 'builds', 'fails')",
                        rusqlite::params![status, reason, module],
                    )
                    .map_err(|e| miette::miette!("status of {module}: {e}"))?;
            }
            eprintln!(
                "{} modules in the log, {n} emission rows updated",
                results.len()
            );
            Ok(())
        }
        Command::Coverage { db } => {
            let conn = db::open(Some(&db))?;
            let report = coverage::report(&conn)?;
            let out = root.join("docs/CommonLogicCoverage.md");
            std::fs::write(&out, report)
                .map_err(|e| miette::miette!("write {}: {e}", out.display()))?;
            eprintln!("wrote {}", out.display());
            Ok(())
        }
    }
}

/// What a module's translation lacks (the `emission.partial` column), or `None` when it is
/// complete: the lines of the items the parser dropped, then the partial files it imports.
fn partial_description(p: &emit::Provenance) -> Option<String> {
    let mut parts = Vec::new();
    if !p.dropped.is_empty() {
        let lines: Vec<String> = p.dropped.iter().map(|d| d.line.to_string()).collect();
        parts.push(format!(
            "{} item{} dropped (line{} {})",
            p.dropped.len(),
            if p.dropped.len() == 1 { "" } else { "s" },
            if lines.len() == 1 { "" } else { "s" },
            lines.join(", ")
        ));
    }
    if !p.partial_imports.is_empty() {
        parts.push(format!("imports partial {}", p.partial_imports.join(", ")));
    }
    (!parts.is_empty()).then(|| parts.join("; "))
}

/// Parse, print and re-parse every `.clif` file under `dir` (lane b).
fn roundtrip(dir: &Path) -> Result<()> {
    let files = db::clif_files(dir)?;
    let (mut ok, mut recovered, mut failed, mut mismatched) = (0, 0, 0, 0);
    for f in &files {
        let src = std::fs::read(f).map_err(|e| miette::miette!("read {}: {e}", f.display()))?;
        let src = String::from_utf8_lossy(&src);
        match parser::parse_document(&db::colore_relative(f), &src) {
            Err(e) => {
                failed += 1;
                println!("FAIL {}: {e}", f.display());
            }
            Ok(doc) => {
                if doc.diagnostics.is_empty() {
                    ok += 1;
                } else {
                    recovered += 1;
                }
                match printer::roundtrips(&doc) {
                    Ok(true) => {}
                    Ok(false) => {
                        mismatched += 1;
                        println!("MISMATCH {}", f.display());
                    }
                    Err(e) => {
                        mismatched += 1;
                        println!("MISMATCH {}: reprint does not parse: {e}", f.display());
                    }
                }
            }
        }
    }
    println!(
        "{} files: {ok} ok, {recovered} recovered, {failed} failed; {mismatched} round-trip mismatches",
        files.len()
    );
    if failed + mismatched > 0 {
        return Err(miette::miette!(
            "{} files failed to parse or round-trip",
            failed + mismatched
        ));
    }
    Ok(())
}
