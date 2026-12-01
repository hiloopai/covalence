//! The SQLite database: schema, incremental update and graph loading.
//!
//! Declarations are keyed by (module, name): `decls.id` is a declaration
//! id, `decls.name` a name id from `names`, and two modules may define the
//! same name (lazily generated equation lemmas, `main`). Edges go from a
//! declaration to a *name* (`edges.src` is a declaration id, `edges.dst` a
//! name id), as `.olean` files refer to constants by name; loading resolves
//! each edge to the declaration of that name visible from the source's
//! module (the same module, else one it imports). When a module changes,
//! only its own rows are rewritten, keeping the declaration ids of names it
//! still defines, so edges into it and stored scores stay valid. The schema
//! is documented in the README.

use crate::{Result, source::ModuleInput};
use lean_graph_model::{
    Decl, Edge, EdgeKind, Graph, ImportKind, Kind, ModId, Module, Sizes, aux, output::Output,
};
use olean::{ConstKind, ModuleFacts};
use rusqlite::{self, Connection, OptionalExtension, params};
use rustc_hash::{FxHashMap, FxHashSet};
use std::path::Path;

#[doc = "The schema version tag or flag."]
pub const SCHEMA_VERSION: i64 = 3;

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS meta(key TEXT PRIMARY KEY, value TEXT);
CREATE TABLE IF NOT EXISTS files(path TEXT PRIMARY KEY, size INTEGER, mtime_ns INTEGER, cid TEXT);
CREATE TABLE IF NOT EXISTS names(id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE);
CREATE TABLE IF NOT EXISTS modules(
  id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE, package TEXT,
  scanned INTEGER NOT NULL DEFAULT 0, path TEXT, source TEXT,
  content_cid TEXT, facts_key TEXT, closure_key TEXT, lean_version TEXT,
  is_module INTEGER, bytes INTEGER, decls INTEGER, expr_nodes INTEGER, lines INTEGER, src_bytes INTEGER);
CREATE TABLE IF NOT EXISTS imports(src INTEGER NOT NULL, dst INTEGER NOT NULL,
  exported INTEGER NOT NULL, meta INTEGER NOT NULL, import_all INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS extra_mod_uses(module INTEGER NOT NULL, used INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS module_ext(module INTEGER NOT NULL, ext TEXT NOT NULL, entries INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS decls(
  id INTEGER PRIMARY KEY, name INTEGER NOT NULL, module INTEGER NOT NULL, kind TEXT NOT NULL, subkind TEXT,
  flags INTEGER NOT NULL, aux TEXT, parent INTEGER, level_params INTEGER,
  type_size INTEGER, value_size INTEGER, type_tree INTEGER, value_tree INTEGER,
  type_depth INTEGER, value_depth INTEGER, type_consts INTEGER, value_consts INTEGER,
  line INTEGER, col INTEGER, end_line INTEGER, end_col INTEGER, src_bytes INTEGER,
  hints INTEGER, type_hash TEXT, value_hash TEXT, UNIQUE(module, name));
CREATE TABLE IF NOT EXISTS edges(src INTEGER NOT NULL, dst INTEGER NOT NULL, kind INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS edge_kinds(code INTEGER PRIMARY KEY, name TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS runs(id INTEGER PRIMARY KEY, started REAL NOT NULL, command TEXT, stats TEXT);
CREATE TABLE IF NOT EXISTS analysis_results(run INTEGER, scope TEXT, analysis TEXT, params TEXT,
  filter TEXT, metric TEXT, value REAL);
CREATE TABLE IF NOT EXISTS analysis_decl(scope TEXT, analysis TEXT, metric TEXT, decl INTEGER, value REAL);
CREATE TABLE IF NOT EXISTS analysis_module(scope TEXT, analysis TEXT, metric TEXT, module INTEGER, value REAL);
CREATE TABLE IF NOT EXISTS analysis_groups(scope TEXT, analysis TEXT, kind TEXT, grp TEXT, member TEXT,
  value REAL);
CREATE INDEX IF NOT EXISTS decls_module ON decls(module);
CREATE INDEX IF NOT EXISTS decls_name ON decls(name);
CREATE INDEX IF NOT EXISTS imports_src ON imports(src);
CREATE INDEX IF NOT EXISTS extra_mod_uses_module ON extra_mod_uses(module);
CREATE INDEX IF NOT EXISTS module_ext_module ON module_ext(module);
CREATE INDEX IF NOT EXISTS analysis_decl_key ON analysis_decl(scope, analysis, metric);
CREATE INDEX IF NOT EXISTS analysis_decl_decl ON analysis_decl(decl);
CREATE INDEX IF NOT EXISTS analysis_module_key ON analysis_module(scope, analysis, metric);
CREATE VIEW IF NOT EXISTS decl_view AS
  SELECT d.id, n.name, m.name AS module, m.package, d.kind, d.subkind, d.aux, d.flags,
         pn.name AS parent, d.type_size, d.value_size, d.type_tree, d.value_tree,
         d.type_depth, d.value_depth, d.type_consts, d.value_consts,
         d.line, d.end_line, d.src_bytes, d.type_hash, d.value_hash
  FROM decls d JOIN names n ON n.id = d.name JOIN modules m ON m.id = d.module
  LEFT JOIN decls p ON p.id = d.parent LEFT JOIN names pn ON pn.id = p.name;
CREATE VIEW IF NOT EXISTS edge_view AS
  SELECT sn.name AS src, sm.name AS src_module, t.name AS dst, k.name AS kind
  FROM edges e JOIN decls s ON s.id = e.src JOIN names sn ON sn.id = s.name
  JOIN modules sm ON sm.id = s.module JOIN names t ON t.id = e.dst
  JOIN edge_kinds k ON k.code = e.kind;
"#;

const EDGE_INDEXES: &str = "CREATE INDEX IF NOT EXISTS edges_src ON edges(src);
CREATE INDEX IF NOT EXISTS edges_dst ON edges(dst);";

#[doc = "The db representation."]
pub struct Db {
    #[doc = "The conn recorded for this value."]
    pub conn: Connection,
}

/// Database ids of a loaded graph's declarations and modules (`None` for
/// external declarations).
#[derive(Clone, Debug, Default)]
pub struct Ids {
    #[doc = "Declarations in dense index order."]
    pub decls: Vec<Option<i64>>,
    #[doc = "The mods recorded for this value."]
    pub mods: Vec<Option<i64>>,
}

impl Ids {
    /// Graph declaration of each database declaration id.
    pub fn decl_of(&self) -> FxHashMap<i64, u32> {
        self.decls
            .iter()
            .enumerate()
            .filter_map(|(i, d)| d.map(|d| (d, i as u32)))
            .collect()
    }
}

/// What [`Db::update`] did.
#[derive(Default, Debug, Clone, serde::Serialize)]
pub struct UpdateStats {
    #[doc = "The modules written recorded for this value."]
    pub modules_written: usize,
    #[doc = "The modules removed recorded for this value."]
    pub modules_removed: usize,
    #[doc = "The decls written recorded for this value."]
    pub decls_written: usize,
    #[doc = "The edges written recorded for this value."]
    pub edges_written: usize,
    #[doc = "The bulk recorded for this value."]
    pub bulk: bool,
    /// Names defined by more than one scanned module (each is kept, keyed by
    /// module): count and up to 20 examples `(name, modules)`.
    pub homonyms: usize,
    #[doc = "The homonym examples recorded for this value."]
    pub homonym_examples: Vec<(String, String)>,
}

/// A module to write: its input, keys and (when it changed) its facts and
/// source sizes.
pub struct ModuleRecord<'a> {
    #[doc = "The input recorded for this value."]
    pub input: &'a ModuleInput,
    #[doc = "The facts key recorded for this value."]
    pub facts_key: String,
    #[doc = "The closure key recorded for this value."]
    pub closure_key: String,
    #[doc = "The facts recorded for this value."]
    pub facts: Option<&'a ModuleFacts>,
    /// `(decl name index, bytes)` from [`crate::pipeline::source_bytes`].
    pub src_bytes: Option<&'a [(u32, u32)]>,
    /// The source file's size.
    pub src_size: Option<u64>,
}

fn kind_of(k: ConstKind) -> Kind {
    match k {
        ConstKind::Axiom => Kind::Axiom,
        ConstKind::Definition => Kind::Def,
        ConstKind::Theorem => Kind::Theorem,
        ConstKind::Opaque => Kind::Opaque,
        ConstKind::Quot => Kind::Quot,
        ConstKind::Inductive => Kind::Inductive,
        ConstKind::Constructor => Kind::Ctor,
        ConstKind::Recursor => Kind::Recursor,
    }
}

fn subkind(flags: u16) -> Option<&'static str> {
    use lean_graph_model::flag::*;
    if flags & INSTANCE != 0 {
        Some("instance")
    } else if flags & CLASS != 0 {
        Some("class")
    } else if flags & STRUCTURE != 0 {
        Some("structure")
    } else if flags & PROJECTION != 0 {
        Some("projection")
    } else {
        None
    }
}

/// Tree sizes saturate at `u64::MAX`; SQLite integers are `i64`.
fn sat(x: u64) -> i64 {
    x.min(i64::MAX as u64) as i64
}

fn rows<T>(
    conn: &Connection,
    sql: &str,
    f: impl FnMut(&rusqlite::Row) -> rusqlite::Result<T>,
) -> Result<Vec<T>> {
    let mut st = conn.prepare(sql)?;
    let v = st
        .query_map([], f)?
        .collect::<std::result::Result<Vec<T>, _>>()?;
    Ok(v)
}

impl Db {
    #[doc = "Open the specified on-disk data."]
    pub fn open(path: &Path) -> Result<Db> {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA cache_size=-262144; PRAGMA temp_store=MEMORY;",
        )?;
        let has_meta: bool = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'meta'",
                [],
                |r| r.get(0),
            )
            .map(|n: i64| n > 0)?;
        if has_meta {
            let v: Option<String> = conn
                .query_row(
                    "SELECT value FROM meta WHERE key='schema_version'",
                    [],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(v) = v
                && v != SCHEMA_VERSION.to_string()
            {
                return Err(crate::Error::other(format!(
                    "{}: schema version {v}, expected {SCHEMA_VERSION}; delete it to rebuild \
                     (the facts cache makes rebuilding cheap)",
                    path.display()
                )));
            }
        }
        conn.execute_batch(SCHEMA)?;
        conn.execute_batch(EDGE_INDEXES)?;
        conn.execute(
            "INSERT OR IGNORE INTO meta(key, value) VALUES('schema_version', ?1)",
            [SCHEMA_VERSION.to_string()],
        )?;
        for k in EdgeKind::ALL {
            conn.execute(
                "INSERT OR IGNORE INTO edge_kinds(code, name) VALUES(?1, ?2)",
                params![k as i64, k.as_str()],
            )?;
        }
        Ok(Db { conn })
    }

    /// A `meta` value.
    pub fn meta(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
            .optional()?)
    }

    /// Sets (or, with `None`, removes) a `meta` value.
    pub fn set_meta(&self, key: &str, value: Option<&str>) -> Result<()> {
        match value {
            Some(v) => self.conn.execute(
                "INSERT OR REPLACE INTO meta(key, value) VALUES(?1, ?2)",
                [key, v],
            )?,
            None => self
                .conn
                .execute("DELETE FROM meta WHERE key = ?1", [key])?,
        };
        Ok(())
    }

    /// Every `meta` entry.
    pub fn all_meta(&self) -> Result<Vec<(String, String)>> {
        rows(
            &self.conn,
            "SELECT key, value FROM meta ORDER BY key",
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
    }

    /// Known file CIDs (the stat cache).
    pub fn stat_cache(&self) -> Result<crate::scan::StatCache> {
        Ok(rows(
            &self.conn,
            "SELECT path, size, mtime_ns, cid FROM files",
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    (r.get::<_, i64>(1)? as u64, r.get(2)?, r.get(3)?),
                ))
            },
        )?
        .into_iter()
        .collect())
    }

    #[doc = "Return or compute put stats from the supplied inputs."]
    pub fn put_stats(&mut self, fresh: &[(String, u64, i64, String)]) -> Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut st = tx.prepare(
                "INSERT OR REPLACE INTO files(path, size, mtime_ns, cid) VALUES(?1,?2,?3,?4)",
            )?;
            for (p, s, m, h) in fresh {
                st.execute(params![p, *s as i64, m, h])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Facts keys of the scanned modules in the database.
    pub fn facts_keys(&self) -> Result<FxHashMap<String, String>> {
        Ok(rows(
            &self.conn,
            "SELECT name, facts_key FROM modules WHERE scanned = 1",
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        )?
        .into_iter()
        .collect())
    }

    /// Stored imports (by module name) of the scanned modules.
    pub fn stored_imports(&self) -> Result<FxHashMap<String, Vec<String>>> {
        let mut out: FxHashMap<String, Vec<String>> = FxHashMap::default();
        for (s, d) in rows(
            &self.conn,
            "SELECT s.name, d.name FROM imports i JOIN modules s ON s.id = i.src JOIN modules d ON d.id = i.dst",
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        )? {
            out.entry(s).or_default().push(d);
        }
        Ok(out)
    }

    /// Whether the database has no declarations yet.
    pub fn is_empty(&self) -> Result<bool> {
        let n: i64 = self.conn.query_row(
            "SELECT count(*) FROM (SELECT 1 FROM decls LIMIT 1)",
            [],
            |r| r.get(0),
        )?;
        Ok(n == 0)
    }

    /// Writes the changed modules (records with `facts`), removes modules no
    /// longer present, and refreshes every module's keys. With `bulk`, every
    /// table is rewritten from scratch (every record must carry facts), with
    /// the edge indexes dropped during the load. Declaration ids of names a
    /// module still defines are kept.
    pub fn update(&mut self, records: &[ModuleRecord], bulk: bool) -> Result<UpdateStats> {
        let mut stats = UpdateStats {
            bulk,
            ..Default::default()
        };
        assert!(
            !bulk || records.iter().all(|r| r.facts.is_some()),
            "bulk update needs every module's facts"
        );
        if bulk {
            // A full rewrite is recreated from the cache if interrupted, so durability can wait.
            self.conn.execute_batch("PRAGMA synchronous=OFF;")?;
        }
        let writing = records.iter().any(|r| r.facts.is_some());
        let tx = self.conn.transaction()?;
        if bulk {
            tx.execute_batch("DROP INDEX IF EXISTS edges_src; DROP INDEX IF EXISTS edges_dst;")?;
        }
        // Name ids: a full map for bulk loads, point lookups for small updates.
        let mut names: FxHashMap<String, i64> = FxHashMap::default();
        if writing && bulk {
            for (i, n) in rows(&tx, "SELECT id, name FROM names", |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })? {
                names.insert(n, i);
            }
        }
        let mut next_name: i64 =
            tx.query_row("SELECT coalesce(max(id), 0) + 1 FROM names", [], |r| {
                r.get(0)
            })?;
        let mut next_decl: i64 =
            tx.query_row("SELECT coalesce(max(id), 0) + 1 FROM decls", [], |r| {
                r.get(0)
            })?;
        // Declaration ids to reuse: (module, name id) → id.
        let mut old_ids: FxHashMap<(i64, i64), i64> = FxHashMap::default();
        if bulk {
            for (m, n, i) in rows(&tx, "SELECT module, name, id FROM decls", |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })? {
                old_ids.insert((m, n), i);
            }
        }
        let mut new_names: Vec<(i64, String)> = Vec::new();
        let mut lookup = tx.prepare("SELECT id FROM names WHERE name = ?1")?;
        let mut name_id = |n: &str, new_names: &mut Vec<(i64, String)>| -> i64 {
            if let Some(&i) = names.get(n) {
                return i;
            }
            if !bulk && let Ok(i) = lookup.query_row([n], |r| r.get::<_, i64>(0)) {
                names.insert(n.to_owned(), i);
                return i;
            }
            let i = next_name;
            next_name += 1;
            names.insert(n.to_owned(), i);
            new_names.push((i, n.to_owned()));
            i
        };
        let mut modules: FxHashMap<String, i64> = FxHashMap::default();
        for (i, n) in rows(&tx, "SELECT id, name FROM modules", |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        })? {
            modules.insert(n, i);
        }
        // Removed modules: scanned before, not now.
        let present: FxHashSet<&str> = records.iter().map(|r| r.input.name.as_str()).collect();
        let stale: Vec<i64> = rows(&tx, "SELECT id, name FROM modules WHERE scanned = 1", |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        })?
        .into_iter()
        .filter(|(_, n)| !present.contains(n.as_str()))
        .map(|(i, _)| i)
        .collect();
        let clear = |tx: &rusqlite::Transaction, m: i64| -> Result<()> {
            tx.execute(
                "DELETE FROM edges WHERE src IN (SELECT id FROM decls WHERE module = ?1)",
                [m],
            )?;
            tx.execute("DELETE FROM decls WHERE module = ?1", [m])?;
            tx.execute("DELETE FROM imports WHERE src = ?1", [m])?;
            tx.execute("DELETE FROM extra_mod_uses WHERE module = ?1", [m])?;
            tx.execute("DELETE FROM module_ext WHERE module = ?1", [m])?;
            Ok(())
        };
        for m in &stale {
            if !bulk {
                clear(&tx, *m)?;
            }
            tx.execute(
                "UPDATE modules SET scanned = 0, facts_key = NULL, closure_key = NULL WHERE id = ?1",
                [m],
            )?;
            stats.modules_removed += 1;
        }
        if bulk {
            // Start from empty tables; every module is rewritten below.
            tx.execute_batch(
                "DELETE FROM edges; DELETE FROM decls; DELETE FROM imports; DELETE FROM extra_mod_uses; DELETE FROM module_ext;",
            )?;
        }
        let mut module_id = |tx: &rusqlite::Transaction, name: &str| -> Result<i64> {
            if let Some(&i) = modules.get(name) {
                return Ok(i);
            }
            tx.execute("INSERT INTO modules(name) VALUES(?1)", [name])?;
            let i = tx.last_insert_rowid();
            modules.insert(name.to_owned(), i);
            Ok(i)
        };
        {
            let mut ins_decl = tx.prepare(
                "INSERT INTO decls(id, name, module, kind, subkind, flags, aux, parent, level_params,
                   type_size, value_size, type_tree, value_tree, type_depth, value_depth, type_consts, value_consts,
                   line, col, end_line, end_col, src_bytes, hints, type_hash, value_hash)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25)",
            )?;
            let mut ins_edge = tx.prepare("INSERT INTO edges(src, dst, kind) VALUES(?1,?2,?3)")?;
            let mut ins_import = tx.prepare(
                "INSERT INTO imports(src, dst, exported, meta, import_all) VALUES(?1,?2,?3,?4,?5)",
            )?;
            let mut ins_use =
                tx.prepare("INSERT INTO extra_mod_uses(module, used) VALUES(?1,?2)")?;
            let mut ins_ext =
                tx.prepare("INSERT INTO module_ext(module, ext, entries) VALUES(?1,?2,?3)")?;
            let mut old_of = tx.prepare("SELECT name, id FROM decls WHERE module = ?1")?;
            for r in records {
                let m = module_id(&tx, &r.input.name)?;
                let Some(f) = r.facts else {
                    tx.execute(
                        "UPDATE modules SET closure_key = ?2, package = ?3, path = ?4
                         WHERE id = ?1 AND (closure_key IS NOT ?2 OR package IS NOT ?3 OR path IS NOT ?4)",
                        params![m, r.closure_key, r.input.package, r.input.path],
                    )?;
                    continue;
                };
                if !bulk {
                    for row in old_of.query_map([m], |r| Ok((r.get(0)?, r.get(1)?)))? {
                        let (n, i): (i64, i64) = row?;
                        old_ids.insert((m, n), i);
                    }
                    clear(&tx, m)?;
                }
                let lines = f.ranges.iter().map(|r| r.end_line).max().unwrap_or(0);
                tx.execute(
                    "UPDATE modules SET package=?2, scanned=1, path=?3, source=?4, content_cid=?5, facts_key=?6,
                     closure_key=?7, lean_version=?8, is_module=?9, bytes=?10, decls=?11, expr_nodes=?12,
                     lines=?13, src_bytes=?14 WHERE id=?1",
                    params![
                        m,
                        r.input.package,
                        r.input.path,
                        r.input.source.as_ref().map(|p| p.to_string_lossy().into_owned()),
                        r.input.content.to_string(),
                        r.facts_key,
                        r.closure_key,
                        f.lean_version,
                        f.is_module,
                        f.bytes as i64,
                        f.decls.len() as i64,
                        f.expr_nodes as i64,
                        lines as i64,
                        r.src_size.map(|s| s as i64),
                    ],
                )?;
                // Global name ids for this module's names, and declaration ids.
                let ids: Vec<i64> = f.names.iter().map(|n| name_id(n, &mut new_names)).collect();
                let decl_ids: Vec<i64> = f
                    .decls
                    .iter()
                    .map(|d| {
                        let n = ids[d.name as usize];
                        old_ids.remove(&(m, n)).unwrap_or_else(|| {
                            let i = next_decl;
                            next_decl += 1;
                            i
                        })
                    })
                    .collect();
                let own: FxHashMap<&str, (i64, i64)> = f
                    .decls
                    .iter()
                    .zip(&decl_ids)
                    .map(|(d, &id)| (f.name(d.name), (id, ids[d.name as usize])))
                    .collect();
                let ranges: FxHashMap<u32, &olean::Range> =
                    f.ranges.iter().map(|r| (r.decl, r)).collect();
                let src: FxHashMap<u32, u32> = r.src_bytes.into_iter().flatten().copied().collect();
                for (d, &id) in f.decls.iter().zip(&decl_ids) {
                    let name = f.name(d.name);
                    let kind = kind_of(d.kind);
                    let auxk = aux::classify(name, kind, d.flags);
                    let parent = auxk
                        .and_then(|_| aux::parent_name(name, |p| own.contains_key(p)))
                        .map(|p| own[p]);
                    let range = ranges.get(&d.name);
                    ins_decl.execute(params![
                        id,
                        ids[d.name as usize],
                        m,
                        kind.as_str(),
                        subkind(d.flags),
                        d.flags as i64,
                        auxk.map(|a| a.as_str()),
                        parent.map(|p| p.0),
                        d.level_params as i64,
                        d.type_size as i64,
                        d.value_size as i64,
                        sat(d.type_tree),
                        sat(d.value_tree),
                        d.type_depth as i64,
                        d.value_depth as i64,
                        d.type_refs.len() as i64,
                        d.value_refs.len() as i64,
                        range.map(|r| r.line as i64),
                        range.map(|r| r.col as i64),
                        range.map(|r| r.end_line as i64),
                        range.map(|r| r.end_col as i64),
                        src.get(&d.name).map(|&b| b as i64),
                        d.hints,
                        crate::hex(&d.type_hash),
                        d.value_hash.map(|h| crate::hex(&h)),
                    ])?;
                    stats.decls_written += 1;
                    let mut edge = |dst: i64, k: EdgeKind| -> Result<()> {
                        ins_edge.execute(params![id, dst, k as i64])?;
                        stats.edges_written += 1;
                        Ok(())
                    };
                    for &t in &d.type_refs {
                        edge(ids[t as usize], EdgeKind::Type)?;
                    }
                    for &t in &d.value_refs {
                        edge(ids[t as usize], EdgeKind::Value)?;
                    }
                    for &t in &d.related {
                        let k = if kind == Kind::Inductive {
                            EdgeKind::Ctor
                        } else {
                            EdgeKind::Induct
                        };
                        edge(ids[t as usize], k)?;
                    }
                    if d.flags & olean::facts::flag::INSTANCE != 0
                        && let Some(h) = d.type_head
                    {
                        edge(ids[h as usize], EdgeKind::InstanceOf)?;
                    }
                    if let Some(p) = parent {
                        edge(p.1, EdgeKind::AuxOf)?;
                    }
                }
                for (s, ps) in &f.parents {
                    let Some(&(src, _)) = own.get(f.name(*s)) else {
                        continue;
                    };
                    for p in ps {
                        ins_edge.execute(params![
                            src,
                            ids[*p as usize],
                            EdgeKind::Extends as i64
                        ])?;
                        stats.edges_written += 1;
                    }
                }
                for i in &f.imports {
                    let d = module_id(&tx, &i.module)?;
                    ins_import.execute(params![m, d, i.is_exported, i.is_meta, i.import_all])?;
                }
                for u in &f.extra_mod_uses {
                    let d = module_id(&tx, u)?;
                    ins_use.execute(params![m, d])?;
                }
                for (e, n) in &f.ext_entries {
                    ins_ext.execute(params![m, e, *n as i64])?;
                }
                stats.modules_written += 1;
            }
            let mut ins_name = tx.prepare("INSERT INTO names(id, name) VALUES(?1, ?2)")?;
            for (i, n) in &new_names {
                ins_name.execute(params![i, n])?;
            }
        }
        drop(lookup);
        if bulk {
            tx.execute_batch(EDGE_INDEXES)?;
            // Everything was just classified with the current rules.
            tx.execute(
                "INSERT OR REPLACE INTO meta(key, value) VALUES('aux_version', ?1)",
                [aux::AUX_VERSION.to_string()],
            )?;
        }
        if writing {
            // Scores of declarations that disappeared are dropped.
            tx.execute(
                "DELETE FROM analysis_decl WHERE decl NOT IN (SELECT id FROM decls)",
                [],
            )?;
            let homonyms = rows(
                &tx,
                "SELECT n.name, group_concat(m.name, ', ') FROM decls d JOIN names n ON n.id = d.name
                 JOIN modules m ON m.id = d.module
                 WHERE d.name IN (SELECT name FROM decls GROUP BY name HAVING count(*) > 1)
                 GROUP BY d.name ORDER BY n.name",
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )?;
            stats.homonyms = homonyms.len();
            stats.homonym_examples = homonyms.into_iter().take(20).collect();
        }
        tx.commit()?;
        if bulk {
            self.conn.execute_batch("PRAGMA synchronous=NORMAL;")?;
        }
        Ok(stats)
    }

    /// Re-derives `decls.aux`, `decls.parent` and the `aux_of` edges when the
    /// classification rules ([`aux::AUX_VERSION`]) changed since they were
    /// written. Returns whether it did.
    pub fn reclassify_if_needed(&mut self) -> Result<bool> {
        if self.meta("aux_version")?.as_deref() == Some(aux::AUX_VERSION.to_string().as_str()) {
            return Ok(false);
        }
        let tx = self.conn.transaction()?;
        // (decl id, name, name id, kind, flags, module)
        let decls: Vec<(i64, String, i64, String, i64, i64)> = rows(
            &tx,
            "SELECT d.id, n.name, d.name, d.kind, d.flags, d.module FROM decls d JOIN names n ON n.id = d.name",
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )?;
        // Parents are looked up among the declarations of the same module, as when written.
        let by_name: FxHashMap<(i64, &str), (i64, i64)> = decls
            .iter()
            .map(|r| ((r.5, r.1.as_str()), (r.0, r.2)))
            .collect();
        tx.execute(
            "DELETE FROM edges WHERE kind = ?1",
            [EdgeKind::AuxOf as i64],
        )?;
        {
            let mut up = tx.prepare("UPDATE decls SET aux = ?2, parent = ?3 WHERE id = ?1")?;
            let mut ins = tx.prepare("INSERT INTO edges(src, dst, kind) VALUES(?1, ?2, ?3)")?;
            for (id, name, _, kind, flags, m) in &decls {
                let kind = Kind::parse(kind).unwrap_or(Kind::External);
                let a = aux::classify(name, kind, *flags as u16);
                let parent = a
                    .and_then(|_| aux::parent_name(name, |p| by_name.contains_key(&(*m, p))))
                    .map(|p| by_name[&(*m, p)]);
                up.execute(params![id, a.map(|a| a.as_str()), parent.map(|p| p.0)])?;
                if let Some(p) = parent {
                    ins.execute(params![id, p.1, EdgeKind::AuxOf as i64])?;
                }
            }
        }
        tx.execute(
            "INSERT OR REPLACE INTO meta(key, value) VALUES('aux_version', ?1)",
            [aux::AUX_VERSION.to_string()],
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// Records a run; returns its id.
    pub fn record_run(&self, command: &str, stats: &serde_json::Value) -> Result<i64> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0.0, |d| d.as_secs_f64());
        self.conn.execute(
            "INSERT INTO runs(started, command, stats) VALUES(?1, ?2, ?3)",
            params![now, command, stats.to_string()],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Loads the whole graph.
    pub fn load_graph(&self) -> Result<Graph> {
        Ok(self.load()?.0)
    }

    /// Loads the whole graph and the database ids of its declarations and
    /// modules. Each edge goes to the declaration of its target name that
    /// the source's module can see ([`Resolver::resolve`]); names defined in no
    /// scanned module become `external` declarations.
    pub fn load(&self) -> Result<(Graph, Ids)> {
        let mut g = Graph::default();
        let mut ids = Ids::default();
        let mut mod_ids: FxHashMap<i64, ModId> = FxHashMap::default();
        for (id, name, package, scanned, lines) in rows(
            &self.conn,
            "SELECT id, name, package, scanned, coalesce(lines, 0) FROM modules ORDER BY name",
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, bool>(3)?,
                    r.get::<_, i64>(4)?,
                ))
            },
        )? {
            let i = g.add_module(Module {
                name,
                package,
                scanned,
                lines: lines as u32,
            });
            mod_ids.insert(id, i);
            ids.mods.push(Some(id));
        }
        let mut decl_ids: FxHashMap<i64, u32> = FxHashMap::default();
        // Name id → declarations of that name.
        let mut by_name: FxHashMap<i64, Vec<u32>> = FxHashMap::default();
        let mut parents: Vec<(u32, i64)> = Vec::new();
        {
            let mut st = self.conn.prepare(
                "SELECT d.id, n.name, d.name, d.module, d.kind, d.flags, d.aux, d.parent, d.type_size, d.value_size,
                        d.line, d.end_line, d.type_hash, d.value_hash, d.src_bytes,
                        d.type_tree, d.value_tree, d.type_depth, d.value_depth, d.type_consts, d.value_consts
                 FROM decls d JOIN names n ON n.id = d.name
                 JOIN modules m ON m.id = d.module ORDER BY n.name, m.name",
            )?;
            let mut rs = st.query([])?;
            while let Some(r) = rs.next()? {
                let id: i64 = r.get(0)?;
                let h128 =
                    |s: Option<String>| s.and_then(|s| u128::from_str_radix(s.get(..32)?, 16).ok());
                let line: Option<i64> = r.get(10)?;
                let end: Option<i64> = r.get(11)?;
                let int = |i: usize| -> rusqlite::Result<i64> {
                    Ok(r.get::<_, Option<i64>>(i)?.unwrap_or(0))
                };
                let d = Decl {
                    name: r.get(1)?,
                    kind: Kind::parse(&r.get::<_, String>(4)?).unwrap_or(Kind::External),
                    module: mod_ids.get(&r.get::<_, i64>(3)?).copied(),
                    flags: r.get::<_, i64>(5)? as u16,
                    aux: r
                        .get::<_, Option<String>>(6)?
                        .and_then(|s| aux::AuxKind::parse(&s)),
                    parent: None,
                    ctor_of: None,
                    type_size: int(8)? as u32,
                    value_size: int(9)? as u32,
                    lines: line.zip(end).map(|(a, b)| (a as u32, b as u32)),
                    src_bytes: r.get::<_, Option<i64>>(14)?.map(|b| b as u32),
                    sizes: Sizes {
                        type_tree: int(15)? as u64,
                        value_tree: int(16)? as u64,
                        type_depth: int(17)? as u32,
                        value_depth: int(18)? as u32,
                        type_consts: int(19)? as u32,
                        value_consts: int(20)? as u32,
                    },
                    type_hash: h128(r.get(12)?),
                    value_hash: h128(r.get(13)?),
                };
                let i = g.add_decl(d);
                ids.decls.push(Some(id));
                decl_ids.insert(id, i);
                by_name.entry(r.get(2)?).or_default().push(i);
                if let Some(p) = r.get::<_, Option<i64>>(7)? {
                    parents.push((i, p));
                }
            }
        }
        for (i, p) in parents {
            g.decls[i as usize].parent = decl_ids.get(&p).copied();
        }
        for (s, t, exported, meta, all) in rows(
            &self.conn,
            "SELECT src, dst, exported, meta, import_all FROM imports",
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                ))
            },
        )? {
            if let (Some(&s), Some(&t)) = (mod_ids.get(&s), mod_ids.get(&t)) {
                g.imports.push((
                    s,
                    t,
                    ImportKind {
                        exported,
                        meta,
                        all,
                    },
                ));
            }
        }
        for (s, t) in rows(&self.conn, "SELECT module, used FROM extra_mod_uses", |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
        })? {
            if let (Some(&s), Some(&t)) = (mod_ids.get(&s), mod_ids.get(&t)) {
                g.extra_mod_uses.push((s, t));
            }
        }
        // Edges: resolve target names; unknown names become externals.
        let mut raw: Vec<(u32, i64, u8)> = Vec::new();
        {
            let mut st = self.conn.prepare("SELECT src, dst, kind FROM edges")?;
            let mut rs = st.query([])?;
            while let Some(r) = rs.next()? {
                let Some(&s) = decl_ids.get(&r.get::<_, i64>(0)?) else {
                    continue;
                };
                raw.push((s, r.get(1)?, r.get::<_, i64>(2)? as u8));
            }
        }
        {
            let mut name_of = self.conn.prepare("SELECT name FROM names WHERE id = ?1")?;
            let mut missing: Vec<i64> = raw
                .iter()
                .map(|e| e.1)
                .filter(|t| !by_name.contains_key(t))
                .collect();
            missing.sort_unstable();
            missing.dedup();
            for t in missing {
                let name: String = name_of.query_row([t], |r| r.get(0))?;
                let i = g.add_decl(Decl::external(name));
                ids.decls.push(None);
                by_name.insert(t, vec![i]);
            }
        }
        let mut resolver = Resolver::new(&g);
        let edges: Vec<Edge> = raw
            .into_iter()
            .filter_map(|(s, t, k)| {
                let cands = &by_name[&t];
                let dst = if cands.len() == 1 {
                    cands[0]
                } else {
                    resolver.resolve(&g, s, cands)
                };
                Some(Edge {
                    src: s,
                    dst,
                    kind: EdgeKind::from_code(k)?,
                })
            })
            .collect();
        g.edges = edges;
        // Constructors' inductives, for folding.
        let ctor_of: Vec<(u32, u32)> = g
            .edges
            .iter()
            .filter(|e| e.kind == EdgeKind::Induct && g.decls[e.src as usize].kind == Kind::Ctor)
            .map(|e| (e.src, e.dst))
            .collect();
        for (c, i) in ctor_of {
            g.decls[c as usize].ctor_of = Some(i);
        }
        Ok((g, ids))
    }

    /// Stores an analysis's output under a *scope* (a name for the filtered
    /// view it ran on): metrics are appended (history, by run); per-node
    /// scores and groups replace the previous ones of that analysis and scope.
    #[allow(clippy::too_many_arguments)]
    pub fn write_analysis(
        &mut self,
        ids: &Ids,
        run: i64,
        scope: &str,
        analysis: &str,
        params: &str,
        filter: &str,
        out: &Output,
    ) -> Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut st = tx.prepare(
                "INSERT INTO analysis_results(run, scope, analysis, params, filter, metric, value)
                 VALUES(?1,?2,?3,?4,?5,?6,?7)",
            )?;
            for (m, v) in &out.metrics {
                st.execute(params![run, scope, analysis, params, filter, m, v])?;
            }
            for t in ["analysis_decl", "analysis_module", "analysis_groups"] {
                tx.execute(
                    &format!("DELETE FROM {t} WHERE scope = ?1 AND analysis = ?2"),
                    [scope, analysis],
                )?;
            }
            let mut st = tx.prepare(
                "INSERT INTO analysis_decl(scope, analysis, metric, decl, value) VALUES(?1,?2,?3,?4,?5)",
            )?;
            for (metric, rows) in &out.decl_scores {
                for (d, v) in rows {
                    if let Some(id) = ids.decls[*d as usize] {
                        st.execute(params![scope, analysis, metric, id, v])?;
                    }
                }
            }
            let mut st = tx.prepare(
                "INSERT INTO analysis_module(scope, analysis, metric, module, value) VALUES(?1,?2,?3,?4,?5)",
            )?;
            for (metric, rows) in &out.module_scores {
                for (m, v) in rows {
                    if let Some(id) = ids.mods[*m as usize] {
                        st.execute(params![scope, analysis, metric, id, v])?;
                    }
                }
            }
            let mut st = tx.prepare(
                "INSERT INTO analysis_groups(scope, analysis, kind, grp, member, value) VALUES(?1,?2,?3,?4,?5,?6)",
            )?;
            for (k, grp, member, v) in &out.groups {
                st.execute(params![scope, analysis, k, grp, member, v])?;
            }
        }
        tx.commit()?;
        Ok(())
    }
}

/// Picks, among the declarations of one name, the one an edge's source
/// sees: one of its own module, else one of a module it imports
/// (transitively), else the first.
pub struct Resolver {
    /// Importers of each module.
    rev: Vec<Vec<ModId>>,
    /// Transitive importers (and itself) of a module, as a bit set.
    seen_by: FxHashMap<ModId, Vec<u64>>,
}

impl Resolver {
    #[doc = "Construct an instance from the supplied inputs."]
    pub fn new(g: &Graph) -> Resolver {
        let mut rev = vec![Vec::new(); g.modules.len()];
        for &(s, t, _) in &g.imports {
            rev[t as usize].push(s);
        }
        Resolver {
            rev,
            seen_by: FxHashMap::default(),
        }
    }

    /// Whether module `from` is `m` or imports it, transitively.
    pub fn sees(&mut self, from: ModId, m: ModId) -> bool {
        if from == m {
            return true;
        }
        let rev = &self.rev;
        let bits = self.seen_by.entry(m).or_insert_with(|| {
            let mut bits = vec![0u64; rev.len().div_ceil(64)];
            let mut stack = vec![m];
            bits[m as usize / 64] |= 1 << (m % 64);
            while let Some(x) = stack.pop() {
                for &y in &rev[x as usize] {
                    if bits[y as usize / 64] & (1 << (y % 64)) == 0 {
                        bits[y as usize / 64] |= 1 << (y % 64);
                        stack.push(y);
                    }
                }
            }
            bits
        });
        bits[from as usize / 64] & (1 << (from % 64)) != 0
    }

    #[doc = "Choose the candidate declaration visible to the source declaration."]
    pub fn resolve(&mut self, g: &Graph, src: u32, cands: &[u32]) -> u32 {
        let Some(sm) = g.decls[src as usize].module else {
            return cands[0];
        };
        let module = |d: u32| g.decls[d as usize].module;
        if let Some(&d) = cands.iter().find(|&&d| module(d) == Some(sm)) {
            return d;
        }
        for &d in cands {
            if let Some(m) = module(d)
                && self.sees(sm, m)
            {
                return d;
            }
        }
        cands[0]
    }
}
