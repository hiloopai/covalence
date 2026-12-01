//! SQLite intermediate representation (lane b). Schema: `tools/clif-lean/schema.sql`.
//!
//! The emitters (lane c) read only from this database, following the knowledge-pipeline
//! convention (raw → JSON → SQLite → Lean; docs/KnowledgePipeline.md).
//!
//! `build` fills a fresh database from `vendor/colore/` and its `manifest.json`: one `file` row
//! per manifest entry (vendored or not), and for each vendored file its parse outcome, texts,
//! imports, sentences, diagnostics and inferred symbols; then one `relation` row (status
//! `declared`) per file under a `mappings/`, `interprets/`, `definitions/`, `consistency/` or
//! `theorems/` directory.

use covalence_lib_error::miette;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use miette::{IntoDiagnostic, Result, WrapErr, miette};
use rusqlite::{Connection, OptionalExtension, params};

use crate::ast::{Arg, Binding, DiagnosticKind, Document, Item, Sentence, Term, Text};
use crate::iri;
use crate::printer;

/// The schema, applied to a fresh database.
pub const SCHEMA: &str = include_str!("../schema.sql");

/// Open (or create) a database and apply the schema if it is empty.
pub fn open(path: Option<&Path>) -> Result<Connection> {
    let conn = match path {
        Some(p) => Connection::open(p)
            .into_diagnostic()
            .wrap_err_with(|| format!("open {}", p.display()))?,
        None => Connection::open_in_memory().into_diagnostic()?,
    };
    conn.execute_batch("PRAGMA foreign_keys = ON;")
        .into_diagnostic()?;
    let tables: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type = 'table'",
            [],
            |r| r.get(0),
        )
        .into_diagnostic()?;
    if tables == 0 {
        conn.execute_batch(SCHEMA)
            .into_diagnostic()
            .wrap_err("apply schema")?;
    }
    Ok(conn)
}

/// A `.clif` file seen at the pinned commit, with its licence classification.
pub struct FileRow<'a> {
    pub path: &'a str,
    pub sha256: &'a str,
    pub size: u64,
    pub licence: Option<&'a str>,
    pub vendored: bool,
}

/// Insert a file row.
pub fn insert_file(conn: &Connection, row: &FileRow<'_>) -> Result<()> {
    let family = iri::family(row.path).unwrap_or("");
    conn.execute(
        "INSERT INTO file (path, sha256, size, family, licence, vendored) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![row.path, row.sha256, row.size as i64, family, row.licence, row.vendored as i64],
    )
    .into_diagnostic()
    .wrap_err_with(|| format!("insert file {}", row.path))?;
    Ok(())
}

/// A short tag for a diagnostic kind and its detail.
pub fn diagnostic_tag(kind: &DiagnosticKind) -> (&'static str, Option<String>) {
    match kind {
        DiagnosticKind::ItemsAfterText => ("items_after_text", None),
        DiagnosticKind::UnbalancedParens => ("unbalanced_parens", None),
        DiagnosticKind::MisspeltKeyword { found, read_as } => (
            "misspelt_keyword",
            Some(format!("{found} read as {read_as}")),
        ),
        DiagnosticKind::FreeSeqMarker { marker } => ("free_seq_marker", Some(marker.clone())),
        DiagnosticKind::TypographicQuotes => ("typographic_quotes", None),
        DiagnosticKind::Other(s) => ("other", Some(s.clone())),
    }
}

/// Whether a sentence uses no sequence markers.
pub fn first_order(s: &Sentence) -> bool {
    fn args(a: &[Arg]) -> bool {
        a.iter().all(|x| match x {
            Arg::Term(t) => term(t),
            Arg::SeqMarker(_) => false,
        })
    }
    fn term(t: &Term) -> bool {
        match t {
            Term::App { head, args: a } => term(head) && args(a),
            _ => true,
        }
    }
    match s {
        Sentence::Atom { head, args: a, .. } => term(head) && args(a),
        Sentence::Eq { lhs, rhs, .. } => term(lhs) && term(rhs),
        Sentence::And { conjuncts: v, .. } | Sentence::Or { disjuncts: v, .. } => {
            v.iter().all(first_order)
        }
        Sentence::Not { body, .. } | Sentence::Commented { body, .. } => first_order(body),
        Sentence::If {
            antecedent: a,
            consequent: b,
            ..
        }
        | Sentence::Iff { lhs: a, rhs: b, .. } => first_order(a) && first_order(b),
        Sentence::Forall { bindings, body, .. } | Sentence::Exists { bindings, body, .. } => {
            bindings.iter().all(|b| match b {
                Binding::SeqMarker(_) => false,
                Binding::Restricted { sort, .. } => term(sort),
                Binding::Name(_) => true,
            }) && first_order(body)
        }
    }
}

/// One inferred symbol use: `(name, role, arity)`, roles as in the `symbol` table.
type SymbolUse = (String, &'static str, Option<i64>);

/// Free-name uses of a sentence (bound names excluded). `fn_var`/`rel_var` are function and
/// relation uses with a sequence-marker argument (variadic; arity `NULL`).
///
/// This is lane b's own inference for the `symbol` table; the shallow emitter's inference
/// (`emit::symbols::infer`, lane c) is authoritative for the generated Lean.
fn symbol_uses(s: &Sentence, bound: &mut Vec<String>, out: &mut BTreeSet<SymbolUse>) {
    fn variadic(a: &[Arg]) -> bool {
        a.iter().any(|x| matches!(x, Arg::SeqMarker(_)))
    }
    fn arity(a: &[Arg]) -> Option<i64> {
        if variadic(a) {
            None
        } else {
            Some(a.len() as i64)
        }
    }
    fn args(a: &[Arg], bound: &[String], out: &mut BTreeSet<SymbolUse>) {
        for x in a {
            if let Arg::Term(t) = x {
                term(t, bound, out);
            }
        }
    }
    fn head(h: &Term, a: &[Arg], is_rel: bool, bound: &[String], out: &mut BTreeSet<SymbolUse>) {
        match h {
            Term::Name(n) if !bound.contains(n) => {
                let role = match (is_rel, variadic(a)) {
                    (true, false) => "rel",
                    (true, true) => "rel_var",
                    (false, false) => "fn",
                    (false, true) => "fn_var",
                };
                out.insert((n.clone(), role, arity(a)));
            }
            Term::Name(_) | Term::Quoted(_) | Term::Numeral(_) => {}
            Term::App { .. } => term(h, bound, out),
        }
        args(a, bound, out);
    }
    fn term(t: &Term, bound: &[String], out: &mut BTreeSet<SymbolUse>) {
        match t {
            Term::Name(n) if !bound.contains(n) => {
                out.insert((n.clone(), "const", None));
            }
            Term::App { head: h, args: a } => head(h, a, false, bound, out),
            _ => {}
        }
    }
    match s {
        Sentence::Atom {
            head: h, args: a, ..
        } => head(h, a, true, bound, out),
        Sentence::Eq { lhs, rhs, .. } => {
            term(lhs, bound, out);
            term(rhs, bound, out);
        }
        Sentence::And { conjuncts: v, .. } | Sentence::Or { disjuncts: v, .. } => {
            v.iter().for_each(|s| symbol_uses(s, bound, out))
        }
        Sentence::Not { body, .. } | Sentence::Commented { body, .. } => {
            symbol_uses(body, bound, out)
        }
        Sentence::If {
            antecedent: a,
            consequent: b,
            ..
        }
        | Sentence::Iff { lhs: a, rhs: b, .. } => {
            symbol_uses(a, bound, out);
            symbol_uses(b, bound, out);
        }
        Sentence::Forall { bindings, body, .. } | Sentence::Exists { bindings, body, .. } => {
            let n = bound.len();
            for b in bindings {
                match b {
                    Binding::Name(x) | Binding::SeqMarker(x) => bound.push(x.clone()),
                    Binding::Restricted { name, sort } => {
                        // `(x T)` asserts `(T x)`: a unary relation use of `T`.
                        match sort {
                            Term::Name(t) if !bound.contains(t) => {
                                out.insert((t.clone(), "rel", Some(1)));
                            }
                            _ => term(sort, bound, out),
                        }
                        bound.push(name.clone());
                    }
                }
            }
            symbol_uses(body, bound, out);
            bound.truncate(n);
        }
    }
}

/// The Lean field name of a symbol use: the name itself when it is a plain Lean identifier,
/// otherwise in «guillemets»; suffixed `_<arity>` (or `_var` for variadic uses) when the name
/// has several uses. Mirrors the scheme of `emit::mangle` (lane c), which is authoritative.
fn lean_name(name: &str, role: &str, arity: Option<i64>, unique: bool) -> String {
    let base = if unique {
        name.to_string()
    } else {
        match (role, arity) {
            ("const", _) => format!("{name}_0"),
            (_, Some(n)) => format!("{name}_{n}"),
            _ => format!("{name}_var"),
        }
    };
    const KEYWORDS: &[&str] = &[
        "abbrev",
        "at",
        "by",
        "def",
        "do",
        "else",
        "end",
        "example",
        "fun",
        "have",
        "if",
        "import",
        "in",
        "instance",
        "let",
        "match",
        "namespace",
        "open",
        "section",
        "show",
        "structure",
        "then",
        "theorem",
        "variable",
        "where",
        "with",
        "from",
        "class",
        "deriving",
        "extends",
        "for",
        "forall",
        "exists",
        "mut",
        "return",
        "unless",
        "universe",
        "axiom",
        "Type",
        "Prop",
        "Sort",
        "this",
        "macro",
        "syntax",
        "partial",
        "private",
        "protected",
        "noncomputable",
    ];
    let plain = base
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && base
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '\'')
        && !KEYWORDS.contains(&base.as_str());
    if plain {
        base
    } else {
        format!("«{}»", base.replace('«', "<").replace('»', ">"))
    }
}

/// Context while flattening items into rows.
struct Rows {
    text_id: i64,
    sentence: i64,
    import: i64,
    symbols: BTreeSet<SymbolUse>,
    modules: BTreeSet<String>,
    pending_comment: Option<String>,
}

fn insert_items(
    conn: &Connection,
    items: &[Item],
    module: Option<&str>,
    rows: &mut Rows,
) -> Result<()> {
    for item in items {
        match item {
            Item::Sentence(s) => {
                let comment = match s {
                    Sentence::Commented { comment, .. } => Some(comment.clone()),
                    _ => rows.pending_comment.take(),
                };
                rows.pending_comment = None;
                rows.sentence += 1;
                let json = serde_json::to_string(s).into_diagnostic()?;
                conn.execute(
                    "INSERT INTO sentence (text_id, ordinal, module, comment, clif, json, line, first_order)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![
                        rows.text_id,
                        rows.sentence,
                        module,
                        comment,
                        printer::print_sentence(s),
                        json,
                        sentence_line(s),
                        first_order(s) as i64
                    ],
                )
                .into_diagnostic()?;
                symbol_uses(s, &mut Vec::new(), &mut rows.symbols);
            }
            Item::Imports { iri: i, .. } => {
                rows.import += 1;
                let target = iri::iri_to_path(i);
                let target: Option<String> = match target {
                    Some(t) => conn
                        .query_row("SELECT path FROM file WHERE path = ?1", [&t], |r| r.get(0))
                        .optional()
                        .into_diagnostic()?,
                    None => None,
                };
                conn.execute(
                    "INSERT INTO import (text_id, ordinal, iri, target, module) VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![rows.text_id, rows.import, i, target, module],
                )
                .into_diagnostic()?;
            }
            Item::Comment { text, .. } => rows.pending_comment = Some(text.clone()),
            Item::Module { name, items, .. } => {
                rows.modules.insert(name.clone());
                insert_items(conn, items, Some(name), rows)?;
            }
            Item::OutDiscourse { .. } | Item::Text(_) => {}
        }
    }
    Ok(())
}

fn sentence_line(s: &Sentence) -> i64 {
    let span = match s {
        Sentence::Atom { span, .. }
        | Sentence::Eq { span, .. }
        | Sentence::And { span, .. }
        | Sentence::Or { span, .. }
        | Sentence::Not { span, .. }
        | Sentence::If { span, .. }
        | Sentence::Iff { span, .. }
        | Sentence::Forall { span, .. }
        | Sentence::Exists { span, .. }
        | Sentence::Commented { span, .. } => span,
    };
    span.line as i64
}

/// Texts in preorder (top-level texts and the texts nested in them).
fn texts_preorder<'a>(texts: &'a [Text], out: &mut Vec<&'a Text>) {
    fn items<'a>(is: &'a [Item], out: &mut Vec<&'a Text>) {
        for i in is {
            match i {
                Item::Text(t) => {
                    out.push(t);
                    items(&t.items, out);
                }
                Item::Module { items: is, .. } => items(is, out),
                _ => {}
            }
        }
    }
    for t in texts {
        out.push(t);
        items(&t.items, out);
    }
}

/// Insert a parsed document: texts, imports, sentences, diagnostics, symbols.
pub fn insert_document(conn: &Connection, doc: &Document, roundtrip: bool) -> Result<()> {
    let status = if doc.diagnostics.is_empty() {
        "ok"
    } else {
        "recovered"
    };
    let ast_json = serde_json::to_string(doc).into_diagnostic()?;
    conn.execute(
        "INSERT INTO parse (path, status, error, roundtrip, ast_json) VALUES (?1, ?2, NULL, ?3, ?4)",
        params![doc.path, status, roundtrip as i64, ast_json],
    )
    .into_diagnostic()
    .wrap_err_with(|| format!("insert parse {}", doc.path))?;
    for d in &doc.diagnostics {
        let (kind, detail) = diagnostic_tag(&d.kind);
        conn.execute(
            "INSERT INTO diagnostic (path, kind, line, detail) VALUES (?1, ?2, ?3, ?4)",
            params![doc.path, kind, d.span.line as i64, detail],
        )
        .into_diagnostic()?;
    }
    let mut texts = Vec::new();
    texts_preorder(&doc.texts, &mut texts);
    for (ordinal, t) in texts.iter().enumerate() {
        conn.execute(
            "INSERT INTO text (path, iri, ordinal) VALUES (?1, ?2, ?3)",
            params![doc.path, t.name, ordinal as i64],
        )
        .into_diagnostic()?;
        let text_id = conn.last_insert_rowid();
        let mut rows = Rows {
            text_id,
            sentence: 0,
            import: 0,
            symbols: BTreeSet::new(),
            modules: BTreeSet::new(),
            pending_comment: None,
        };
        // Nested texts get their own rows; skip them here.
        insert_items(conn, &t.items, None, &mut rows)?;
        let mut uses: Vec<SymbolUse> = rows.symbols.into_iter().collect();
        uses.extend(rows.modules.into_iter().map(|m| (m, "module", None)));
        for (name, role, arity) in &uses {
            let unique = uses.iter().filter(|(n, ..)| n == name).count() == 1;
            conn.execute(
                "INSERT INTO symbol (text_id, name, role, arity, lean) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    text_id,
                    name,
                    role,
                    arity,
                    lean_name(name, role, *arity, unique)
                ],
            )
            .into_diagnostic()?;
        }
    }
    Ok(())
}

/// Record a parse failure.
pub fn insert_parse_failure(conn: &Connection, path: &str, error: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO parse (path, status, error, roundtrip, ast_json) VALUES (?1, 'failed', ?2, NULL, NULL)",
        params![path, error],
    )
    .into_diagnostic()?;
    Ok(())
}

/// Load a parsed document back from `parse.ast_json`.
pub fn load_document(conn: &Connection, path: &str) -> Result<Document> {
    let json: Option<String> = conn
        .query_row("SELECT ast_json FROM parse WHERE path = ?1", [path], |r| {
            r.get(0)
        })
        .optional()
        .into_diagnostic()?
        .ok_or_else(|| miette!("{path}: not in the parse table"))?;
    let json = json.ok_or_else(|| miette!("{path}: parse failed, no AST"))?;
    serde_json::from_str(&json)
        .into_diagnostic()
        .wrap_err_with(|| format!("{path}: decode AST"))
}

/// Paths of every successfully parsed, vendored file, sorted.
pub fn parsed_paths(conn: &Connection) -> Result<Vec<String>> {
    let mut stmt = conn
        .prepare(
            "SELECT p.path FROM parse p JOIN file f ON f.path = p.path
             WHERE p.status IN ('ok', 'recovered') AND f.vendored = 1 ORDER BY p.path",
        )
        .into_diagnostic()?;
    let rows = stmt.query_map([], |r| r.get(0)).into_diagnostic()?;
    rows.collect::<Result<_, _>>().into_diagnostic()
}

/// The declared-relation kind of a path, from its directories.
pub fn relation_kind(path: &str) -> Option<&'static str> {
    let dirs: Vec<&str> = path.split('/').collect();
    let dirs = &dirs[..dirs.len().saturating_sub(1)];
    // The innermost matching directory decides (e.g. `definitions/` under `mappings/`).
    dirs.iter().rev().find_map(|d| match *d {
        "mappings" => Some("mapping"),
        "interprets" => Some("interpretation"),
        "definitions" => Some("definition"),
        "consistency" => Some("consistency"),
        "theorems" => Some("theorem"),
        _ => None,
    })
}

/// Declared relations proved in Lean: (file, target theory IRI, Lean declaration). The Lean
/// proofs are in `Silmaril/Ontology/Colore/Relations/`.
pub const PROVED: &[(&str, &str, &str)] = &[
    (
        "ontologies/orderings/definitions/lt.clif",
        "http://colore.oor.net/orderings/quasiorder.clif",
        "Silmaril.Ontology.Colore.Relations.Orderings.Lt.equiv",
    ),
    (
        "ontologies/orderings/definitions/incomparable.clif",
        "http://colore.oor.net/orderings/quasiorder.clif",
        "Silmaril.Ontology.Colore.Relations.Orderings.Incomparable.equiv",
    ),
];

/// One `relation` row (status `declared`, or `proved` for `PROVED`) per file under a relation
/// directory. The source is
/// the file's IRI; the target is left `NULL` and the note lists the file's imports (the
/// theories the relation is about), or why none are known.
pub fn insert_relations(conn: &Connection) -> Result<usize> {
    let mut stmt = conn
        .prepare(
            "SELECT f.path, f.family, f.vendored, p.status FROM file f
             LEFT JOIN parse p ON p.path = f.path ORDER BY f.path",
        )
        .into_diagnostic()?;
    let files: Vec<(String, String, bool, Option<String>)> = stmt
        .query_map([], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)? == 1, r.get(3)?))
        })
        .into_diagnostic()?
        .collect::<Result<_, _>>()
        .into_diagnostic()?;
    let mut n = 0;
    for (path, family, vendored, status) in files {
        let Some(kind) = relation_kind(&path) else {
            continue;
        };
        let note = if !vendored {
            "not vendored: no licence header".to_string()
        } else if status.as_deref() == Some("failed") || status.is_none() {
            "parse failed".to_string()
        } else {
            let mut s = conn
                .prepare(
                    "SELECT i.iri FROM import i JOIN text t ON t.id = i.text_id
                     WHERE t.path = ?1 ORDER BY t.ordinal, i.ordinal",
                )
                .into_diagnostic()?;
            let imports: Vec<String> = s
                .query_map([&path], |r| r.get(0))
                .into_diagnostic()?
                .collect::<Result<_, _>>()
                .into_diagnostic()?;
            if imports.is_empty() {
                "no imports".to_string()
            } else {
                format!("imports: {}", imports.join(" "))
            }
        };
        let proved = PROVED.iter().find(|(p, _, _)| *p == path);
        conn.execute(
            "INSERT INTO relation (kind, family, source, target, file, status, lean_decl, note)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                kind,
                family,
                iri::path_to_iri(&path),
                proved.map(|(_, t, _)| *t),
                path,
                if proved.is_some() {
                    "proved"
                } else {
                    "declared"
                },
                proved.map(|(_, _, d)| *d),
                note
            ],
        )
        .into_diagnostic()?;
        n += 1;
    }
    Ok(n)
}

/// Every `.clif` file under `dir`, recursively, sorted.
pub fn clif_files(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d)
            .into_diagnostic()
            .wrap_err_with(|| format!("read {}", d.display()))?
        {
            let p = e.into_diagnostic()?.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|x| x == "clif") {
                out.push(p);
            }
        }
    }
    out.sort();
    Ok(out)
}

/// The COLORE-relative path of a file (from its last `ontologies/` component), or the path as
/// given when it has none.
pub fn colore_relative(path: &Path) -> String {
    let s = path.to_string_lossy().replace('\\', "/");
    match s.rfind("ontologies/") {
        Some(i) if i == 0 || s[..i].ends_with('/') => s[i..].to_string(),
        _ => s,
    }
}

/// Counts reported by `build`.
#[derive(Debug, Default)]
pub struct BuildSummary {
    pub files: usize,
    pub vendored: usize,
    pub ok: usize,
    pub recovered: usize,
    pub failed: usize,
    pub roundtrip_mismatches: usize,
    pub relations: usize,
}

/// Fill `conn` (a fresh database) from a vendor directory holding `manifest.json` and the
/// vendored files at their COLORE paths. Hash mismatches against the manifest are errors.
pub fn build(conn: &Connection, vendor_dir: &Path) -> Result<BuildSummary> {
    let manifest_path = vendor_dir.join("manifest.json");
    let manifest: serde_json::Value = serde_json::from_slice(
        &std::fs::read(&manifest_path)
            .into_diagnostic()
            .wrap_err_with(|| format!("read {}", manifest_path.display()))?,
    )
    .into_diagnostic()?;
    let files = manifest["files"]
        .as_object()
        .ok_or_else(|| miette!("manifest has no `files` map"))?;
    let mut sum = BuildSummary::default();
    conn.execute_batch("BEGIN").into_diagnostic()?;
    for (path, e) in files {
        let sha = e["sha256"]
            .as_str()
            .ok_or_else(|| miette!("{path}: no sha256"))?;
        let vendored = e["vendored"].as_bool().unwrap_or(false);
        insert_file(
            conn,
            &FileRow {
                path,
                sha256: sha,
                size: e["size"].as_u64().unwrap_or(0),
                licence: e["licence"].as_str(),
                vendored,
            },
        )?;
        sum.files += 1;
        sum.vendored += vendored as usize;
    }
    // Insert documents after all files, so imports resolve to any file row.
    for (path, e) in files {
        if !e["vendored"].as_bool().unwrap_or(false) {
            continue;
        }
        let bytes = std::fs::read(vendor_dir.join(path))
            .into_diagnostic()
            .wrap_err_with(|| format!("read vendored {path}"))?;
        let sha = crate::parser::sha256_hex(&bytes);
        if Some(sha.as_str()) != e["sha256"].as_str() {
            return Err(miette!("{path}: sha256 {sha} does not match the manifest"));
        }
        let src = String::from_utf8_lossy(&bytes);
        match crate::parser::parse_document(path, &src) {
            Ok(mut doc) => {
                doc.sha256 = sha;
                let rt = printer::roundtrips(&doc).unwrap_or(false);
                sum.roundtrip_mismatches += !rt as usize;
                if doc.diagnostics.is_empty() {
                    sum.ok += 1
                } else {
                    sum.recovered += 1
                }
                insert_document(conn, &doc, rt)?;
            }
            Err(err) => {
                sum.failed += 1;
                insert_parse_failure(conn, path, &err.to_string())?;
            }
        }
    }
    sum.relations = insert_relations(conn)?;
    conn.execute_batch("COMMIT").into_diagnostic()?;
    Ok(sum)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::parse_document;

    #[test]
    fn insert_and_load() {
        let conn = open(None).unwrap();
        let src = "(cl-text http://colore.oor.net/f/a.clif (cl-imports http://colore.oor.net/f/b.clif) (cl-comment 'c') (forall (x ...s) (if (p x ...s) (= (g x) k))) (cl-module m (q 1)))";
        let doc = parse_document("ontologies/f/definitions/a.clif", src).unwrap();
        for p in ["ontologies/f/definitions/a.clif", "ontologies/f/b.clif"] {
            insert_file(
                &conn,
                &FileRow {
                    path: p,
                    sha256: &"0".repeat(64),
                    size: 1,
                    licence: Some("CC-BY-SA-4.0"),
                    vendored: true,
                },
            )
            .unwrap();
        }
        insert_document(&conn, &doc, true).unwrap();
        assert_eq!(load_document(&conn, &doc.path).unwrap(), doc);
        assert_eq!(parsed_paths(&conn).unwrap(), vec![doc.path.clone()]);
        let target: Option<String> = conn
            .query_row("SELECT target FROM import", [], |r| r.get(0))
            .unwrap();
        assert_eq!(target.as_deref(), Some("ontologies/f/b.clif"));
        let (comment, fo): (Option<String>, i64) = conn
            .query_row(
                "SELECT comment, first_order FROM sentence WHERE ordinal = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((comment.as_deref(), fo), (Some("c"), 0));
        let mut s = conn
            .prepare("SELECT name, role, arity, lean FROM symbol ORDER BY name, role")
            .unwrap();
        let syms: Vec<(String, String, Option<i64>, String)> = s
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(
            syms,
            vec![
                ("g".into(), "fn".into(), Some(1), "g".into()),
                ("k".into(), "const".into(), None, "k".into()),
                ("m".into(), "module".into(), None, "m".into()),
                ("p".into(), "rel_var".into(), None, "p".into()),
                ("q".into(), "rel".into(), Some(1), "q".into()),
            ]
        );
        assert_eq!(insert_relations(&conn).unwrap(), 1);
        let kind: String = conn
            .query_row("SELECT kind FROM relation", [], |r| r.get(0))
            .unwrap();
        assert_eq!(kind, "definition");
    }

    #[test]
    fn relative_paths() {
        assert_eq!(
            colore_relative(Path::new("/tmp/c/ontologies/a/b.clif")),
            "ontologies/a/b.clif"
        );
        assert_eq!(
            relation_kind("ontologies/a/mappings/definitions/x.clif"),
            Some("definition")
        );
        assert_eq!(relation_kind("ontologies/a/x.clif"), None);
    }
}
