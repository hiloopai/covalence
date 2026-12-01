//! `lean-graph`: declaration- and module-level dependency graphs of Lean 4
//! developments, read from `.olean` files. See `tools/lean-graph/README.md`.

use covalence_lib_cli::clap::{self, Parser, Subcommand};
use lean_graph_analyze::format_value;
use lean_graph_model::{
    filter::Config,
    trust::Profile,
    view::{ConeMode, Fold},
};
use lean_graph_session::{Res, Session, load_config, load_profile, parse_params};
use lean_graph_store::{
    Db,
    cache::{self, DirBlobs},
    pipeline, project,
    scan::Root,
    source::{FACTS_SCHEMA, FactsFile, JsonSource, OleanSource, PackagedFacts, Source},
};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    process::ExitCode,
    time::Instant,
};

#[derive(Parser)]
#[command(
    name = "lean-graph",
    version,
    about = "Dependency graphs of Lean 4 developments, from .olean files"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(clap::Args, Clone)]
struct DbArg {
    /// The SQLite database
    #[arg(long, default_value = ".lean-graph/graph.sqlite")]
    db: PathBuf,
}

#[derive(clap::Args, Clone, Default)]
struct FilterArgs {
    /// Filter configuration (TOML, or JSON if the name ends in .json)
    #[arg(long)]
    filter: Option<PathBuf>,
    /// Override one filter key, as a TOML line: --set 'namespaces=["Silmaril.Compile"]'
    #[arg(long = "set", value_name = "KEY=VALUE")]
    set: Vec<String>,
}

#[derive(clap::Args, Clone, Default)]
struct TrustArgs {
    /// Trust declarations matching this pattern: cones reach them but do not
    /// enter them (repeatable; `Mathlib.**`, `Real`, `package:lean4`, …)
    #[arg(long = "trust", value_name = "PATTERN")]
    trust: Vec<String>,
    /// A trust profile (TOML: `trust = [...]`, `[libraries]`)
    #[arg(long)]
    trust_profile: Option<PathBuf>,
}

impl TrustArgs {
    fn profile(&self) -> Res<Profile> {
        load_profile(self.trust_profile.as_deref(), &self.trust)
    }
}

#[derive(clap::Args, Clone)]
struct SourceArgs {
    /// A Lean project (a Lake package checkout) to read
    #[arg(long, value_name = "DIR")]
    project: Option<PathBuf>,
    /// With --project: the commit to read, in a worktree of its own
    #[arg(long, value_name = "REV", requires = "project")]
    rev: Option<String>,
    /// With --rev: where worktrees go (default: CACHE/worktrees)
    #[arg(long)]
    worktrees: Option<PathBuf>,
    /// With --project: build the .olean files even in a checkout lean-graph
    /// does not own (`lake exe cache get` for Mathlib users, then `lake build`)
    #[arg(long, conflicts_with = "no_build")]
    build: bool,
    /// With --project: never build, read the .olean files that exist
    #[arg(long)]
    no_build: bool,
    /// A search-path directory, optionally named: [package=]DIR (repeatable)
    #[arg(long = "root", value_name = "[PKG=]DIR")]
    roots: Vec<String>,
    /// Add every entry of a LEAN_PATH-style list as a root
    #[arg(long)]
    lean_path: Option<String>,
    /// Also read the toolchain's own modules (Init, Std, Lean, Lake)
    #[arg(long)]
    with_core: bool,
    /// The toolchain's `lean` (for --with-core); default: the elan toolchain v4.35.0-rc4
    #[arg(long)]
    lean: Option<PathBuf>,
    /// Read facts from a `lean-graph.facts.v1` JSON file instead (`lean-graph facts`)
    #[arg(long, value_name = "FILE")]
    facts: Option<PathBuf>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Read a project's .olean files into the database (incremental)
    Extract {
        #[command(flatten)]
        db: DbArg,
        #[command(flatten)]
        src: SourceArgs,
        /// Facts cache directory, shared by every project and commit
        /// (default: $LEAN_GRAPH_CACHE, else $XDG_CACHE_HOME/lean-graph)
        #[arg(long)]
        cache: Option<PathBuf>,
        /// Only modules under these name prefixes (repeatable)
        #[arg(long)]
        only: Vec<String>,
        /// Ignore the cache and the database's keys
        #[arg(long)]
        force: bool,
        /// Worker threads (default: all cores)
        #[arg(long)]
        threads: Option<usize>,
    },
    /// Write the facts of some modules as a `lean-graph.facts.v1` JSON file
    /// (fixtures, cross-checks with other readers)
    Facts {
        #[command(flatten)]
        src: SourceArgs,
        /// Only modules under these name prefixes (repeatable)
        #[arg(long, required = true)]
        only: Vec<String>,
        #[arg(short, long)]
        out: PathBuf,
    },
    /// Show the database's project, commit, toolchain and counts
    Info {
        #[command(flatten)]
        db: DbArg,
    },
    /// Run analyses on a filtered view; store results; print a report
    Analyze {
        #[command(flatten)]
        db: DbArg,
        #[command(flatten)]
        filter: FilterArgs,
        #[command(flatten)]
        trust: TrustArgs,
        /// Analyses to run (comma-separated; default all)
        #[arg(long, value_delimiter = ',')]
        analyses: Vec<String>,
        /// Root declarations for cone analyses (default: the filter's roots)
        #[arg(long, value_delimiter = ',')]
        roots: Vec<String>,
        /// Analysis parameter, as analysis.key=TOML-value (repeatable)
        #[arg(long = "param")]
        params: Vec<String>,
        /// Entries in top-N lists
        #[arg(long, default_value_t = 15)]
        top: usize,
        /// Write the summary metrics JSON here
        #[arg(long)]
        summary: Option<PathBuf>,
        /// Do not write results to the database
        #[arg(long)]
        no_store: bool,
        /// Name the stored results (per-node scores of other scopes are kept)
        #[arg(long, default_value = "default")]
        scope: String,
    },
    /// Print `METRIC name=value` lines for a filtered view (no database writes)
    Metrics {
        #[command(flatten)]
        db: DbArg,
        #[command(flatten)]
        filter: FilterArgs,
        #[command(flatten)]
        trust: TrustArgs,
        #[arg(long, value_delimiter = ',')]
        analyses: Vec<String>,
        #[arg(long, value_delimiter = ',')]
        roots: Vec<String>,
        #[arg(long = "param")]
        params: Vec<String>,
        /// Also write the summary JSON here
        #[arg(long)]
        summary: Option<PathBuf>,
    },
    /// Export a filtered view: json, node-link (NetworkX), graphml, csv (two files), sil-graph, modules, html
    Export {
        #[command(flatten)]
        db: DbArg,
        #[command(flatten)]
        filter: FilterArgs,
        #[command(flatten)]
        trust: TrustArgs,
        #[arg(long, default_value = "json")]
        format: String,
        /// Output file (for csv: a prefix; writes PREFIX.nodes.csv and PREFIX.edges.csv)
        #[arg(short, long)]
        out: PathBuf,
    },
    /// Show the cone (or reverse cone) of a declaration
    Cone {
        #[command(flatten)]
        db: DbArg,
        #[command(flatten)]
        trust: TrustArgs,
        /// A declaration: its name, or name@Module when several modules define it
        name: String,
        /// statement | proof
        #[arg(long, default_value = "statement")]
        mode: String,
        /// Users of the declaration instead
        #[arg(long)]
        reverse: bool,
        /// Keep core (Init/Std/Lean) declarations
        #[arg(long)]
        keep_core: bool,
        /// Statement cones do not enter these declarations' bodies (repeatable)
        #[arg(long = "subject")]
        subjects: Vec<String>,
        /// text | json | node-link | sil-graph
        #[arg(long, default_value = "text")]
        format: String,
    },
    /// A shortest dependency path from one declaration to another (Makwana's Dijkstra query)
    Path {
        #[command(flatten)]
        db: DbArg,
        #[command(flatten)]
        filter: FilterArgs,
        from: String,
        to: String,
    },
    /// Serve the web viewer over the database
    Serve {
        #[command(flatten)]
        db: DbArg,
        #[arg(long, default_value = "127.0.0.1:8765")]
        addr: String,
        /// Read page assets from this directory instead of the binary
        #[arg(long)]
        assets: Option<PathBuf>,
    },
    /// Print an .olean file's header, imports and constants (debugging)
    Dump {
        olean: PathBuf,
        /// Module name (default: from the file name)
        #[arg(long)]
        module: Option<String>,
        /// Print each constant with its type and value constants
        #[arg(long)]
        constants: bool,
    },
    /// List the analyses
    Analyses,
}

fn fail(msg: impl std::fmt::Display) -> ExitCode {
    eprintln!("lean-graph: {msg}");
    ExitCode::FAILURE
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => fail(e),
    }
}

fn s<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

fn default_lean() -> Option<PathBuf> {
    let home = std::env::var("HOME").ok()?;
    let p = Path::new(&home).join(".elan/toolchains/leanprover--lean4---v4.35.0-rc4/bin/lean");
    p.exists().then_some(p)
}

fn filter(f: &FilterArgs) -> Res<Config> {
    load_config(f.filter.as_deref(), &f.set)
}

/// A filter configuration whose cone (if any) is also cut at the trusted base.
fn filter_trusted(f: &FilterArgs, trust: &Profile) -> Res<Config> {
    let mut c = filter(f)?;
    c.trust.extend(trust.trust.iter().cloned());
    Ok(c)
}

/// Provenance recorded in the database's `meta` table.
#[derive(Default)]
struct Provenance {
    project: Option<project::Project>,
    roots: Vec<Root>,
}

/// The source the arguments name, and where it came from.
fn source(a: &SourceArgs, cache_dir: &Path) -> Res<(Box<dyn Source>, Provenance)> {
    if let Some(f) = &a.facts {
        return Ok((
            Box::new(JsonSource::open(f).map_err(s)?),
            Provenance::default(),
        ));
    }
    let mut prov = Provenance::default();
    let mut roots: Vec<String> = a.roots.clone();
    if let Some(lp) = &a.lean_path {
        roots.extend(lp.split(':').filter(|s| !s.is_empty()).map(str::to_owned));
    }
    let mut roots: Vec<Root> = roots.iter().map(|r| Root::parse(r)).collect();
    if let Some(p) = &a.project {
        let spec = project::Spec {
            path: p.clone(),
            rev: a.rev.clone(),
            worktrees: a
                .worktrees
                .clone()
                .unwrap_or_else(|| cache_dir.join("worktrees")),
            build: if a.no_build {
                project::Build::Never
            } else if a.build {
                project::Build::Always
            } else {
                project::Build::Owned
            },
        };
        let proj = project::prepare(&spec, &mut |l| eprintln!("lean-graph: {l}")).map_err(s)?;
        eprintln!(
            "project {} at {} ({}), toolchain {}",
            proj.name,
            proj.commit.as_deref().unwrap_or("(no commit)"),
            proj.dir.display(),
            proj.toolchain.as_deref().unwrap_or("?")
        );
        roots.extend(proj.roots.iter().cloned());
        prov.project = Some(proj);
    } else if a.with_core {
        let lean = a
            .lean
            .clone()
            .or_else(default_lean)
            .ok_or("--with-core: no lean binary found (pass --lean)")?;
        let out = std::process::Command::new(&lean)
            .arg("--print-prefix")
            .output()
            .map_err(s)?;
        let prefix = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        roots.push(Root::new(
            Path::new(&prefix).join("lib/lean"),
            "lean4".into(),
        ));
    }
    if roots.is_empty() {
        return Err(
            "no modules to read (use --project DIR, --root DIR, --lean-path or --facts)".into(),
        );
    }
    prov.roots = roots.clone();
    Ok((Box::new(OleanSource::new(roots)), prov))
}

fn record_provenance(db: &Db, prov: &Provenance, st: &pipeline::ExtractStats) -> Res<()> {
    let p = prov.project.as_ref();
    let set = |k: &str, v: Option<String>| db.set_meta(k, v.as_deref()).map_err(s);
    set("source", Some(st.source.clone()))?;
    set("project", p.map(|p| p.name.clone()))?;
    set(
        "project_path",
        p.map(|p| p.origin.to_string_lossy().into_owned()),
    )?;
    set(
        "project_dir",
        p.map(|p| p.dir.to_string_lossy().into_owned()),
    )?;
    set("commit", p.and_then(|p| p.commit.clone()))?;
    set("dirty", p.map(|p| p.dirty.to_string()))?;
    set("toolchain", p.and_then(|p| p.toolchain.clone()))?;
    set("lean_versions", Some(st.lean_versions.join(", ")))?;
    set(
        "roots",
        Some(
            prov.roots
                .iter()
                .map(|r| format!("{}={}", r.package, r.dir.display()))
                .collect::<Vec<_>>()
                .join(":"),
        ),
    )?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    set("extracted_at", Some(now.to_string()))
}

fn print_report(r: &lean_graph_session::Results) {
    for (name, out) in &r.outputs {
        println!("== {name}");
        for n in &out.notes {
            println!("{n}");
        }
        for (k, v) in &out.metrics {
            println!("METRIC {k}={}", format_value(*v));
        }
    }
}

fn run(cli: Cli) -> Res<()> {
    match cli.cmd {
        Cmd::Extract {
            db,
            src,
            cache: cache_dir,
            only,
            force,
            threads,
        } => {
            if let Some(n) = threads {
                rayon::ThreadPoolBuilder::new()
                    .num_threads(n)
                    .build_global()
                    .map_err(s)?;
            }
            let cache_dir = cache_dir.unwrap_or_else(cache::default_dir);
            let (mut source, prov) = source(&src, &cache_dir)?;
            let t = Instant::now();
            let mut dbh = Db::open(&db.db).map_err(s)?;
            let blobs = DirBlobs::new(&cache_dir.join("facts")).map_err(s)?;
            let st =
                pipeline::extract(&mut dbh, &blobs, source.as_mut(), &only, force).map_err(s)?;
            let secs = t.elapsed().as_secs_f64();
            record_provenance(&dbh, &prov, &st)?;
            let stats = json!({
                "roots": prov.roots.iter().map(|r| format!("{}={}", r.package, r.dir.display())).collect::<Vec<_>>(),
                "project": prov.project,
                "cache": cache_dir,
                "secs": secs,
                "peak_rss_kb": peak_rss_kb(),
                "extract": st,
            });
            dbh.record_run("extract", &stats).map_err(s)?;
            eprintln!(
                "{} modules: {} unchanged, {} from cache, {} decoded ({:.0} MB), {} failed; cache hit rate {:.1}%; \
                 {} sources measured; {} decls and {} edges written; {:.1}s (discover {:.1}s, extract {:.1}s, db {:.1}s), peak RSS {} MB",
                st.modules,
                st.unchanged,
                st.cache_hits,
                st.extracted,
                st.bytes_extracted as f64 / 1e6,
                st.failed.len(),
                st.cache_hit_rate * 100.0,
                st.sources_measured,
                st.update.decls_written,
                st.update.edges_written,
                secs,
                st.secs_discover,
                st.secs_extract,
                st.secs_db,
                peak_rss_kb() / 1024
            );
            for (m, e) in st.failed.iter().take(10) {
                eprintln!("  failed: {m}: {e}");
            }
            if st.update.homonyms > 0 {
                eprintln!(
                    "note: {} names are defined by several modules (kept apart, keyed name@Module); e.g.",
                    st.update.homonyms
                );
                for (n, ms) in st.update.homonym_examples.iter().take(5) {
                    eprintln!("  {n}: {ms}");
                }
            }
            Ok(())
        }
        Cmd::Facts { src, only, out } => {
            let (mut source, _) = source(&src, &cache::default_dir())?;
            let found = source.discover(&Default::default()).map_err(s)?;
            let mut modules = Vec::new();
            for m in &found.modules {
                if !only
                    .iter()
                    .any(|p| lean_graph_model::filter::under(&m.name, p))
                {
                    continue;
                }
                modules.push(PackagedFacts {
                    package: m.package.clone(),
                    facts: source.facts(m).map_err(s)?,
                });
            }
            let n = modules.len();
            let file = FactsFile {
                schema: FACTS_SCHEMA.into(),
                modules,
            };
            std::fs::write(&out, serde_json::to_string(&file).map_err(s)?).map_err(s)?;
            eprintln!("wrote {} ({n} modules)", out.display());
            Ok(())
        }
        Cmd::Info { db } => {
            let dbh = Db::open(&db.db).map_err(s)?;
            for (k, v) in dbh.all_meta().map_err(s)? {
                println!("{k}\t{v}");
            }
            for (label, q) in [
                ("modules", "SELECT count(*) FROM modules WHERE scanned = 1"),
                ("decls", "SELECT count(*) FROM decls"),
                ("edges", "SELECT count(*) FROM edges"),
                ("names", "SELECT count(*) FROM names"),
            ] {
                let n: i64 = dbh.conn.query_row(q, [], |r| r.get(0)).map_err(s)?;
                println!("{label}\t{n}");
            }
            Ok(())
        }
        Cmd::Analyze {
            db,
            filter: f,
            trust,
            analyses,
            roots,
            params,
            top,
            summary,
            no_store,
            scope,
        } => {
            let profile = trust.profile()?;
            let cfg = filter_trusted(&f, &profile)?;
            let params = parse_params(&params)?;
            let sess = Session::open_verbose(&db.db)?;
            let roots = if roots.is_empty() {
                cfg.roots.clone()
            } else {
                roots
            };
            let r = sess.analyze(&cfg, &analyses, &roots, &params, &profile, top, true)?;
            print_report(&r);
            if !no_store {
                let t = Instant::now();
                let run = sess.store(&r, &scope, &cfg, &params, &profile)?;
                eprintln!(
                    "stored results (run {run}) in {:.1}s",
                    t.elapsed().as_secs_f64()
                );
            }
            if let Some(p) = summary {
                std::fs::write(
                    &p,
                    serde_json::to_string_pretty(&r.summary(&cfg, &profile)).unwrap(),
                )
                .map_err(s)?;
            }
            Ok(())
        }
        Cmd::Metrics {
            db,
            filter: f,
            trust,
            analyses,
            roots,
            params,
            summary,
        } => {
            let profile = trust.profile()?;
            let cfg = filter_trusted(&f, &profile)?;
            let params = parse_params(&params)?;
            let sess = Session::open_verbose(&db.db)?;
            let roots = if roots.is_empty() {
                cfg.roots.clone()
            } else {
                roots
            };
            let r = sess.analyze(&cfg, &analyses, &roots, &params, &profile, 0, true)?;
            for (k, v) in &r.metrics {
                println!("METRIC {k}={}", format_value(*v));
            }
            if let Some(p) = summary {
                std::fs::write(
                    &p,
                    serde_json::to_string_pretty(&r.summary(&cfg, &profile)).unwrap(),
                )
                .map_err(s)?;
            }
            Ok(())
        }
        Cmd::Export {
            db,
            filter: f,
            trust,
            format,
            out,
        } => {
            let profile = trust.profile()?;
            let cfg = filter_trusted(&f, &profile)?;
            let sess = Session::open_verbose(&db.db)?;
            let g = &sess.graph;
            let v = sess.view(&cfg);
            let title = format!("lean-graph: {} declarations", v.len());
            use lean_graph_model::export;
            match format.as_str() {
                "json" => std::fs::write(&out, export::json(&v, &title).to_string()).map_err(s)?,
                "node-link" => {
                    std::fs::write(&out, export::node_link(&v, &title).to_string()).map_err(s)?
                }
                "graphml" => std::fs::write(&out, export::graphml(&v)).map_err(s)?,
                "sil-graph" => {
                    std::fs::write(&out, export::sil_graph(&v, &title).to_string()).map_err(s)?
                }
                "csv" => {
                    let (n, e) = export::csv(&v);
                    std::fs::write(format!("{}.nodes.csv", out.display()), n).map_err(s)?;
                    std::fs::write(format!("{}.edges.csv", out.display()), e).map_err(s)?;
                }
                "modules" => {
                    // Makwana's DEPENDS_ON: module edges weighted by declaration edges.
                    let w = lean_graph_analyze::analyses::module_uses(&v);
                    let mut mods: Vec<u32> = w.keys().flat_map(|(a, b)| [*a, *b]).collect();
                    mods.sort();
                    mods.dedup();
                    let nodes: Vec<Value> = mods
                        .iter()
                        .map(|&m| json!({ "id": g.modules[m as usize].name, "label": g.modules[m as usize].name }))
                        .collect();
                    let edges: Vec<Value> = w
                        .iter()
                        .map(|((a, b), n)| json!({ "from": g.modules[*a as usize].name, "to": g.modules[*b as usize].name, "weight": n }))
                        .collect();
                    let model = json!({ "schema": "sil.graph.v1", "title": title, "groups": [], "nodes": nodes, "edges": edges });
                    std::fs::write(&out, model.to_string()).map_err(s)?;
                }
                "html" => {
                    let html = lean_graph_web::static_page(&title, &export::sil_graph(&v, &title))
                        .map_err(s)?;
                    std::fs::write(&out, html).map_err(s)?;
                }
                f => {
                    return Err(format!(
                        "unknown format {f} (json, node-link, graphml, csv, sil-graph, modules, html)"
                    ));
                }
            }
            eprintln!(
                "wrote {} ({} nodes, {} edges)",
                out.display(),
                v.len(),
                v.edge_count()
            );
            Ok(())
        }
        Cmd::Cone {
            db,
            trust,
            name,
            mode,
            reverse,
            keep_core,
            subjects,
            format,
        } => {
            let profile = trust.profile()?;
            let sess = Session::open_verbose(&db.db)?;
            let g = &sess.graph;
            let mode = match mode.as_str() {
                "proof" => ConeMode::Proof,
                "statement" => ConeMode::Statement,
                m => return Err(format!("unknown mode {m}")),
            };
            sess.decl(&name)?;
            let cfg = Config {
                roots: vec![name.clone()],
                cone: mode,
                reverse,
                subjects,
                trust: profile.trust.clone(),
                drop_core: !keep_core,
                fold: Fold::Aux,
                edge_kinds: lean_graph_model::EdgeKind::ALL.to_vec(),
                ..Config::default()
            };
            let v = sess.view(&cfg);
            match format.as_str() {
                "json" => println!("{}", lean_graph_model::export::json(&v, &name)),
                "node-link" => println!("{}", lean_graph_model::export::node_link(&v, &name)),
                "sil-graph" => println!("{}", lean_graph_model::export::sil_graph(&v, &name)),
                _ => {
                    let trusted = profile.trusted();
                    let mut rows: Vec<(String, &str, String, &str)> = (0..v.len() as u32)
                        .map(|i| {
                            let d = v.nodes[i as usize];
                            (
                                g.module_name(d).to_owned(),
                                g.decls[d as usize].kind.as_str(),
                                g.key(d).into_owned(),
                                if trusted.matches(g, d) {
                                    "\ttrusted"
                                } else {
                                    ""
                                },
                            )
                        })
                        .collect();
                    rows.sort();
                    for (m, k, n, t) in &rows {
                        println!("{m}\t{k}\t{n}{t}");
                    }
                    eprintln!("{} declarations", rows.len());
                }
            }
            Ok(())
        }
        Cmd::Path {
            db,
            filter: f,
            from,
            to,
        } => {
            let cfg = filter(&f)?;
            let sess = Session::open_verbose(&db.db)?;
            let g = &sess.graph;
            match sess.path(&cfg, &from, &to)? {
                Some(p) => {
                    for d in p {
                        println!(
                            "{}\t{}\t{}",
                            g.key(d),
                            g.decls[d as usize].kind.as_str(),
                            g.module_name(d)
                        );
                    }
                }
                None => println!("no path from {from} to {to}"),
            }
            Ok(())
        }
        Cmd::Serve { db, addr, assets } => {
            let sess = Session::open_verbose(&db.db)?;
            lean_graph_web::serve(sess, &addr, assets.as_deref()).map_err(s)
        }
        Cmd::Dump {
            olean,
            module,
            constants,
        } => {
            let mut m = olean::Module::open(&olean).map_err(s)?;
            let name = module.unwrap_or_else(|| {
                olean
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default()
            });
            let h = m.header().clone();
            println!(
                "Lean {} ({}), format v{}, base {:#x}, {} part(s), {} bytes",
                h.lean_version,
                h.githash,
                h.format_version,
                h.base_addr,
                m.heap.parts.len(),
                m.heap.size()
            );
            let f = m.facts(&name).map_err(s)?;
            println!(
                "isModule {}, {} imports, {} constants, {} expression nodes",
                f.is_module,
                f.imports.len(),
                f.decls.len(),
                f.expr_nodes
            );
            for i in &f.imports {
                println!(
                    "  {}import {}{}",
                    if i.is_exported { "public " } else { "" },
                    if i.is_meta { "meta " } else { "" },
                    i.module
                );
            }
            for (e, n) in &f.ext_entries {
                println!("  ext {e}: {n}");
            }
            if constants {
                for d in &f.decls {
                    let r = |v: &[u32]| v.iter().map(|&i| f.name(i)).collect::<Vec<_>>().join(",");
                    println!(
                        "{}\t{}\t{}\t{}\ttree {}/{}\tdepth {}/{}",
                        f.name(d.name),
                        d.kind.as_str(),
                        r(&d.type_refs),
                        r(&d.value_refs),
                        d.type_tree,
                        d.value_tree,
                        d.type_depth,
                        d.value_depth
                    );
                }
            }
            Ok(())
        }
        Cmd::Analyses => {
            for a in lean_graph_analyze::registry() {
                println!(
                    "{:<12} {}{}",
                    a.name(),
                    a.describe(),
                    if a.needs_roots() {
                        " [needs roots]"
                    } else {
                        ""
                    }
                );
            }
            Ok(())
        }
    }
}

/// Peak resident set size of this process, from /proc (Linux), in KiB.
fn peak_rss_kb() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmHWM:"))
                .and_then(|l| l.split_whitespace().nth(1)?.parse().ok())
        })
        .unwrap_or(0)
}
