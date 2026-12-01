//! Coverage report (lane b): per family, files parsed / recovered / failed, round-trip status,
//! constructs used and unsupported, and (from the `emission` table, filled by lane c and the
//! prodigy batch builds) Lean emission and build status. Rendered as Markdown into
//! `docs/CommonLogicCoverage.md`.

use covalence_lib_error::miette;
use std::collections::BTreeMap;
use std::fmt::Write;

use miette::{IntoDiagnostic, Result};
use rusqlite::Connection;

use crate::ast::{Arg, Binding, Item, Sentence, Term};
use crate::db;

/// The constructs counted per family, in column order.
pub const CONSTRUCTS: &[&str] = &[
    "forall",
    "exists",
    "and",
    "or",
    "not",
    "if",
    "iff",
    "=",
    "fn-term",
    "seq-marker",
    "restricted",
    "module",
    "outdiscourse",
    "nested-text",
    "comment",
    "numeral",
    "quoted",
];

/// Occurrences of each construct (keys from `CONSTRUCTS`).
pub type Constructs = BTreeMap<&'static str, usize>;

fn bump(c: &mut Constructs, k: &'static str) {
    *c.entry(k).or_default() += 1;
}

fn count_term(t: &Term, c: &mut Constructs) {
    match t {
        Term::Name(_) => {}
        Term::Quoted(_) => bump(c, "quoted"),
        Term::Numeral(_) => bump(c, "numeral"),
        Term::App { head, args } => {
            bump(c, "fn-term");
            count_term(head, c);
            count_args(args, c);
        }
    }
}

fn count_args(args: &[Arg], c: &mut Constructs) {
    for a in args {
        match a {
            Arg::Term(t) => count_term(t, c),
            Arg::SeqMarker(_) => bump(c, "seq-marker"),
        }
    }
}

/// Count the constructs of a sentence.
pub fn count_sentence(s: &Sentence, c: &mut Constructs) {
    match s {
        Sentence::Atom { head, args, .. } => {
            count_term(head, c);
            count_args(args, c);
        }
        Sentence::Eq { lhs, rhs, .. } => {
            bump(c, "=");
            count_term(lhs, c);
            count_term(rhs, c);
        }
        Sentence::And { conjuncts: v, .. } => {
            bump(c, "and");
            v.iter().for_each(|s| count_sentence(s, c));
        }
        Sentence::Or { disjuncts: v, .. } => {
            bump(c, "or");
            v.iter().for_each(|s| count_sentence(s, c));
        }
        Sentence::Not { body, .. } => {
            bump(c, "not");
            count_sentence(body, c);
        }
        Sentence::Commented { body, .. } => {
            bump(c, "comment");
            count_sentence(body, c);
        }
        Sentence::If {
            antecedent: a,
            consequent: b,
            ..
        }
        | Sentence::Iff { lhs: a, rhs: b, .. } => {
            bump(
                c,
                if matches!(s, Sentence::If { .. }) {
                    "if"
                } else {
                    "iff"
                },
            );
            count_sentence(a, c);
            count_sentence(b, c);
        }
        Sentence::Forall { bindings, body, .. } | Sentence::Exists { bindings, body, .. } => {
            bump(
                c,
                if matches!(s, Sentence::Forall { .. }) {
                    "forall"
                } else {
                    "exists"
                },
            );
            for b in bindings {
                match b {
                    Binding::Name(_) => {}
                    Binding::SeqMarker(_) => bump(c, "seq-marker"),
                    Binding::Restricted { sort, .. } => {
                        bump(c, "restricted");
                        count_term(sort, c);
                    }
                }
            }
            count_sentence(body, c);
        }
    }
}

/// Count the constructs of a list of items.
pub fn count_items(items: &[Item], c: &mut Constructs) {
    for i in items {
        match i {
            Item::Sentence(s) => count_sentence(s, c),
            Item::Imports { .. } => {}
            Item::Comment { .. } => bump(c, "comment"),
            Item::Module { items, .. } => {
                bump(c, "module");
                count_items(items, c);
            }
            Item::OutDiscourse { .. } => bump(c, "outdiscourse"),
            Item::Text(t) => {
                bump(c, "nested-text");
                count_items(&t.items, c);
            }
        }
    }
}

#[derive(Default)]
struct Family {
    files: usize,
    vendored: usize,
    ok: usize,
    recovered: usize,
    failed: usize,
    roundtrip: usize,
    constructs: Constructs,
    /// `(emitter, status) → count`.
    emission: BTreeMap<(String, String), usize>,
    /// Unsupported-emission reasons (first line, up to the first `:` or `(`) → count.
    unsupported: BTreeMap<String, usize>,
    diagnostics: BTreeMap<String, usize>,
    relations: BTreeMap<String, usize>,
}

fn query<T, F>(conn: &Connection, sql: &str, f: F) -> Result<Vec<T>>
where
    F: FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
{
    let mut stmt = conn.prepare(sql).into_diagnostic()?;
    let rows = stmt.query_map([], f).into_diagnostic()?;
    rows.collect::<Result<_, _>>().into_diagnostic()
}

fn reason_key(reason: &str) -> String {
    let line = reason.lines().next().unwrap_or("");
    let cut = line.find([':', '(', '{']).unwrap_or(line.len());
    let key = line[..cut].trim();
    if key.is_empty() {
        "unspecified".into()
    } else {
        key.to_string()
    }
}

/// A diagnostic detail with its specifics erased (numbers become `N`), for grouping.
fn normalize_detail(d: &str) -> String {
    let mut out = String::new();
    let mut in_digits = false;
    for c in d.chars() {
        if c.is_ascii_digit() {
            if !in_digits {
                out.push('N');
            }
            in_digits = true;
        } else {
            in_digits = false;
            out.push(if c == '|' { '/' } else { c });
        }
    }
    out
}

/// `b/p/f/e/u` for one emitter: builds (complete), partial (the translation lacks items the
/// parser dropped, in the file or its import closure; built or not yet built), fails (complete
/// or partial), emitted (not yet built), unsupported.
fn emission_cell(f: &Family, emitter: &str) -> String {
    let get = |s: &str| {
        f.emission
            .get(&(emitter.to_string(), s.to_string()))
            .copied()
            .unwrap_or(0)
    };
    let partial = get("partial-builds") + get("partial-emitted");
    let fails = get("fails") + get("partial-fails");
    let total = get("builds") + partial + fails + get("emitted") + get("unsupported");
    if total == 0 {
        "–".into()
    } else {
        format!(
            "{}/{}/{}/{}/{}",
            get("builds"),
            partial,
            fails,
            get("emitted"),
            get("unsupported")
        )
    }
}

/// The emitters of a file with their statuses, e.g. `deep builds, shallow builds`.
fn emitted_as(conn: &Connection, path: &str) -> Result<String> {
    let mut stmt = conn
        .prepare("SELECT emitter, status FROM emission WHERE path = ?1 ORDER BY emitter")
        .into_diagnostic()?;
    let rows = stmt
        .query_map([path], |r| {
            Ok(format!(
                "{} {}",
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?
            ))
        })
        .into_diagnostic()?;
    let v: Vec<String> = rows.collect::<Result<_, _>>().into_diagnostic()?;
    Ok(if v.is_empty() {
        "not emitted".into()
    } else {
        v.join(", ")
    })
}

/// The "Partial translations" section: every file with items the parser dropped (each item with
/// its line and excerpt, and how the file was emitted), then the modules that are partial only
/// because a file in their import closure is.
fn partial_section(conn: &Connection, w: &mut String) -> Result<()> {
    writeln!(w, "\n## Partial translations\n").unwrap();
    writeln!(
        w,
        "The parser drops a malformed top-level item (for example `(if φ)` with one argument, or \
         `(= t)`) with a diagnostic instead of rejecting the file. Every translation of such a \
         file is **partial**: the generated module (deep, shallow and correspondence alike) lacks \
         the dropped items, its header lists them, its docstring says so, and its status in \
         `tools/clif-lean/colore-emission.tsv` is `partial-<status>`. A correspondence theorem \
         for a partial module relates the shallow structure to the deep text *as parsed*, not to \
         the full COLORE text.\n"
    )
    .unwrap();
    let pattern = format!("{}%", crate::ast::DROPPED_ITEM);
    let mut stmt = conn
        .prepare(
            "SELECT d.path, d.line, d.detail FROM diagnostic d JOIN file f ON f.path = d.path \
             WHERE f.vendored = 1 AND d.kind = 'other' AND d.detail LIKE ?1 \
             ORDER BY d.path, d.line",
        )
        .into_diagnostic()?;
    let rows: Vec<(String, i64, String)> = stmt
        .query_map([&pattern], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Option<String>>(2)?.unwrap_or_default(),
            ))
        })
        .into_diagnostic()?
        .collect::<Result<_, _>>()
        .into_diagnostic()?;
    let files: std::collections::BTreeSet<&str> = rows.iter().map(|r| r.0.as_str()).collect();
    writeln!(
        w,
        "### Files with dropped items\n\n{} vendored files, {} dropped items.\n",
        files.len(),
        rows.len()
    )
    .unwrap();
    if !rows.is_empty() {
        writeln!(
            w,
            "| file | line | dropped item | emitted as |\n|---|---:|---|---|"
        )
        .unwrap();
        let mut last = "";
        for (path, line, detail) in &rows {
            let shown = detail
                .strip_prefix(crate::ast::DROPPED_ITEM)
                .unwrap_or(detail)
                .replace('|', "\\|");
            let (file, emitted) = if path.as_str() == last {
                (String::new(), String::new())
            } else {
                (format!("`{path}`"), emitted_as(conn, path)?)
            };
            writeln!(w, "| {file} | {line} | {shown} | {emitted} |").unwrap();
            last = path;
        }
    }
    let inherited = query(
        conn,
        "SELECT path, group_concat(emitter || ' ' || status, ', '), max(partial) FROM emission \
         WHERE dropped = 0 AND partial IS NOT NULL AND status <> 'unsupported' \
         GROUP BY path ORDER BY path",
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        },
    )?;
    writeln!(
        w,
        "\n### Modules partial through their imports\n\n{} files whose own text is complete but \
         whose import closure contains a file with dropped items.\n",
        inherited.len()
    )
    .unwrap();
    if !inherited.is_empty() {
        writeln!(w, "| file | emitted as | partial |\n|---|---|---|").unwrap();
        for (path, emitted, partial) in &inherited {
            writeln!(w, "| `{path}` | {emitted} | {partial} |").unwrap();
        }
    }
    Ok(())
}

/// Render the coverage report from the database.
pub fn report(conn: &Connection) -> Result<String> {
    let mut fams: BTreeMap<String, Family> = BTreeMap::new();
    for (family, vendored, status, roundtrip, path) in query(
        conn,
        "SELECT f.family, f.vendored, p.status, p.roundtrip, f.path FROM file f
         LEFT JOIN parse p ON p.path = f.path ORDER BY f.path",
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)? == 1,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<i64>>(3)?,
                r.get::<_, String>(4)?,
            ))
        },
    )? {
        let fam = fams.entry(family).or_default();
        fam.files += 1;
        fam.vendored += vendored as usize;
        match status.as_deref() {
            Some("ok") => fam.ok += 1,
            Some("recovered") => fam.recovered += 1,
            Some("failed") => fam.failed += 1,
            _ => {}
        }
        fam.roundtrip += (roundtrip == Some(1)) as usize;
        if matches!(status.as_deref(), Some("ok" | "recovered")) {
            let doc = db::load_document(conn, &path)?;
            for t in &doc.texts {
                count_items(&t.items, &mut fam.constructs);
            }
        }
    }
    for (family, emitter, status, reason, partial, n) in query(
        conn,
        "SELECT f.family, e.emitter, e.status, e.reason, e.partial IS NOT NULL, count(*)
         FROM emission e JOIN file f ON f.path = e.path
         GROUP BY f.family, e.emitter, e.status, e.reason, e.partial IS NOT NULL",
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, bool>(4)?,
                r.get::<_, i64>(5)? as usize,
            ))
        },
    )? {
        let fam = fams.entry(family).or_default();
        // A partial translation (`emission.partial`) counts under `partial-<status>`.
        let key = if partial && status != "unsupported" {
            format!("partial-{status}")
        } else {
            status.clone()
        };
        *fam.emission.entry((emitter.clone(), key)).or_default() += n;
        if status == "unsupported" || status == "fails" {
            let key = format!(
                "{emitter} {status}: {}",
                reason_key(reason.as_deref().unwrap_or(""))
            );
            *fam.unsupported.entry(key).or_default() += n;
        }
    }
    for (family, kind, detail) in query(
        conn,
        "SELECT f.family, d.kind, d.detail FROM diagnostic d JOIN file f ON f.path = d.path",
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        },
    )? {
        let key = match (kind.as_str(), detail) {
            ("other" | "misspelt_keyword", Some(d)) => format!("{kind}: {}", normalize_detail(&d)),
            _ => kind,
        };
        *fams
            .entry(family)
            .or_default()
            .diagnostics
            .entry(key)
            .or_default() += 1;
    }
    for (family, kind, status, n) in query(
        conn,
        "SELECT family, kind, status, count(*) FROM relation GROUP BY family, kind, status",
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)? as usize,
            ))
        },
    )? {
        fams.entry(family)
            .or_default()
            .relations
            .insert(format!("{kind} {status}"), n);
    }
    let failures = query(
        conn,
        "SELECT path, error FROM parse WHERE status = 'failed' ORDER BY path",
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
    )?;
    let mismatches = query(
        conn,
        "SELECT path FROM parse WHERE status <> 'failed' AND roundtrip = 0 ORDER BY path",
        |r| r.get::<_, String>(0),
    )?;

    let total = |f: &dyn Fn(&Family) -> usize| fams.values().map(f).sum::<usize>();
    let mut out = String::new();
    let w = &mut out;
    writeln!(w, "# Common Logic: COLORE coverage\n").unwrap();
    writeln!(
        w,
        "Generated by `clif-lean coverage` (tools/clif-lean) from the database built by \
         `clif-lean db`; do not edit by hand. Design and status: [CommonLogic.md](CommonLogic.md). \
         Family names and counts describe COLORE \
         (<https://github.com/gruninger/colore>, CC BY-SA 4.0; see `vendor/colore/README.md`).\n"
    )
    .unwrap();
    writeln!(w, "## Summary\n").unwrap();
    writeln!(w, "| | count |\n|---|---:|").unwrap();
    writeln!(w, "| families | {} |", fams.len()).unwrap();
    writeln!(
        w,
        "| `.clif` files at the pinned commit | {} |",
        total(&|f| f.files)
    )
    .unwrap();
    writeln!(
        w,
        "| vendored (CC BY-SA 4.0 header) | {} |",
        total(&|f| f.vendored)
    )
    .unwrap();
    writeln!(
        w,
        "| not vendored (no licence header) | {} |",
        total(&|f| f.files - f.vendored)
    )
    .unwrap();
    writeln!(w, "| parsed cleanly | {} |", total(&|f| f.ok)).unwrap();
    writeln!(
        w,
        "| parsed with recovery (diagnostics) | {} |",
        total(&|f| f.recovered)
    )
    .unwrap();
    writeln!(w, "| failed to parse | {} |", total(&|f| f.failed)).unwrap();
    writeln!(
        w,
        "| round-trip (parse → print → parse) exact | {} |",
        total(&|f| f.roundtrip)
    )
    .unwrap();
    for emitter in ["deep", "shallow", "correspond"] {
        for status in [
            "emitted",
            "builds",
            "partial-emitted",
            "partial-builds",
            "fails",
            "partial-fails",
            "unsupported",
        ] {
            let n = total(&|f| {
                f.emission
                    .get(&(emitter.to_string(), status.to_string()))
                    .copied()
                    .unwrap_or(0)
            });
            writeln!(w, "| {emitter} Lean: {status} | {n} |").unwrap();
        }
    }
    writeln!(
        w,
        "\n`emitted` means generated but not (yet) built; `builds`/`fails` come from the prodigy \
         batch builds recorded with `clif-lean status`. A `partial-` status means the module \
         builds (or not) but does **not** translate the full COLORE text: the parser dropped \
         malformed items of its file or of a file in its import closure (see \
         [Partial translations](#partial-translations)).\n"
    )
    .unwrap();

    writeln!(w, "## Per family\n").unwrap();
    writeln!(
        w,
        "Deep, shallow and correspond columns are builds/partial/fails/emitted/unsupported: \
         complete translations that build, partial translations (built or not yet built), \
         failures, complete translations not yet built, unsupported; `–` means not emitted yet.\n"
    )
    .unwrap();
    writeln!(
        w,
        "| family | files | vendored | ok | recovered | failed | round-trip | deep | shallow | correspond |"
    )
    .unwrap();
    writeln!(w, "|---|---:|---:|---:|---:|---:|---:|---|---|---|").unwrap();
    for (name, f) in &fams {
        writeln!(
            w,
            "| {name} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
            f.files,
            f.vendored,
            f.ok,
            f.recovered,
            f.failed,
            f.roundtrip,
            emission_cell(f, "deep"),
            emission_cell(f, "shallow"),
            emission_cell(f, "correspond")
        )
        .unwrap();
    }

    writeln!(w, "\n## Constructs used\n").unwrap();
    writeln!(
        w,
        "Occurrences in the parsed vendored files of each family.\n"
    )
    .unwrap();
    write!(w, "| family |").unwrap();
    for c in CONSTRUCTS {
        write!(w, " `{c}` |").unwrap();
    }
    write!(w, "\n|---|").unwrap();
    for _ in CONSTRUCTS {
        write!(w, "---:|").unwrap();
    }
    writeln!(w).unwrap();
    let mut all = Constructs::new();
    for (name, f) in &fams {
        write!(w, "| {name} |").unwrap();
        for c in CONSTRUCTS {
            let n = f.constructs.get(c).copied().unwrap_or(0);
            *all.entry(c).or_default() += n;
            write!(w, " {n} |").unwrap();
        }
        writeln!(w).unwrap();
    }
    write!(w, "| **all** |").unwrap();
    for c in CONSTRUCTS {
        write!(w, " {} |", all.get(c).copied().unwrap_or(0)).unwrap();
    }
    writeln!(w).unwrap();

    writeln!(w, "\n## Unsupported constructs and build failures\n").unwrap();
    let any_unsupported = fams.values().any(|f| !f.unsupported.is_empty());
    if any_unsupported {
        writeln!(w, "| family | reason | modules |\n|---|---|---:|").unwrap();
        for (name, f) in &fams {
            for (reason, n) in &f.unsupported {
                writeln!(w, "| {name} | {reason} | {n} |").unwrap();
            }
        }
    } else {
        writeln!(
            w,
            "None recorded (no `unsupported` or `fails` rows in the `emission` table)."
        )
        .unwrap();
    }

    partial_section(conn, w)?;

    writeln!(w, "\n## Parser diagnostics\n").unwrap();
    writeln!(
        w,
        "Deviations from ISO CLIF that the parser recovered from (see `ast::DiagnosticKind`).\n"
    )
    .unwrap();
    if fams.values().all(|f| f.diagnostics.is_empty()) {
        writeln!(w, "None.").unwrap();
    } else {
        writeln!(w, "| family | diagnostic | count |\n|---|---|---:|").unwrap();
        for (name, f) in &fams {
            for (kind, n) in &f.diagnostics {
                writeln!(w, "| {name} | {kind} | {n} |").unwrap();
            }
        }
    }

    writeln!(w, "\n## Parse failures and round-trip mismatches\n").unwrap();
    if failures.is_empty() && mismatches.is_empty() {
        writeln!(w, "None.").unwrap();
    } else {
        for (path, err) in &failures {
            writeln!(
                w,
                "- parse failure: `{path}`: {}",
                err.as_deref().unwrap_or("")
            )
            .unwrap();
        }
        for path in &mismatches {
            writeln!(w, "- round-trip mismatch: `{path}`").unwrap();
        }
    }

    writeln!(w, "\n## Declared relations\n").unwrap();
    writeln!(
        w,
        "Files under `mappings/`, `interprets/`, `definitions/`, `consistency/` and `theorems/` \
         (the innermost such directory decides the kind), as rows of the `relation` table.\n"
    )
    .unwrap();
    if fams.values().all(|f| f.relations.is_empty()) {
        writeln!(w, "None.").unwrap();
    } else {
        writeln!(w, "| family | relations |\n|---|---|").unwrap();
        for (name, f) in &fams {
            if f.relations.is_empty() {
                continue;
            }
            let cells: Vec<String> = f
                .relations
                .iter()
                .map(|(k, n)| format!("{n} {k}"))
                .collect();
            writeln!(w, "| {name} | {} |", cells.join(", ")).unwrap();
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{FileRow, insert_document, insert_file, insert_relations, open};
    use crate::parser::parse_document;

    #[test]
    fn renders() {
        let conn = open(None).unwrap();
        let path = "ontologies/fam/mappings/a.clif";
        insert_file(
            &conn,
            &FileRow {
                path,
                sha256: &"0".repeat(64),
                size: 1,
                licence: Some("CC-BY-SA-4.0"),
                vendored: true,
            },
        )
        .unwrap();
        let doc = parse_document(path, "(cl-text a (forall (x) (p x)))").unwrap();
        insert_document(&conn, &doc, true).unwrap();
        insert_relations(&conn).unwrap();
        conn.execute(
            "INSERT INTO emission (path, emitter, module, status, reason) VALUES (?1, 'shallow', 'M', 'unsupported', 'MixedKinds: p')",
            [path],
        )
        .unwrap();
        let r = report(&conn).unwrap();
        assert!(
            r.contains("| fam | 1 | 1 | 1 | 0 | 0 | 1 | – | 0/0/0/0/1 |"),
            "{r}"
        );
        assert!(
            r.contains("| fam | shallow unsupported: MixedKinds | 1 |"),
            "{r}"
        );
        assert!(r.contains("| fam | 1 mapping declared |"), "{r}");
    }
}
