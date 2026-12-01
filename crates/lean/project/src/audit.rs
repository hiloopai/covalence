//! A repository health report, run on demand rather than in CI.
//!
//! `sil gate` answers "is this diff honest?". This answers the slower question
//! the gate cannot: what has the library accumulated? Five findings, each of
//! which implies an action and none of which fails a build — the exit status
//! is always zero, because a report that can fail is a gate, and a gate that
//! fires on a thousand-module backlog is a gate nobody runs.
//!
//! Two of the five need the elaborated environment, so `scripts/Audit.lean`
//! imports the whole library and dumps what it knows: every declaration name,
//! and the groups of declarations that share a structural key. The other three
//! are source-level and fast. `--skip duplicates --skip docs` therefore turns a
//! half-minute of Lean into milliseconds.
//!
//! Counting `sorry` needs care: the library's prose mentions the word about
//! twenty times and uses it zero times, so a grep reports twenty `sorry`s that
//! are not there. `gate::token_lines` lexes the source first.

use crate::gate;
use clap::ValueEnum;
use covalence_lib_cli::clap;
use covalence_lib_error::miette;
use miette::{IntoDiagnostic, Result, WrapErr, bail};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::Instant,
};

/// The schema version of `--format json`.
const VERSION: u32 = 1;

/// Smallest term, in distinct subterms, that a duplicate group may agree on.
///
/// Below it the agreement is an accident of the type system, not duplicated
/// work: `def haltIdx : Nat := 0` and `def Secp256k1.a : Nat := 0` have the
/// same type and the same value, and so do a hundred other literals, empty
/// lists and one-line type aliases. They are a third of the raw groups and all
/// of the noise.
const MIN_TERM_SIZE: u64 = 12;

/// Names listed inside one duplicate group before the rest are counted.
const MAX_NAMES: usize = 4;
/// Groups listed per duplicate shape in markdown.
const MAX_GROUPS: usize = 20;
/// Modules listed per area in markdown.
const MAX_MODULES: usize = 20;
/// Stale documentation references listed in markdown.
const MAX_REFERENCES: usize = 40;

#[derive(clap::Args)]
#[doc = "The args representation."]
pub struct Args {
    /// How to print the report
    #[arg(long, value_enum, default_value = "md")]
    format: Format,
    /// Write the report here instead of to standard output
    #[arg(long, short)]
    output: Option<PathBuf>,
    /// Trust `.lake` as it stands; do not build the library first
    #[arg(long)]
    no_build: bool,
    /// Leave a section out (repeatable)
    #[arg(long, value_enum)]
    skip: Vec<Section>,
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Format {
    Md,
    Json,
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Section {
    Duplicates,
    Sorries,
    Gate,
    DeadModules,
    Docs,
}

// ---------------------------------------------------------------------------
// The report
// ---------------------------------------------------------------------------

/// Declarations that agree on a term, with that term's size in distinct
/// subterms. Shared with `scripts/Audit.lean`, which produces it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Group {
    names: Vec<String>,
    size: u64,
}

/// What `scripts/Audit.lean` reports about the environment.
#[derive(Debug, Clone, Default, Deserialize)]
struct Environment {
    modules: Vec<String>,
    declarations: Vec<String>,
    same_definition: Vec<Group>,
    same_statement: Vec<Group>,
    forked_names: Vec<Group>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct Duplicates {
    /// Groups dropped by `MIN_TERM_SIZE`, so the report says what it hid.
    trivial: usize,
    /// The same type and the same value, under different names.
    same_definition: Vec<Group>,
    /// The same statement, proved twice.
    same_statement: Vec<Group>,
    /// One base name, one type, different definitions.
    forked_names: Vec<Group>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct Site {
    file: String,
    line: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct Sorries {
    total: usize,
    by_area: BTreeMap<String, usize>,
    sites: Vec<Site>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct Gate {
    violations: usize,
    allowed: usize,
    by_rule: BTreeMap<String, usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct Area {
    area: String,
    count: usize,
    modules: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct DeadModules {
    total: usize,
    reachable: usize,
    areas: Vec<Area>,
}

/// A qualified name in a docs file that no longer names anything.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct Reference {
    name: String,
    sites: Vec<Site>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct Docs {
    /// Qualified `Silmaril.*` names the docs mention at all.
    mentioned: usize,
    stale: Vec<Reference>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct Report {
    version: u32,
    revision: Option<String>,
    /// Wall-clock seconds the Lean pass took, when it ran.
    lean_seconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    duplicates: Option<Duplicates>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sorries: Option<Sorries>,
    #[serde(skip_serializing_if = "Option::is_none")]
    gate: Option<Gate>,
    #[serde(skip_serializing_if = "Option::is_none")]
    dead_modules: Option<DeadModules>,
    #[serde(skip_serializing_if = "Option::is_none")]
    docs: Option<Docs>,
}

// ---------------------------------------------------------------------------
// Markdown
// ---------------------------------------------------------------------------

/// `|` and newlines would end a table cell early.
fn cell(text: &str) -> String {
    text.replace('|', "\\|").replace('\n', " ")
}

/// `a`, `b`, `c` and however many are left.
fn names(group: &Group) -> String {
    let shown = group.names.iter().take(MAX_NAMES);
    let mut out = shown
        .map(|n| format!("`{}`", cell(n)))
        .collect::<Vec<_>>()
        .join(", ");
    if group.names.len() > MAX_NAMES {
        let _ = write!(out, " (+{})", group.names.len() - MAX_NAMES);
    }
    out
}

fn plural(n: usize, one: &str, many: &str) -> String {
    if n == 1 {
        format!("1 {one}")
    } else {
        format!("{n} {many}")
    }
}

fn group_table(out: &mut String, title: &str, why: &str, groups: &[Group]) {
    let _ = writeln!(
        out,
        "\n### {title} ({})\n",
        plural(groups.len(), "group", "groups")
    );
    let _ = writeln!(out, "{why}\n");
    if groups.is_empty() {
        out.push_str("None.\n");
        return;
    }
    out.push_str("| declarations | term size |\n| --- | --- |\n");
    for group in groups.iter().take(MAX_GROUPS) {
        let _ = writeln!(out, "| {} | {} |", names(group), group.size);
    }
    if groups.len() > MAX_GROUPS {
        let _ = writeln!(out, "\n{} more.", groups.len() - MAX_GROUPS);
    }
}

impl Report {
    fn markdown(&self) -> String {
        let mut out = String::from("# Silmaril audit\n\n");
        if let Some(revision) = &self.revision {
            let _ = writeln!(out, "`sil audit` at `{revision}`.");
        }
        if let Some(seconds) = self.lean_seconds {
            let _ = writeln!(out, "\nThe Lean pass took {seconds}s.");
        }
        out.push_str("\n| section | finding |\n| --- | --- |\n");
        for (section, finding) in self.summary() {
            let _ = writeln!(out, "| {section} | {finding} |");
        }

        if let Some(duplicates) = &self.duplicates {
            out.push_str("\n## Near-duplicate definitions\n\n");
            let _ = writeln!(
                out,
                "Terms agreeing on fewer than {MIN_TERM_SIZE} distinct subterms are \
                 literals and type aliases rather than work; {} such group{} \
                 {} left out.",
                duplicates.trivial,
                if duplicates.trivial == 1 { "" } else { "s" },
                if duplicates.trivial == 1 { "is" } else { "are" }
            );
            group_table(
                &mut out,
                "Same type and same value",
                "One of each group is dead weight: delete it, or keep one and make the \
                 others abbreviations of it.",
                &duplicates.same_definition,
            );
            group_table(
                &mut out,
                "Same statement, proved more than once",
                "Duplicated proof work. Keep the most general home and have the rest \
                 refer to it.",
                &duplicates.same_statement,
            );
            group_table(
                &mut out,
                "Forked names",
                "One base name and one type in several namespaces, with different \
                 definitions: either a deliberate parallel development or a copy that \
                 drifted. Worth a look, not a rule.",
                &duplicates.forked_names,
            );
        }

        if let Some(sorries) = &self.sorries {
            out.push_str("\n## `sorry` by area\n\n");
            if sorries.total == 0 {
                out.push_str(
                    "No `sorry` anywhere in `Silmaril/`. Comments and string literals \
                     are blanked before counting, so the library's prose about `sorry` \
                     is not counted.\n",
                );
            } else {
                out.push_str("| area | sorries |\n| --- | --- |\n");
                for (area, count) in &sorries.by_area {
                    let _ = writeln!(out, "| `Silmaril.{area}` | {count} |");
                }
                let _ = writeln!(out, "\n{} in total.", sorries.total);
            }
        }

        if let Some(gate) = &self.gate {
            out.push_str("\n## Gate violations\n\n");
            if gate.violations == 0 {
                let _ = writeln!(
                    out,
                    "`sil gate --all` is clean ({} allowed by `-- gate: allow`).",
                    gate.allowed
                );
            } else {
                out.push_str("| rule | count |\n| --- | --- |\n");
                for (rule, count) in &gate.by_rule {
                    let _ = writeln!(out, "| `{rule}` | {count} |");
                }
                let _ = writeln!(
                    out,
                    "\n{} in the whole tree, {} allowed. Run `sil gate --all` for the \
                     sites; see [AntiFaking.md](AntiFaking.md).",
                    plural(gate.violations, "violation", "violations"),
                    gate.allowed
                );
            }
        }

        if let Some(dead) = &self.dead_modules {
            out.push_str("\n## Dead modules\n\n");
            let _ = writeln!(
                out,
                "{} of {} modules under `Silmaril/` are unreachable from \
                 `Silmaril.lean`. They still build (the Lake glob takes `Silmaril.*`) \
                 but nothing imports them: either export them or delete them.",
                dead.total,
                dead.total + dead.reachable
            );
            if dead.total == 0 {
                out.push_str("None.\n");
            }
            for area in &dead.areas {
                let _ = writeln!(out, "\n### `Silmaril.{}` ({})\n", area.area, area.count);
                for module in area.modules.iter().take(MAX_MODULES) {
                    let _ = writeln!(out, "- `{}`", cell(module));
                }
                if area.count > MAX_MODULES {
                    let _ = writeln!(out, "- …and {} more.", area.count - MAX_MODULES);
                }
            }
        }

        if let Some(docs) = &self.docs {
            out.push_str("\n## Documentation referring to nothing\n\n");
            let _ = writeln!(
                out,
                "Of {} qualified `Silmaril.*` names backticked in `docs/`, {} name \
                 nothing in the environment. Module names, namespaces and field \
                 notation are not counted. Each is a rename nobody followed up: fix \
                 the prose or restore the name.\n",
                docs.mentioned,
                docs.stale.len()
            );
            if docs.stale.is_empty() {
                out.push_str("None.\n");
            } else {
                out.push_str("| name | mentioned in |\n| --- | --- |\n");
                for reference in docs.stale.iter().take(MAX_REFERENCES) {
                    let sites = reference
                        .sites
                        .iter()
                        .map(|s| format!("`{}:{}`", cell(&s.file), s.line))
                        .collect::<Vec<_>>()
                        .join(", ");
                    let _ = writeln!(out, "| `{}` | {sites} |", cell(&reference.name));
                }
                if docs.stale.len() > MAX_REFERENCES {
                    let _ = writeln!(out, "\n{} more.", docs.stale.len() - MAX_REFERENCES);
                }
            }
        }
        out
    }

    /// One line per section, for the table at the top.
    fn summary(&self) -> Vec<(&'static str, String)> {
        let mut rows = Vec::new();
        if let Some(duplicates) = &self.duplicates {
            rows.push((
                "duplicates",
                format!(
                    "{} identical, {} restated, {} forked",
                    duplicates.same_definition.len(),
                    duplicates.same_statement.len(),
                    duplicates.forked_names.len()
                ),
            ));
        }
        if let Some(sorries) = &self.sorries {
            rows.push((
                "sorries",
                if sorries.total == 0 {
                    "none".to_owned()
                } else {
                    format!("{} in {} areas", sorries.total, sorries.by_area.len())
                },
            ));
        }
        if let Some(gate) = &self.gate {
            rows.push((
                "gate",
                format!(
                    "{}, {} allowed",
                    plural(gate.violations, "violation", "violations"),
                    gate.allowed
                ),
            ));
        }
        if let Some(dead) = &self.dead_modules {
            rows.push((
                "dead modules",
                format!("{} in {} areas", dead.total, dead.areas.len()),
            ));
        }
        if let Some(docs) = &self.docs {
            rows.push(("stale docs", format!("{} names", docs.stale.len())));
        }
        rows
    }
}

// ---------------------------------------------------------------------------
// Imports and the module graph
// ---------------------------------------------------------------------------

fn word(text: &str) -> Option<(&str, &str)> {
    let text = text.trim_start();
    if text.is_empty() {
        return None;
    }
    Some(match text.find(char::is_whitespace) {
        Some(at) => (&text[..at], &text[at..]),
        None => (text, ""),
    })
}

/// The module `line` imports, if it is an import at all.
///
/// Lean's module system spells this four ways — `import M`, `public import M`,
/// `meta import M` and `import all M` — and all of them start in column zero.
/// Insisting on that is what keeps the twenty-odd docstrings whose reflowed
/// prose begins with the word "import" out of the graph.
fn import(line: &str) -> Option<&str> {
    if line.starts_with(char::is_whitespace) {
        return None;
    }
    let mut rest = line;
    loop {
        let (keyword, tail) = word(rest)?;
        rest = tail;
        match keyword {
            "public" | "meta" | "private" | "protected" => {}
            "import" => break,
            _ => return None,
        }
    }
    // `import all M` re-exports M's private declarations; M is imported either
    // way. A module genuinely called `all` has nothing after it.
    let (first, tail) = word(rest)?;
    let name = if first == "all" {
        word(tail).map_or(first, |(name, _)| name)
    } else {
        first
    };
    (!name.is_empty()).then_some(name)
}

/// Every module `source` imports, in order.
fn imports(source: &str) -> Vec<&str> {
    source.lines().filter_map(import).collect()
}

/// Modules reachable from `root` through `graph`, ignoring edges that leave it
/// (`import Mathlib.…` is not a Silmaril module).
fn reachable<'a>(graph: &BTreeMap<&'a str, Vec<&'a str>>, root: &'a str) -> BTreeSet<&'a str> {
    let mut seen = BTreeSet::new();
    let mut stack = vec![root];
    while let Some(module) = stack.pop() {
        let Some(edges) = graph.get(module) else {
            continue;
        };
        if !seen.insert(module) {
            continue;
        }
        stack.extend(edges.iter().copied());
    }
    seen
}

/// The area a module belongs to: the second component of its name, or the
/// module itself for `Silmaril` proper.
fn area(module: &str) -> &str {
    let rest = module.strip_prefix("Silmaril.").unwrap_or(module);
    rest.split('.').next().unwrap_or(rest)
}

/// Dead modules grouped by area, biggest area first.
fn by_area(dead: &BTreeSet<&str>) -> Vec<Area> {
    let mut areas: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for module in dead {
        areas
            .entry(area(module))
            .or_default()
            .push((*module).to_owned());
    }
    let mut areas: Vec<Area> = areas
        .into_iter()
        .map(|(area, modules)| Area {
            area: area.to_owned(),
            count: modules.len(),
            modules,
        })
        .collect();
    areas.sort_by(|a, b| (b.count, &a.area).cmp(&(a.count, &b.area)));
    areas
}

// ---------------------------------------------------------------------------
// Documentation references
// ---------------------------------------------------------------------------

fn name_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '\'' | '!' | '?' | '«' | '»') || !c.is_ascii()
}

/// Qualified `Silmaril.*` names inside inline code spans, with their lines.
///
/// Fenced blocks are skipped: their backticks are delimiters, not spans, and a
/// Lean snippet inside one is read by the reader as code rather than as a
/// claim that a declaration exists.
fn backticked(text: &str) -> Vec<(String, u32)> {
    let mut found = Vec::new();
    let mut fenced = false;
    for (index, line) in text.lines().enumerate() {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
            continue;
        }
        if fenced {
            continue;
        }
        // Odd-numbered pieces lie between backticks.
        for span in line.split('`').skip(1).step_by(2) {
            for token in span.split(|c: char| !name_char(c) && c != '.') {
                let token = token.trim_matches('.');
                // `Silmaril.lean` is the root file, not a declaration.
                if token.starts_with("Silmaril.") && !token.ends_with(".lean") {
                    found.push((token.to_owned(), index as u32 + 1));
                }
            }
        }
    }
    found
}

/// Whether `name` is something other than a declaration that no longer exists.
///
/// A module (`Silmaril.Wasm.V2`), a namespace (any proper prefix of a name
/// that does exist) and field notation on a real declaration
/// (`Silmaril.Foo.bar.symm`) are all legitimate things for prose to say.
///
/// Field notation is the one that must distinguish declarations from modules.
/// `Silmaril.Wasm` is a module, and accepting it as the head of a projection
/// would make every `Silmaril.Wasm.*` name in the docs resolve — which is to
/// say it would switch the check off for the largest area in the library.
fn resolves(name: &str, declarations: &BTreeSet<String>, modules: &BTreeSet<String>) -> bool {
    if declarations.contains(name) || modules.contains(name) {
        return true;
    }
    // A namespace, or a directory of modules: something below it exists.
    let below = format!("{name}.");
    let under = |set: &BTreeSet<String>| {
        set.range(below.clone()..)
            .next()
            .is_some_and(|n| n.starts_with(&below))
    };
    if under(declarations) || under(modules) {
        return true;
    }
    // Field notation: some prefix is a declaration.
    let mut prefix = name;
    while let Some((head, _)) = prefix.rsplit_once('.') {
        if declarations.contains(head) {
            return true;
        }
        prefix = head;
    }
    false
}

/// Every backticked `Silmaril.*` name in `files` that `known` does not
/// resolve, with the mention count, newest-looking first.
fn stale(
    files: &[(String, String)],
    declarations: &BTreeSet<String>,
    modules: &BTreeSet<String>,
) -> Docs {
    let mut mentioned: BTreeSet<String> = BTreeSet::new();
    let mut sites: BTreeMap<String, Vec<Site>> = BTreeMap::new();
    for (path, text) in files {
        for (name, line) in backticked(text) {
            mentioned.insert(name.clone());
            if !resolves(&name, declarations, modules) {
                sites.entry(name).or_default().push(Site {
                    file: path.clone(),
                    line,
                });
            }
        }
    }
    let mut stale: Vec<Reference> = sites
        .into_iter()
        .map(|(name, sites)| Reference { name, sites })
        .collect();
    stale.sort_by(|a, b| (b.sites.len(), &a.name).cmp(&(a.sites.len(), &b.name)));
    Docs {
        mentioned: mentioned.len(),
        stale,
    }
}

// ---------------------------------------------------------------------------
// Collecting
// ---------------------------------------------------------------------------

/// Every file under `dir` with extension `extension`, sorted, as
/// (path relative to `root`, contents).
fn sources(root: &Path, dir: &Path, extension: &str) -> Result<Vec<(String, String)>> {
    let mut paths = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(error)
                    .into_diagnostic()
                    .wrap_err_with(|| format!("could not read {}", dir.display()));
            }
        };
        for entry in entries {
            let path = entry.into_diagnostic()?.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().is_some_and(|e| e == extension) {
                paths.push(path);
            }
        }
    }
    paths.sort();
    paths
        .into_iter()
        .map(|path| {
            let text = fs::read_to_string(&path)
                .into_diagnostic()
                .wrap_err_with(|| format!("could not read {}", path.display()))?;
            let name = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            Ok((name, text))
        })
        .collect()
}

/// `Silmaril/Wasm/V2/Defs.lean` is the module `Silmaril.Wasm.V2.Defs`.
fn module_name(path: &str) -> String {
    path.trim_end_matches(".lean").replace('/', ".")
}

fn dead_modules(root: &Path) -> Result<DeadModules> {
    let mut files = sources(root, &root.join("Silmaril"), "lean")?;
    files.push((
        "Silmaril.lean".to_owned(),
        fs::read_to_string(root.join("Silmaril.lean"))
            .into_diagnostic()
            .wrap_err("could not read Silmaril.lean")?,
    ));
    let graph: BTreeMap<String, Vec<String>> = files
        .iter()
        .map(|(path, text)| {
            (
                module_name(path),
                imports(text).into_iter().map(str::to_owned).collect(),
            )
        })
        .collect();
    let borrowed: BTreeMap<&str, Vec<&str>> = graph
        .iter()
        .map(|(module, edges)| (module.as_str(), edges.iter().map(String::as_str).collect()))
        .collect();
    let live = reachable(&borrowed, "Silmaril");
    let dead: BTreeSet<&str> = borrowed
        .keys()
        .copied()
        .filter(|module| !live.contains(module))
        .collect();
    Ok(DeadModules {
        total: dead.len(),
        reachable: live.len() - 1,
        areas: by_area(&dead),
    })
}

fn sorries(root: &Path) -> Result<Sorries> {
    let mut files = sources(root, &root.join("Silmaril"), "lean")?;
    files.push((
        "Silmaril.lean".to_owned(),
        fs::read_to_string(root.join("Silmaril.lean"))
            .into_diagnostic()
            .wrap_err("could not read Silmaril.lean")?,
    ));
    let mut report = Sorries {
        total: 0,
        by_area: BTreeMap::new(),
        sites: Vec::new(),
    };
    for (path, text) in &files {
        for line in gate::token_lines(text, "sorry") {
            report.total += 1;
            *report
                .by_area
                .entry(area(&module_name(path)).to_owned())
                .or_default() += 1;
            report.sites.push(Site {
                file: path.clone(),
                line,
            });
        }
    }
    Ok(report)
}

/// `sil gate --all --format json`, summarised by rule.
///
/// Shelling out to this `sil` rather than calling in: the audit should report
/// what the command a reader can run reports, including its exit status of 1,
/// which is not a failure here.
fn violations(root: &Path) -> Result<Gate> {
    let sil = std::env::current_exe()
        .into_diagnostic()
        .wrap_err("could not find this sil binary")?;
    let output = Command::new(sil)
        .current_dir(root)
        .args(["gate", "--all", "--format", "json"])
        .output()
        .into_diagnostic()
        .wrap_err("could not run sil gate")?;
    let stdout = String::from_utf8(output.stdout)
        .into_diagnostic()
        .wrap_err("sil gate did not print UTF-8")?;
    let report: gate::Report = serde_json::from_str(&stdout)
        .into_diagnostic()
        .wrap_err("could not read sil gate's JSON")?;
    let mut by_rule: BTreeMap<String, usize> = BTreeMap::new();
    for violation in &report.violations {
        *by_rule.entry(violation.rule.to_string()).or_default() += 1;
    }
    Ok(Gate {
        violations: report.violations.len(),
        allowed: report.allowed.len(),
        by_rule,
    })
}

/// Runs `scripts/Audit.lean` and reads back what it learned.
fn environment(root: &Path, build: bool) -> Result<Environment> {
    if build {
        let status = Command::new("lake")
            .current_dir(root)
            .args(["build", "Silmaril", "audit"])
            .status()
            .into_diagnostic()
            .wrap_err("could not run lake build")?;
        if !status.success() {
            bail!("lake build failed ({status}); --no-build trusts .lake as it stands");
        }
    }
    let path = std::env::temp_dir().join(format!("sil-audit-{}.json", std::process::id()));
    let status = Command::new("lake")
        .current_dir(root)
        .args(["exe", "audit"])
        .arg(&path)
        .status()
        .into_diagnostic()
        .wrap_err("could not run lake exe audit")?;
    if !status.success() {
        bail!("scripts/Audit.lean failed ({status})");
    }
    let text = fs::read_to_string(&path)
        .into_diagnostic()
        .wrap_err_with(|| format!("could not read {}", path.display()))?;
    let _ = fs::remove_file(&path);
    serde_json::from_str(&text)
        .into_diagnostic()
        .wrap_err("could not read scripts/Audit.lean's JSON")
}

/// Drops the groups that agree on too little to be work, counting them.
fn significant(environment: &Environment) -> Duplicates {
    let keep = |groups: &[Group]| -> Vec<Group> {
        groups
            .iter()
            .filter(|g| g.size >= MIN_TERM_SIZE)
            .cloned()
            .collect()
    };
    let (same_definition, same_statement, forked_names) = (
        keep(&environment.same_definition),
        keep(&environment.same_statement),
        keep(&environment.forked_names),
    );
    let total = environment.same_definition.len()
        + environment.same_statement.len()
        + environment.forked_names.len();
    Duplicates {
        trivial: total - same_definition.len() - same_statement.len() - forked_names.len(),
        same_definition,
        same_statement,
        forked_names,
    }
}

/// The short commit, with `-dirty` when the tree has changes.
fn revision(root: &Path) -> Option<String> {
    let git = |args: &[&str]| {
        let output = Command::new("git")
            .current_dir(root)
            .args(args)
            .output()
            .ok()?;
        let text = String::from_utf8(output.stdout).ok()?.trim().to_owned();
        output.status.success().then_some(text)
    };
    let commit = git(&["rev-parse", "--short", "HEAD"]).filter(|c| !c.is_empty())?;
    let dirty = git(&["status", "--porcelain"]).is_some_and(|s| !s.is_empty());
    Some(if dirty {
        format!("{commit}-dirty")
    } else {
        commit
    })
}

#[doc = "Run this analysis on the supplied graph context."]
pub fn run(root: &Path, args: Args) -> Result<()> {
    let wanted = |section: Section| !args.skip.contains(&section);
    let lean = wanted(Section::Duplicates) || wanted(Section::Docs);
    let started = Instant::now();
    let environment = if lean {
        environment(root, !args.no_build)?
    } else {
        Environment::default()
    };
    let lean_seconds = lean.then(|| started.elapsed().as_secs());

    let docs = wanted(Section::Docs)
        .then(|| -> Result<Docs> {
            let files = sources(root, &root.join("docs"), "md")?;
            let declarations = environment.declarations.iter().cloned().collect();
            let modules = environment.modules.iter().cloned().collect();
            Ok(stale(&files, &declarations, &modules))
        })
        .transpose()?;

    let report = Report {
        version: VERSION,
        revision: revision(root),
        lean_seconds,
        duplicates: wanted(Section::Duplicates).then(|| significant(&environment)),
        sorries: wanted(Section::Sorries)
            .then(|| sorries(root))
            .transpose()?,
        gate: wanted(Section::Gate)
            .then(|| violations(root))
            .transpose()?,
        dead_modules: wanted(Section::DeadModules)
            .then(|| dead_modules(root))
            .transpose()?,
        docs,
    };

    let text = match args.format {
        Format::Md => report.markdown(),
        Format::Json => serde_json::to_string_pretty(&report).into_diagnostic()? + "\n",
    };
    match &args.output {
        Some(path) => fs::write(path, text)
            .into_diagnostic()
            .wrap_err_with(|| format!("could not write {}", path.display())),
        None => {
            print!("{text}");
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn group(size: u64, names: &[&str]) -> Group {
        Group {
            names: names.iter().map(|n| (*n).to_owned()).collect(),
            size,
        }
    }

    fn graph<'a>(
        edges: &[(&'a str, &'a str)],
        modules: &[&'a str],
    ) -> BTreeMap<&'a str, Vec<&'a str>> {
        let mut graph: BTreeMap<&str, Vec<&str>> =
            modules.iter().map(|m| (*m, Vec::new())).collect();
        for (from, to) in edges {
            graph.entry(from).or_default().push(to);
        }
        graph
    }

    #[test]
    fn reads_every_spelling_of_an_import() {
        assert_eq!(import("import Silmaril.Basic"), Some("Silmaril.Basic"));
        assert_eq!(import("public import Silmaril.A"), Some("Silmaril.A"));
        assert_eq!(import("meta import Silmaril.B"), Some("Silmaril.B"));
        assert_eq!(import("public meta import Silmaril.C"), Some("Silmaril.C"));
        assert_eq!(import("import all Silmaril.D"), Some("Silmaril.D"));
        assert_eq!(import("public import all Silmaril.E"), Some("Silmaril.E"));
    }

    #[test]
    fn ignores_prose_that_merely_begins_with_import() {
        // Reflowed docstrings put the word in column one, never column zero.
        assert_eq!(import("  import checking is over. -/"), None);
        assert_eq!(import("-- import Silmaril.A"), None);
        assert_eq!(import("def importing := 1"), None);
        assert_eq!(import(""), None);
    }

    #[test]
    fn walks_the_import_graph_from_the_root() {
        let graph = graph(
            &[
                ("Silmaril", "Silmaril.A"),
                ("Silmaril.A", "Silmaril.B"),
                ("Silmaril.B", "Silmaril.A"),
                ("Silmaril.C", "Silmaril.D"),
                ("Silmaril.A", "Mathlib.Data.Nat"),
            ],
            &[
                "Silmaril",
                "Silmaril.A",
                "Silmaril.B",
                "Silmaril.C",
                "Silmaril.D",
            ],
        );
        let live = reachable(&graph, "Silmaril");
        assert_eq!(
            live.into_iter().collect::<Vec<_>>(),
            ["Silmaril", "Silmaril.A", "Silmaril.B"]
        );
    }

    #[test]
    fn a_module_imported_only_by_a_dead_module_is_dead() {
        let modules = [
            "Silmaril",
            "Silmaril.Live",
            "Silmaril.Dead",
            "Silmaril.OnlyFromDead",
        ];
        let graph = graph(
            &[
                ("Silmaril", "Silmaril.Live"),
                ("Silmaril.Dead", "Silmaril.OnlyFromDead"),
            ],
            &modules,
        );
        let live = reachable(&graph, "Silmaril");
        let dead: Vec<&str> = modules
            .iter()
            .copied()
            .filter(|m| !live.contains(m))
            .collect();
        assert_eq!(dead, ["Silmaril.Dead", "Silmaril.OnlyFromDead"]);
    }

    #[test]
    fn groups_dead_modules_by_area_largest_first() {
        let dead: BTreeSet<&str> = [
            "Silmaril.Wasm.A",
            "Silmaril.Wasm.B",
            "Silmaril.Crypto.C",
            "Silmaril.Wasm.D",
            "Silmaril.Args",
        ]
        .into_iter()
        .collect();
        let areas = by_area(&dead);
        assert_eq!(
            areas
                .iter()
                .map(|a| (a.area.as_str(), a.count))
                .collect::<Vec<_>>(),
            [("Wasm", 3), ("Args", 1), ("Crypto", 1)]
        );
        assert_eq!(
            areas[0].modules,
            ["Silmaril.Wasm.A", "Silmaril.Wasm.B", "Silmaril.Wasm.D"]
        );
    }

    #[test]
    fn module_names_come_from_paths_and_areas_from_names() {
        assert_eq!(
            module_name("Silmaril/Wasm/V2/Defs.lean"),
            "Silmaril.Wasm.V2.Defs"
        );
        assert_eq!(module_name("Silmaril.lean"), "Silmaril");
        assert_eq!(area("Silmaril.Wasm.V2.Defs"), "Wasm");
        assert_eq!(area("Silmaril"), "Silmaril");
    }

    #[test]
    fn finds_qualified_names_in_inline_code_only() {
        let text = "\
Prose about `Silmaril.Wasm.step` and `Nat.add_comm`.
A term: `Silmaril.Foo.bar x y`.
Unticked Silmaril.Not.Backticked is ignored, and `Silmaril.lean` is a file.

```lean
theorem Silmaril.In.AFence : True := trivial
```

After the fence, `Silmaril.After.it` still counts.
";
        let found: Vec<(String, u32)> = backticked(text);
        assert_eq!(
            found,
            [
                ("Silmaril.Wasm.step".to_owned(), 1),
                ("Silmaril.Foo.bar".to_owned(), 2),
                ("Silmaril.After.it".to_owned(), 9),
            ]
        );
    }

    fn set(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|n| (*n).to_owned()).collect()
    }

    #[test]
    fn a_module_a_namespace_and_field_notation_all_resolve() {
        let declarations = set(&["Silmaril.Foo.bar"]);
        let modules = set(&["Silmaril.Wasm", "Silmaril.Wasm.V2"]);
        // The module itself, and a declaration.
        assert!(resolves("Silmaril.Wasm.V2", &declarations, &modules));
        assert!(resolves("Silmaril.Foo.bar", &declarations, &modules));
        // A namespace, and a directory of modules.
        assert!(resolves("Silmaril.Foo", &declarations, &modules));
        assert!(resolves("Silmaril.Wasm", &declarations, &modules));
        // Field notation on a declaration that exists.
        assert!(resolves("Silmaril.Foo.bar.symm", &declarations, &modules));
        // A rename nobody followed up.
        assert!(!resolves("Silmaril.Foo.baz", &declarations, &modules));
        assert!(!resolves("Silmaril.Gone", &declarations, &modules));
    }

    #[test]
    fn a_module_prefix_is_not_field_notation() {
        // `Silmaril.Wasm` is a module. Were it allowed to head a projection,
        // every stale `Silmaril.Wasm.*` name in the docs would resolve.
        let modules = set(&["Silmaril.Wasm", "Silmaril.Wasm.V2"]);
        assert!(!resolves("Silmaril.Wasm.Core3", &set(&[]), &modules));
        assert!(resolves("Silmaril.Wasm.V2", &set(&[]), &modules));
    }

    #[test]
    fn stale_references_collect_every_mention() {
        let declarations = set(&["Silmaril.Foo.bar"]);
        let files = [
            (
                "docs/A.md".to_owned(),
                "`Silmaril.Foo.old` and `Silmaril.Foo.bar`\n".to_owned(),
            ),
            (
                "docs/B.md".to_owned(),
                "also `Silmaril.Foo.old`\n`Silmaril.Only.here`\n".to_owned(),
            ),
        ];
        let docs = stale(&files, &declarations, &set(&[]));
        assert_eq!(docs.mentioned, 3);
        let names: Vec<&str> = docs.stale.iter().map(|r| r.name.as_str()).collect();
        // Most-mentioned first.
        assert_eq!(names, ["Silmaril.Foo.old", "Silmaril.Only.here"]);
        assert_eq!(docs.stale[0].sites.len(), 2);
        assert_eq!(
            docs.stale[0].sites[1],
            Site {
                file: "docs/B.md".to_owned(),
                line: 1
            }
        );
    }

    #[test]
    fn trivial_agreements_are_counted_but_not_listed() {
        let environment = Environment {
            same_definition: vec![group(40, &["a", "b"]), group(2, &["c", "d"])],
            same_statement: vec![group(MIN_TERM_SIZE, &["e", "f"])],
            forked_names: vec![group(MIN_TERM_SIZE - 1, &["g", "h"])],
            ..Environment::default()
        };
        let duplicates = significant(&environment);
        assert_eq!(duplicates.trivial, 2);
        assert_eq!(duplicates.same_definition, [group(40, &["a", "b"])]);
        assert_eq!(duplicates.same_statement.len(), 1);
        assert!(duplicates.forked_names.is_empty());
    }

    fn sample() -> Report {
        Report {
            version: VERSION,
            revision: Some("abc1234".to_owned()),
            lean_seconds: Some(31),
            duplicates: Some(Duplicates {
                trivial: 143,
                same_definition: vec![group(
                    40,
                    &[
                        "Silmaril.A.f",
                        "Silmaril.B.f",
                        "Silmaril.C.f",
                        "Silmaril.D.f",
                        "Silmaril.E.f",
                    ],
                )],
                same_statement: vec![group(18, &["Silmaril.A.thm", "Silmaril.B.thm"])],
                forked_names: Vec::new(),
            }),
            sorries: Some(Sorries {
                total: 0,
                by_area: BTreeMap::new(),
                sites: Vec::new(),
            }),
            gate: Some(Gate {
                violations: 3,
                allowed: 1,
                by_rule: [("prop-true".to_owned(), 2), ("new-axiom".to_owned(), 1)]
                    .into_iter()
                    .collect(),
            }),
            dead_modules: Some(DeadModules {
                total: 2,
                reachable: 10,
                areas: vec![Area {
                    area: "Compression".to_owned(),
                    count: 2,
                    modules: vec![
                        "Silmaril.Compression.A".to_owned(),
                        "Silmaril.Compression.B".to_owned(),
                    ],
                }],
            }),
            docs: Some(Docs {
                mentioned: 7,
                stale: vec![Reference {
                    name: "Silmaril.Foo.old".to_owned(),
                    sites: vec![Site {
                        file: "docs/A.md".to_owned(),
                        line: 12,
                    }],
                }],
            }),
        }
    }

    #[test]
    fn markdown_reports_every_section() {
        let text = sample().markdown();
        assert!(text.starts_with("# Silmaril audit\n"), "{text}");
        assert!(
            text.contains("| duplicates | 1 identical, 1 restated, 0 forked |"),
            "{text}"
        );
        assert!(text.contains("| sorries | none |"), "{text}");
        assert!(
            text.contains("| gate | 3 violations, 1 allowed |"),
            "{text}"
        );
        assert!(text.contains("| dead modules | 2 in 1 areas |"), "{text}");
        assert!(text.contains("| stale docs | 1 names |"), "{text}");
        // A group lists MAX_NAMES names and counts the rest.
        assert!(
            text.contains(
                "`Silmaril.A.f`, `Silmaril.B.f`, `Silmaril.C.f`, `Silmaril.D.f` (+1) | 40 |"
            ),
            "{text}"
        );
        assert!(text.contains("143 such groups are left out"), "{text}");
        // Zero sorries says so rather than printing an empty table.
        assert!(text.contains("No `sorry` anywhere"), "{text}");
        assert!(text.contains("| `prop-true` | 2 |"), "{text}");
        assert!(text.contains("### `Silmaril.Compression` (2)"), "{text}");
        assert!(
            text.contains("| `Silmaril.Foo.old` | `docs/A.md:12` |"),
            "{text}"
        );
        // An empty shape says "None." rather than leaving a bare heading.
        assert!(text.contains("### Forked names (0 groups)"), "{text}");
    }

    #[test]
    fn json_keeps_the_published_shape() {
        let json = serde_json::to_value(sample()).unwrap();
        assert_eq!(json["version"], 1);
        assert_eq!(json["revision"], "abc1234");
        assert_eq!(json["lean_seconds"], 31);
        assert_eq!(json["duplicates"]["same_definition"][0]["size"], 40);
        assert_eq!(
            json["duplicates"]["same_definition"][0]["names"][0],
            "Silmaril.A.f"
        );
        assert_eq!(json["duplicates"]["trivial"], 143);
        assert_eq!(json["sorries"]["total"], 0);
        assert_eq!(json["gate"]["by_rule"]["prop-true"], 2);
        assert_eq!(json["dead_modules"]["areas"][0]["area"], "Compression");
        assert_eq!(json["docs"]["stale"][0]["sites"][0]["line"], 12);
    }

    #[test]
    fn skipped_sections_are_absent_from_the_json() {
        let report = Report {
            duplicates: None,
            docs: None,
            ..sample()
        };
        let json = serde_json::to_value(&report).unwrap();
        assert!(json.get("duplicates").is_none(), "{json}");
        assert!(json.get("docs").is_none(), "{json}");
        assert!(json.get("gate").is_some(), "{json}");
        let text = report.markdown();
        assert!(!text.contains("## Near-duplicate definitions"), "{text}");
        assert!(!text.contains("| duplicates |"), "{text}");
    }

    #[test]
    fn sorry_in_prose_is_not_a_sorry() {
        let src = "\
/-- No `sorry` here, sorry. -/
def a : Nat := 1
def b : String := \"sorry\"
theorem c : True := sorry
";
        assert_eq!(gate::token_lines(src, "sorry"), [4]);
    }
}
