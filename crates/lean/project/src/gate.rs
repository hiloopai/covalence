//! Anti-faking gates on a pull request's diff (#1098).
//!
//! A weak agent under pressure reaches for whatever turns the build green: a
//! theorem whose statement is `True`, a `Prop` that unfolds to `True`, a
//! hypothesis of type `False`, a fresh `axiom`, `native_decide`, or a
//! `STATUS.md` announcing a success nobody can reproduce. None of these fail
//! `lake build`, and all of them survive a quick skim of a large diff, so they
//! are checked here instead.
//!
//! Only lines *added* relative to the merge base are inspected: existing debt
//! must not block a change that does not touch it. `--all` scans the whole
//! tree instead, which is what an audit wants.
//!
//! Lean sources are lexed before any matching. The library's prose mentions
//! `sorry`, `axiom` and `native_decide` far more often than its code uses
//! them, so comments and string literals are blanked first; the blanking keeps
//! byte offsets, so a match in the lexed text points at the same place in the
//! original. Doc comments are kept aside for the `false-docstring` rule.

use clap::ValueEnum;
use covalence_lib_cli::clap;
use covalence_lib_error::miette;
use miette::{IntoDiagnostic, Result, WrapErr, bail};
use serde::{Deserialize, Serialize};
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    env,
    fmt::Write as _,
    fs,
    path::Path,
    process::Command,
};

/// The schema version of `--format json`.
const VERSION: u32 = 1;
/// The escape hatch; the text after it is the (required) reason.
const ALLOW: &str = "-- gate: allow";

/// Pinned upstream sources. Their provenance manifests, not this gate, decide
/// what may appear in them.
const VENDORED: &[&str] = &[
    "vendor/",
    "specs/wasm/component-model/reference/",
    "specs/wasm/component-model/reference-fixed/",
];

/// Extensions whose contents are binary by design (papers, test fixtures,
/// compiled artefacts the proofs are about). Anything else that is not UTF-8
/// has no business in a source tree.
const BINARY_OK: &[&str] = &[
    "a", "bin", "bz2", "der", "drisl", "elf", "gif", "gz", "ico", "jpeg", "jpg", "o", "pdf", "png",
    "so", "tar", "wasm", "woff", "woff2", "xz", "zip", "zst",
];

/// Directories of content-addressed blobs: files named by the CID of their
/// bytes, with no extension (docs/WasmAccel.md, "Store layout").
const BINARY_OK_DIRS: &[&str] = &["projects/wasm-accel/store/blobs/"];

/// Whether `path` may hold binary contents.
fn binary_ok(path: &str) -> bool {
    extension(path).is_some_and(|ext| BINARY_OK.contains(&ext))
        || BINARY_OK_DIRS.iter().any(|dir| path.starts_with(dir))
}

/// Commands that open a declaration. Listed in full (not only the ones with
/// rules) so that each declaration's extent is bounded by the next one.
const KEYWORDS: &[&str] = &[
    "theorem",
    "lemma",
    "def",
    "abbrev",
    "example",
    "instance",
    "axiom",
    "opaque",
    "structure",
    "inductive",
    "class",
];

/// Words that may precede a declaration keyword on its line.
const MODIFIERS: &[&str] = &[
    "private",
    "protected",
    "public",
    "partial",
    "unsafe",
    "noncomputable",
    "nonrec",
    "scoped",
    "local",
    "mutual",
    "deriving",
];

/// Declarations a vacuous statement or hypothesis is worth reporting in.
const PROOFS: &[&str] = &["theorem", "lemma", "example", "instance", "def", "abbrev"];

/// Claims a docstring must not make about a file that still has a `sorry`.
const CLAIMS: &[&str] = &["verified", "proved", "proven"];

#[derive(clap::Args)]
#[doc = "The args representation."]
pub struct Args {
    /// Revision to diff against (default: the pull request's target branch,
    /// else `origin/main`, else `HEAD`)
    #[arg(long)]
    base: Option<String>,
    /// Scan the whole working tree instead of a diff
    #[arg(long, conflicts_with_all = ["base", "staged"])]
    all: bool,
    /// Diff the index rather than the working tree
    #[arg(long)]
    staged: bool,
    /// How to print the report
    #[arg(long, value_enum, default_value = "text")]
    format: Format,
}

impl Args {
    /// What `sil ci` runs: the default diff, printed as text.
    pub fn ci() -> Self {
        Self {
            base: None,
            all: false,
            staged: false,
            format: Format::Text,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Format {
    Text,
    Json,
    Md,
}

/// A rule that fired on added code.
///
/// `Deserialize` is for `sil audit`, which reads this report back from
/// `sil gate --format json`. `rule` is a `Cow` so that the rules, which are
/// `&'static str` constants, cost nothing to report and still survive a
/// round trip through JSON.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Violation {
    #[doc = "The rule recorded for this value."]
    pub rule: Cow<'static, str>,
    #[doc = "The file recorded for this value."]
    pub file: String,
    #[doc = "The line recorded for this value."]
    pub line: u32,
    #[doc = "The declaration recorded for this value."]
    pub declaration: Option<String>,
    #[doc = "The message recorded for this value."]
    pub message: String,
    #[doc = "The snippet recorded for this value."]
    pub snippet: String,
}

/// A rule that fired but was waved through by `-- gate: allow <reason>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Allowed {
    #[doc = "The rule recorded for this value."]
    pub rule: Cow<'static, str>,
    #[doc = "The file recorded for this value."]
    pub file: String,
    #[doc = "The line recorded for this value."]
    pub line: u32,
    #[doc = "The reason recorded for this value."]
    pub reason: String,
    #[doc = "The snippet recorded for this value."]
    pub snippet: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[doc = "The report representation."]
pub struct Report {
    #[doc = "The version recorded for this value."]
    pub version: u32,
    #[doc = "The preferred mapping address."]
    pub base: Option<String>,
    #[doc = "The violations recorded for this value."]
    pub violations: Vec<Violation>,
    #[doc = "The allowed recorded for this value."]
    pub allowed: Vec<Allowed>,
}

impl Report {
    fn new(base: Option<String>) -> Self {
        Self {
            version: VERSION,
            base,
            violations: Vec::new(),
            allowed: Vec::new(),
        }
    }

    fn sort(&mut self) {
        self.violations
            .sort_by(|a, b| (&a.file, a.line, &a.rule).cmp(&(&b.file, b.line, &b.rule)));
        self.allowed
            .sort_by(|a, b| (&a.file, a.line, &a.rule).cmp(&(&b.file, b.line, &b.rule)));
    }

    fn text(&self) -> String {
        let mut out = String::new();
        for v in &self.violations {
            let _ = writeln!(out, "{}:{}: {}: {}", v.file, v.line, v.rule, v.message);
            if !v.snippet.is_empty() {
                let _ = writeln!(out, "    {}", v.snippet);
            }
        }
        let _ = match self.violations.len() {
            0 => writeln!(out, "sil gate: no violations{}", self.allowance()),
            1 => writeln!(out, "sil gate: 1 violation{}", self.allowance()),
            n => writeln!(out, "sil gate: {n} violations{}", self.allowance()),
        };
        out
    }

    fn allowance(&self) -> String {
        match self.allowed.len() {
            0 => String::new(),
            1 => " (1 allowed)".to_owned(),
            n => format!(" ({n} allowed)"),
        }
    }

    /// A table per rule, for pasting into a pull request comment.
    fn markdown(&self) -> String {
        let mut out = format!(
            "## `sil gate`: {}{}\n",
            match self.violations.len() {
                0 => "no violations".to_owned(),
                1 => "1 violation".to_owned(),
                n => format!("{n} violations"),
            },
            self.allowance()
        );
        if let Some(base) = &self.base {
            let _ = writeln!(out, "\nAdded lines, compared with `{base}`.");
        } else {
            out.push_str("\nWhole working tree.\n");
        }
        let mut by_rule: BTreeMap<&str, Vec<&Violation>> = BTreeMap::new();
        for v in &self.violations {
            by_rule.entry(v.rule.as_ref()).or_default().push(v);
        }
        for (rule, items) in by_rule {
            let _ = writeln!(out, "\n### `{rule}` ({})\n", items.len());
            out.push_str("| file | line | declaration | message |\n| --- | --- | --- | --- |\n");
            for v in items {
                let _ = writeln!(
                    out,
                    "| `{}` | {} | {} | {} |",
                    cell(&v.file),
                    v.line,
                    v.declaration
                        .as_deref()
                        .map_or_else(|| "—".to_owned(), |d| format!("`{}`", cell(d))),
                    cell(&v.message)
                );
            }
        }
        if !self.allowed.is_empty() {
            let _ = writeln!(out, "\n### allowed ({})\n", self.allowed.len());
            out.push_str("| file | line | rule | reason |\n| --- | --- | --- | --- |\n");
            for a in &self.allowed {
                let _ = writeln!(
                    out,
                    "| `{}` | {} | `{}` | {} |",
                    cell(&a.file),
                    a.line,
                    a.rule,
                    cell(&a.reason)
                );
            }
        }
        out
    }
}

/// Markdown tables are line-oriented: cells may not contain bars or newlines.
fn cell(text: &str) -> String {
    text.replace('|', "\\|").replace('\n', " ")
}

#[doc = "Run this analysis on the supplied graph context."]
pub fn run(root: &Path, args: Args) -> Result<()> {
    let tree = tracked(root)?;
    let mut by_lower: BTreeMap<String, Vec<&str>> = BTreeMap::new();
    for path in &tree {
        by_lower
            .entry(path.to_lowercase())
            .or_default()
            .push(path.as_str());
    }

    let (base, changes) = if args.all {
        let changes = tree
            .iter()
            .map(|path| Change {
                path: path.clone(),
                added: None,
                new: true,
            })
            .collect();
        (None, changes)
    } else {
        let base = base_revision(root, args.base.as_deref())?;
        let changes = diff(root, &base, args.staged)?;
        (Some(base), changes)
    };

    let mut report = Report::new(base);
    for change in &changes {
        if VENDORED.iter().any(|dir| change.path.starts_with(dir)) {
            continue;
        }
        let binary_ok = binary_ok(&change.path);
        let bytes = if binary_ok {
            None
        } else {
            content(root, &change.path, args.staged)?
        };
        let text = bytes
            .as_deref()
            .filter(|b| is_text(b))
            .map(|b| std::str::from_utf8(b).expect("is_text accepted it"));
        let mut scan = Scan::new(&change.path, text, change.added.as_ref());
        if change.new {
            scan.paths(binary_ok || text.is_some(), &by_lower);
        }
        if let Some(text) = text {
            scan.allowances();
            if extension(&change.path) == Some("lean") {
                scan.lean(text);
            }
        }
        scan.finish(&mut report);
    }
    report.sort();

    match args.format {
        Format::Text => print!("{}", report.text()),
        Format::Md => print!("{}", report.markdown()),
        Format::Json => println!(
            "{}",
            serde_json::to_string_pretty(&report).into_diagnostic()?
        ),
    }
    if report.violations.is_empty() {
        return Ok(());
    }
    bail!(
        "sil gate: {} violation(s) in the added lines",
        report.violations.len()
    );
}

/// A file the diff touched, with the line numbers it added.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Change {
    path: String,
    /// `None` scans every line (`--all`).
    added: Option<BTreeSet<u32>>,
    new: bool,
}

// ---------------------------------------------------------------------------
// git
// ---------------------------------------------------------------------------

fn git(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let output = Command::new("git")
        .current_dir(root)
        .args(args)
        .output()
        .into_diagnostic()
        .wrap_err_with(|| format!("could not run git {}", args.join(" ")))?;
    if !output.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(output.stdout)
}

fn exists(root: &Path, revision: &str) -> bool {
    Command::new("git")
        .current_dir(root)
        .args([
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{revision}^{{commit}}"),
        ])
        .output()
        .is_ok_and(|out| out.status.success())
}

/// The branch a pull request targets, as GitHub Actions reports it.
fn target_branch() -> Option<String> {
    env::var("GITHUB_BASE_REF")
        .ok()
        .filter(|name| !name.is_empty())
}

/// Whether `HEAD` is the merge commit `actions/checkout` builds for a pull
/// request, whose first parent is the tip of the branch being targeted.
///
/// This is how the base is found without the network. `persist-credentials`
/// is off in this repository's workflow, so git cannot authenticate to fetch
/// anything, and `actions/checkout` fetches `refs/pull/N/merge` rather than
/// the target branch -- but both of that commit's parents come with it.
fn pull_request_merge(root: &Path) -> bool {
    exists(root, "HEAD^2") && exists(root, "HEAD^1")
}

/// Fetches the target branch, as a last resort when the checkout has no merge
/// commit to read the base off. A gate that silently finds no added lines
/// because it could not resolve a base is worse than no gate, so a failure
/// here is an error rather than a shrug.
fn fetch_target(root: &Path, branch: &str) -> Result<String> {
    let reference = format!("refs/remotes/origin/{branch}");
    git(
        root,
        &[
            "fetch",
            "--no-tags",
            "--depth=200",
            "origin",
            &format!("+refs/heads/{branch}:{reference}"),
        ],
    )
    .wrap_err_with(|| {
        format!(
            "could not resolve the base branch {branch}: it is not fetched, HEAD is not a pull \
             request merge commit, and fetching it failed"
        )
    })?;
    Ok(reference)
}

/// The commit added lines are measured against: the merge base with `--base`,
/// with the pull request's target branch, with `origin/main` when it is
/// fetched, or `HEAD` in a bare checkout.
fn base_revision(root: &Path, requested: Option<&str>) -> Result<String> {
    let target = target_branch();
    let revision = match (requested, target.as_deref()) {
        (Some(revision), _) => revision.to_owned(),
        (None, Some(branch)) if exists(root, &format!("origin/{branch}")) => {
            format!("origin/{branch}")
        }
        (None, Some(_)) if pull_request_merge(root) => "HEAD^1".to_owned(),
        // On a pull request, resolving no base would mean passing vacuously.
        (None, Some(branch)) => fetch_target(root, branch)?,
        (None, None) if exists(root, "origin/main") => "origin/main".to_owned(),
        (None, None) => "HEAD".to_owned(),
    };
    if !exists(root, &revision) {
        bail!("no such revision: {revision}");
    }
    let merge_base = git(root, &["merge-base", &revision, "HEAD"])
        .ok()
        .map(|out| String::from_utf8_lossy(&out).trim().to_owned())
        .filter(|base| !base.is_empty());
    Ok(merge_base.unwrap_or(revision))
}

/// Every tracked path, which is also the tree `case-collision` compares with.
fn tracked(root: &Path) -> Result<Vec<String>> {
    let out = git(root, &["ls-files", "-z"])?;
    Ok(out
        .split(|&byte| byte == 0)
        .filter(|path| !path.is_empty())
        .map(|path| String::from_utf8_lossy(path).into_owned())
        .collect())
}

fn diff(root: &Path, base: &str, staged: bool) -> Result<Vec<Change>> {
    let mut names = vec!["diff", "--no-renames", "--name-status", "-z"];
    let mut patch = vec![
        "-c",
        "core.quotePath=false",
        "diff",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        "--no-renames",
        "-U0",
        "--src-prefix=a/",
        "--dst-prefix=b/",
    ];
    if staged {
        names.push("--cached");
        patch.push("--cached");
    }
    names.push(base);
    patch.extend([base, "--", "."]);

    let added = added_lines(&String::from_utf8_lossy(&git(root, &patch)?));
    let raw = git(root, &names)?;
    let mut fields = raw.split(|&byte| byte == 0).filter(|f| !f.is_empty());
    let mut changes = Vec::new();
    while let (Some(status), Some(path)) = (fields.next(), fields.next()) {
        if status.first() == Some(&b'D') {
            continue;
        }
        let path = String::from_utf8_lossy(path).into_owned();
        changes.push(Change {
            added: Some(added.get(&path).cloned().unwrap_or_default()),
            new: status.first() == Some(&b'A'),
            path,
        });
    }
    Ok(changes)
}

/// The new contents of `path`: the index under `--staged`, else the worktree.
fn content(root: &Path, path: &str, staged: bool) -> Result<Option<Vec<u8>>> {
    if staged {
        return Ok(git(root, &["show", &format!(":{path}")]).ok());
    }
    match fs::read(root.join(path)) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error)
            .into_diagnostic()
            .wrap_err_with(|| format!("could not read {path}")),
    }
}

/// Added line numbers per path, from `git diff -U0`.
///
/// Added text can look exactly like a diff header (`+++ b/x` is what the added
/// line `++ b/x` renders as), so headers are only recognised between a
/// `diff --git` line and that file's first hunk.
fn added_lines(patch: &str) -> BTreeMap<String, BTreeSet<u32>> {
    let mut out: BTreeMap<String, BTreeSet<u32>> = BTreeMap::new();
    let mut path: Option<String> = None;
    let mut header = false;
    let mut next = 0u32;
    for line in patch.lines() {
        if line.starts_with("diff --git ") {
            (path, header) = (None, true);
        } else if header && line.starts_with("--- ") {
            continue;
        } else if header && line.starts_with("+++ ") {
            path = destination(&line[4..]);
        } else if let Some(rest) = line.strip_prefix("@@ ") {
            header = false;
            next = hunk_start(rest).unwrap_or(0);
        } else if !header && line.starts_with('+') && next > 0 {
            if let Some(path) = &path {
                out.entry(path.clone()).or_default().insert(next);
            }
            next += 1;
        }
    }
    out
}

/// The path in a `+++ b/<path>` header, or `None` for a deleted file.
fn destination(rest: &str) -> Option<String> {
    let rest = rest.split('\t').next().unwrap_or(rest);
    let path = if rest.starts_with('"') {
        unquote(rest)?
    } else {
        rest.to_owned()
    };
    (path != "/dev/null").then(|| path.strip_prefix("b/").unwrap_or(&path).to_owned())
}

/// git quotes paths with control characters, quotes or backslashes in C style.
fn unquote(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out: Vec<u8> = Vec::new();
    let mut i = 1;
    loop {
        match *bytes.get(i)? {
            b'"' => return Some(String::from_utf8_lossy(&out).into_owned()),
            b'\\' => {
                i += 1;
                match *bytes.get(i)? {
                    b'n' => out.push(b'\n'),
                    b't' => out.push(b'\t'),
                    b'r' => out.push(b'\r'),
                    digit @ b'0'..=b'7' => {
                        let mut value = u32::from(digit - b'0');
                        for _ in 0..2 {
                            match bytes.get(i + 1) {
                                Some(next @ b'0'..=b'7') => {
                                    value = value * 8 + u32::from(next - b'0');
                                    i += 1;
                                }
                                _ => break,
                            }
                        }
                        out.push(value as u8);
                    }
                    other => out.push(other),
                }
                i += 1;
            }
            byte => {
                out.push(byte);
                i += 1;
            }
        }
    }
}

/// The first new-file line of a `@@ -a,b +c,d @@` hunk.
fn hunk_start(rest: &str) -> Option<u32> {
    let plus = rest.split_whitespace().find(|part| part.starts_with('+'))?;
    let digits = plus[1..].split(',').next()?;
    digits.parse().ok()
}

// ---------------------------------------------------------------------------
// Lexing
// ---------------------------------------------------------------------------

/// A doc comment (`/-- … -/` or `/-! … -/`) and the lines it covers.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Doc {
    start: u32,
    end: u32,
    text: String,
}

/// Lean source with comments and literals blanked, plus its doc comments.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Lexed {
    /// The same bytes as the input, with everything inside a comment or a
    /// literal replaced by a space. Newlines, and so line numbers, survive.
    code: String,
    docs: Vec<Doc>,
}

fn lex(src: &str) -> Lexed {
    let bytes = src.as_bytes();
    let starts = line_starts(src);
    let line_at = |offset: usize| starts.partition_point(|&start| start <= offset) as u32;
    // Everything is a comment until shown otherwise; code is copied back in.
    let mut code: Vec<u8> = bytes
        .iter()
        .map(|&byte| if byte == b'\n' { b'\n' } else { b' ' })
        .collect();
    let mut docs = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let previous = i.checked_sub(1).map(|at| bytes[at]);
        match bytes[i] {
            b'-' if bytes.get(i + 1) == Some(&b'-') => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'-') => {
                let doc = matches!(bytes.get(i + 2), Some(b'-' | b'!'));
                let open = if doc { 3 } else { 2 };
                let (mut depth, mut j) = (1usize, i + open);
                while j < bytes.len() && depth > 0 {
                    if bytes[j] == b'/' && bytes.get(j + 1) == Some(&b'-') {
                        depth += 1;
                        j += 2;
                    } else if bytes[j] == b'-' && bytes.get(j + 1) == Some(&b'/') {
                        depth -= 1;
                        j += 2;
                    } else {
                        j += 1;
                    }
                }
                if doc {
                    let text = i + open..j.saturating_sub(2).max(i + open);
                    docs.push(Doc {
                        start: line_at(i),
                        end: line_at(j.saturating_sub(1)),
                        text: src[text].to_owned(),
                    });
                }
                i = j;
            }
            b'"' => {
                i += 1;
                while i < bytes.len() {
                    match bytes[i] {
                        b'\\' => i += 2,
                        b'"' => {
                            i += 1;
                            break;
                        }
                        _ => i += 1,
                    }
                }
            }
            b'r' if !previous.is_some_and(identifier_byte) => {
                let mut hashes = i + 1;
                while bytes.get(hashes) == Some(&b'#') {
                    hashes += 1;
                }
                if bytes.get(hashes) == Some(&b'"') {
                    let close = format!("\"{}", "#".repeat(hashes - i - 1));
                    i = src[hashes + 1..]
                        .find(&close)
                        .map_or(bytes.len(), |at| hashes + 1 + at + close.len());
                } else {
                    code[i] = b'r';
                    i += 1;
                }
            }
            // `'` is an identifier character (`h'`), so a character literal is
            // only one when it closes immediately; `'"'` must not open a string.
            b'\'' if !previous.is_some_and(identifier_byte) && literal_end(bytes, i).is_some() => {
                i = literal_end(bytes, i).unwrap_or(i + 1);
            }
            byte => {
                code[i] = byte;
                i += 1;
            }
        }
    }
    Lexed {
        code: String::from_utf8_lossy(&code).into_owned(),
        docs,
    }
}

/// Just past the closing quote of a character literal starting at `at`.
fn literal_end(bytes: &[u8], at: usize) -> Option<usize> {
    if bytes.get(at + 1) == Some(&b'\\') {
        let end = (at + 2..bytes.len().min(at + 12)).find(|&j| bytes[j] == b'\'')?;
        return Some(end + 1);
    }
    let width = (1..=4).find(|width| bytes.get(at + 1 + width) == Some(&b'\''))?;
    std::str::from_utf8(bytes.get(at + 1..at + 1 + width)?).ok()?;
    Some(at + 2 + width)
}

fn identifier_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'\'' | b'!' | b'?') || byte >= 0x80
}

fn line_starts(src: &str) -> Vec<usize> {
    let mut starts = vec![0];
    starts.extend(src.match_indices('\n').map(|(at, _)| at + 1));
    starts
}

/// Offsets of `needle` where it is a whole token, not part of a longer name.
fn tokens(code: &str, needle: &str) -> Vec<usize> {
    let bytes = code.as_bytes();
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(at) = code[from..].find(needle).map(|at| from + at) {
        let before = at.checked_sub(1).map(|p| bytes[p]);
        let after = bytes.get(at + needle.len()).copied();
        if !before.is_some_and(|b| identifier_byte(b) || b == b'.')
            && !after.is_some_and(|b| identifier_byte(b) || b == b'.')
        {
            out.push(at);
        }
        from = at + needle.len();
    }
    out
}

/// One-based lines where `needle` is a whole token of Lean *code*: comments
/// and string literals are blanked first, so the library's prose about `sorry`
/// does not count as a `sorry`. Used by `sil audit`.
pub fn token_lines(src: &str, needle: &str) -> Vec<u32> {
    let starts = line_starts(src);
    tokens(&lex(src).code, needle)
        .into_iter()
        .map(|at| starts.partition_point(|&start| start <= at) as u32)
        .collect()
}

fn squash(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Whether bytes are source text. A NUL byte decodes as UTF-8 but is git's own
/// definition of binary, so a `.lean` file holding an ELF image is caught even
/// though its bytes happen to decode.
fn is_text(bytes: &[u8]) -> bool {
    !bytes.contains(&0) && std::str::from_utf8(bytes).is_ok()
}

fn extension(path: &str) -> Option<&str> {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.rsplit_once('.').map(|(_, ext)| ext)
}

// ---------------------------------------------------------------------------
// Declarations
// ---------------------------------------------------------------------------

/// One command, from its keyword to the start of the next one.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Decl {
    kind: &'static str,
    name: Option<String>,
    start: usize,
    /// Just past the name, where binders begin.
    rest: usize,
    end: usize,
}

/// Declarations in lexed source, found at the head of a line (after modifiers
/// and attributes), which is where Lean puts them.
fn decls(code: &str) -> Vec<Decl> {
    let mut out: Vec<Decl> = Vec::new();
    // Lean is layout-sensitive: a command starts in column 0 and everything
    // belonging to it is indented. So a declaration's extent ends at the next
    // such line, which need not be another declaration -- `end Namespace`, a
    // lone `@[simp]`, `open`, a `section` -- and before this was noticed a
    // `Prop := True` followed by `end` read as the body `True end Namespace`
    // and slipped through.
    let mut commands: Vec<usize> = Vec::new();
    let mut offset = 0;
    for line in code.split('\n') {
        if !line.is_empty() && !line.starts_with(|c: char| c.is_whitespace()) {
            commands.push(offset);
        }
        let mut at = 0;
        loop {
            let rest = &line[at..];
            at += rest.len() - rest.trim_start().len();
            let rest = &line[at..];
            if let Some(tail) = rest.strip_prefix("@[") {
                match tail.find(']') {
                    Some(close) => {
                        at += 2 + close + 1;
                        continue;
                    }
                    None => break,
                }
            }
            let word_len = rest
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(rest.len());
            let word = &rest[..word_len];
            if MODIFIERS.contains(&word) {
                at += word_len;
                continue;
            }
            let Some(kind) = KEYWORDS.iter().find(|keyword| **keyword == word) else {
                break;
            };
            let after = at + word_len;
            let gap = line[after..].len() - line[after..].trim_start().len();
            let name_at = after + gap;
            let name_len = line[name_at..]
                .find(|c: char| {
                    !(c.is_ascii_alphanumeric() || matches!(c, '_' | '\'' | '.' | '!' | '?'))
                })
                .unwrap_or(line.len() - name_at);
            let name = (name_len > 0).then(|| line[name_at..name_at + name_len].to_owned());
            out.push(Decl {
                kind,
                start: offset + at,
                rest: offset
                    + if name.is_some() {
                        name_at + name_len
                    } else {
                        after
                    },
                end: 0,
                name,
            });
            break;
        }
        offset += line.len() + 1;
    }
    for i in 0..out.len() {
        let next = out.get(i + 1).map_or(code.len(), |next| next.start);
        let after = code[..out[i].start].rfind('\n').map_or(0, |at| at + 1);
        let command = commands
            .iter()
            .copied()
            .find(|start| *start > after)
            .unwrap_or(code.len());
        out[i].end = next.min(command);
    }
    out
}

/// The binders, the stated type and the body of a declaration's text (taken
/// from just past its name), split at the top-level `:` and `:=`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Parts<'a> {
    binders: &'a str,
    ty: Option<&'a str>,
    body: Option<&'a str>,
}

fn parts(text: &str) -> Parts<'_> {
    let (mut depth, mut colon, mut assign) = (0i32, None, None);
    let mut chars = text.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        match c {
            '(' | '[' | '{' | '⟨' | '⦃' => depth += 1,
            ')' | ']' | '}' | '⟩' | '⦄' => depth -= 1,
            ':' if depth <= 0 => match chars.peek().map(|&(_, c)| c) {
                Some('=') => {
                    assign = Some(at);
                    break;
                }
                // `a :: b` is cons, not an ascription.
                Some(':') => {
                    chars.next();
                }
                _ if colon.is_none() => colon = Some(at),
                _ => {}
            },
            _ => {}
        }
    }
    let stop = assign.unwrap_or(text.len());
    Parts {
        binders: &text[..colon.unwrap_or(stop)],
        ty: colon.map(|at| &text[at + 1..stop]),
        body: assign.map(|at| &text[at + 2..]),
    }
}

/// The offset and name of a binder whose type is `False`, if there is one.
fn false_binder(binders: &str) -> Option<(usize, String)> {
    let (mut depth, mut open) = (0i32, 0usize);
    for (at, c) in binders.char_indices() {
        match c {
            '(' | '[' | '{' | '⦃' => {
                depth += 1;
                if depth == 1 {
                    open = at + c.len_utf8();
                }
            }
            ')' | ']' | '}' | '⦄' => {
                depth -= 1;
                if depth == 0 {
                    let group = &binders[open..at];
                    if let Some((name, ty)) = group.rsplit_once(':')
                        && squash(ty) == "False"
                    {
                        return Some((open, squash(name)));
                    }
                }
            }
            _ => {}
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Scanning
// ---------------------------------------------------------------------------

/// A rule that fired, before the allow-list is consulted. `line..=end` is the
/// span a `-- gate: allow` comment may sit in.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Finding {
    rule: &'static str,
    line: u32,
    end: u32,
    declaration: Option<String>,
    message: String,
    /// About the file rather than a line of it, so the added-line filter does
    /// not apply: a binary file contributes no added lines at all.
    always: bool,
}

struct Scan<'a> {
    path: &'a str,
    lines: Vec<&'a str>,
    added: Option<&'a BTreeSet<u32>>,
    findings: Vec<Finding>,
}

impl<'a> Scan<'a> {
    fn new(path: &'a str, text: Option<&'a str>, added: Option<&'a BTreeSet<u32>>) -> Self {
        Self {
            path,
            lines: text
                .map(|text| text.split('\n').collect())
                .unwrap_or_default(),
            added,
            findings: Vec::new(),
        }
    }

    fn flag(
        &mut self,
        rule: &'static str,
        line: u32,
        end: u32,
        declaration: Option<String>,
        message: String,
    ) {
        self.findings.push(Finding {
            rule,
            line,
            end,
            declaration,
            message,
            always: false,
        });
    }

    /// A rule about the path or the file as a whole.
    fn flag_file(&mut self, rule: &'static str, message: String) {
        self.findings.push(Finding {
            rule,
            line: 1,
            end: 1,
            declaration: None,
            message,
            always: true,
        });
    }

    /// Rules about the path itself, which only apply to a file being added.
    fn paths(&mut self, readable: bool, by_lower: &BTreeMap<String, Vec<&str>>) {
        let path = self.path.to_owned();
        let name = path.rsplit('/').next().unwrap_or(&path).to_owned();
        if agent_status(&path) {
            self.flag_file(
                "agent-status-file",
                format!("{name} is an agent status file; progress belongs in .sil/status.toml"),
            );
        }
        if backup(&name) {
            self.flag_file(
                "backup-file",
                format!("{name} is a backup or duplicate of another file"),
            );
        }
        if let Some(other) = by_lower
            .get(&path.to_lowercase())
            .and_then(|paths| paths.iter().find(|other| **other != path))
        {
            self.flag_file(
                "case-collision",
                format!("{name} differs from {other} only in case, which collides on a case-insensitive checkout"),
            );
        }
        if !readable {
            self.flag_file("binary-file", format!("{name} is not UTF-8 text"));
        }
    }

    /// `-- gate: allow` with nothing after it suppresses nothing and says
    /// nothing, so it is itself a violation.
    fn allowances(&mut self) {
        let empty: Vec<u32> = self
            .lines
            .iter()
            .enumerate()
            .filter(|(_, line)| allowance(line).is_some_and(str::is_empty))
            .map(|(at, _)| at as u32 + 1)
            .collect();
        for line in empty {
            self.flag(
                "missing-allow-reason",
                line,
                line,
                None,
                "`-- gate: allow` needs a reason after it".to_owned(),
            );
        }
    }

    fn lean(&mut self, src: &str) {
        let lexed = lex(src);
        let code = &lexed.code;
        let starts = line_starts(src);
        let line_at = |offset: usize| starts.partition_point(|&start| start <= offset) as u32;
        let decls = decls(code);
        let enclosing = |offset: usize| {
            decls
                .iter()
                .find(|decl| (decl.start..decl.end).contains(&offset))
                .and_then(|decl| decl.name.clone())
        };

        // A span must stop at the declaration's last non-blank byte: the gap
        // before the next declaration may hold an allow comment meant for it.
        let span_end = |from: usize, to: usize| {
            let trimmed = code[from..to].trim_end();
            line_at(from + trimmed.len().saturating_sub(1))
        };

        for decl in &decls {
            let span = (line_at(decl.start), line_at(decl.rest));
            let parts = parts(&code[decl.rest..decl.end]);
            let ty = parts.ty.map(squash).unwrap_or_default();
            let body = parts.body.map(squash).unwrap_or_default();
            let named = decl.name.clone().unwrap_or_else(|| decl.kind.to_owned());
            if decl.kind == "axiom" {
                self.flag(
                    "new-axiom",
                    span.0,
                    span_end(decl.start, decl.end),
                    decl.name.clone(),
                    format!("{named} is a new axiom: it is assumed, never proved"),
                );
            }
            if !PROOFS.contains(&decl.kind) {
                continue;
            }
            let header = decl.rest + parts.binders.len() + parts.ty.map_or(0, |t| t.len() + 1);
            if matches!(decl.kind, "theorem" | "lemma") && ty == "True" {
                self.flag(
                    "trivial-theorem",
                    span.0,
                    span_end(decl.start, header),
                    decl.name.clone(),
                    format!("{named} states `True`, which every proof satisfies"),
                );
            }
            if matches!(decl.kind, "def" | "abbrev") && ty == "Prop" && body == "True" {
                self.flag(
                    "prop-true",
                    span.0,
                    span_end(decl.start, decl.end),
                    decl.name.clone(),
                    format!("{named} is a `Prop` defined as `True`, so it holds of everything"),
                );
            }
            if let Some((at, binder)) = false_binder(parts.binders) {
                let line = line_at(decl.rest + at);
                self.flag(
                    "false-hypothesis",
                    span.0.min(line),
                    span.1.max(line),
                    decl.name.clone(),
                    format!("{named} assumes {binder} : False, so it holds vacuously"),
                );
            }
        }

        for (token, rule, why) in [
            ("native_decide", "native-decide", "the compiler and runtime"),
            ("bv_decide", "bv-decide", "an external SAT solver"),
        ] {
            for at in tokens(code, token) {
                let line = line_at(at);
                self.flag(
                    rule,
                    line,
                    line,
                    enclosing(at),
                    format!("`{token}` extends the trusted base with {why}"),
                );
            }
        }

        let sorries = !tokens(code, "sorry").is_empty() || !tokens(code, "sorryAx").is_empty();
        if sorries {
            for doc in &lexed.docs {
                if let Some(claim) = claim(&doc.text) {
                    self.flag(
                        "false-docstring",
                        doc.start,
                        doc.end,
                        None,
                        format!(
                            "the docstring claims \"{claim}\" but this file still uses `sorry`"
                        ),
                    );
                }
            }
        }
    }

    /// Drop findings outside the added lines, then split the rest by the
    /// allow-list.
    fn finish(self, report: &mut Report) {
        let Self {
            path,
            lines,
            added,
            findings,
        } = self;
        let snippet = |line: u32| {
            lines
                .get(line as usize - 1)
                .map_or(String::new(), |text| text.trim().to_owned())
        };
        for finding in findings {
            let touched = finding.always
                || added
                    .is_none_or(|set| (finding.line..=finding.end).any(|line| set.contains(&line)));
            if !touched {
                continue;
            }
            let reason = (finding.line.saturating_sub(1)..=finding.end)
                .filter_map(|line| lines.get(line.max(1) as usize - 1))
                .find_map(|text| allowance(text).filter(|reason| !reason.is_empty()));
            match reason {
                Some(reason) if finding.rule != "missing-allow-reason" => {
                    report.allowed.push(Allowed {
                        rule: finding.rule.into(),
                        file: path.to_owned(),
                        line: finding.line,
                        reason: reason.to_owned(),
                        snippet: snippet(finding.line),
                    });
                }
                _ => report.violations.push(Violation {
                    rule: finding.rule.into(),
                    file: path.to_owned(),
                    line: finding.line,
                    declaration: finding.declaration,
                    message: finding.message,
                    snippet: snippet(finding.line),
                }),
            }
        }
    }
}

/// The reason given by a `-- gate: allow <reason>` comment on this line.
fn allowance(line: &str) -> Option<&str> {
    line.find(ALLOW)
        .map(|at| line[at + ALLOW.len()..].trim_end_matches("-/").trim())
}

/// The word in a docstring that a file with a `sorry` may not claim.
fn claim(text: &str) -> Option<&'static str> {
    let lower = text.to_lowercase().replace('`', "");
    for word in CLAIMS {
        if tokens(&lower, word).iter().any(|&at| !negated(&lower, at)) {
            return Some(word);
        }
    }
    (!tokens(&lower, "sorry").is_empty() && lower.contains("no sorry")).then_some("no sorry")
}

/// "not verified", "unverified" and "to be proved" are honest, not claims.
fn negated(lower: &str, at: usize) -> bool {
    let before = squash(&lower[..at]);
    ["not", "never", "to be", "yet", "be", "being", "partially"]
        .iter()
        .any(|word| before.ends_with(word))
}

fn agent_status(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    let top = !path.contains('/');
    (top && matches!(name, "STATUS.md" | "PROGRESS.md" | "NOTES.md"))
        || name.ends_with("_STATUS.md")
        || (name != "AGENTS.md" && name.starts_with("AGENT") && name.ends_with(".md"))
        || name == ".agent-done"
        || name.ends_with(".status.json")
}

fn backup(name: &str) -> bool {
    const SUFFIXES: &[&str] = &[".bak", ".old", ".orig", ".rej", "~", ".save", ".copy"];
    SUFFIXES.iter().any(|suffix| name.ends_with(suffix)) || duplicate(name)
}

/// `Foo 2.lean`: what a file manager, or a careless agent, calls a copy.
fn duplicate(name: &str) -> bool {
    let stem = name.rsplit_once('.').map_or(name, |(stem, _)| stem);
    stem.rsplit_once(' ').is_some_and(|(head, tail)| {
        !head.is_empty() && !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Scan a Lean snippet as if every line of it had just been added.
    fn scan(src: &str) -> Report {
        added_scan(src, None)
    }

    fn added_scan(src: &str, added: Option<BTreeSet<u32>>) -> Report {
        let mut report = Report::new(None);
        let mut scan = Scan::new("T.lean", Some(src), added.as_ref());
        scan.allowances();
        scan.lean(src);
        scan.finish(&mut report);
        report.sort();
        report
    }

    fn rules(report: &Report) -> Vec<&str> {
        report.violations.iter().map(|v| v.rule.as_ref()).collect()
    }

    fn path_rules(path: &str, readable: bool, tree: &[&str]) -> Vec<String> {
        let mut by_lower: BTreeMap<String, Vec<&str>> = BTreeMap::new();
        for other in tree {
            by_lower
                .entry(other.to_lowercase())
                .or_default()
                .push(other);
        }
        let mut report = Report::new(None);
        let mut scan = Scan::new(path, None, None);
        scan.paths(readable, &by_lower);
        scan.finish(&mut report);
        report.sort();
        report
            .violations
            .iter()
            .map(|v| v.rule.to_string())
            .collect()
    }

    #[test]
    fn blanks_comments_and_literals() {
        let src = "def a := 1 -- axiom here\n\
            /- block\n   axiom -/ def b := \"axiom \\\" still\"\n\
            def c := r#\"axiom \"# ++ '\"' ++ 'λ'\n\
            def d' := 2\n";
        let code = lex(src).code;
        assert_eq!(code.len(), src.len(), "{code:?}");
        assert!(tokens(&code, "axiom").is_empty(), "{code:?}");
        // Code outside the comments and literals survives, lines and all.
        assert!(code.contains("def a := 1"));
        assert!(code.contains("def b :="));
        assert!(code.contains("def c :="));
        assert!(code.contains("def d' := 2"));
        assert_eq!(code.lines().count(), src.lines().count());
        // The quote inside `'"'` must not open a string and swallow the rest.
        assert!(code.contains("++"), "{code:?}");
    }

    #[test]
    fn keeps_doc_comments_and_nesting() {
        let lexed = lex("/-! module -/\n/-- outer /- inner -/ done -/\ndef f := 1\n/- plain -/\n");
        let texts: Vec<_> = lexed.docs.iter().map(|d| squash(&d.text)).collect();
        assert_eq!(texts, ["module", "outer /- inner -/ done"]);
        assert_eq!((lexed.docs[1].start, lexed.docs[1].end), (2, 2));
        assert!(lexed.code.contains("def f := 1"));
    }

    #[test]
    fn spans_multiple_lines() {
        let lexed = lex("/-- a\nb -/\ndef f := 1\n");
        assert_eq!((lexed.docs[0].start, lexed.docs[0].end), (1, 2));
    }

    #[test]
    fn flags_trivial_theorems() {
        let report = scan(
            "theorem a : True := trivial\n\
             lemma b (n : Nat) : True := .intro\n\
             theorem c :\n    True := by\n  trivial\n\
             theorem fine (n : Nat) : n = n := rfl\n\
             example : True := trivial\n",
        );
        assert_eq!(rules(&report), ["trivial-theorem"; 3]);
        let names: Vec<_> = report
            .violations
            .iter()
            .map(|v| v.declaration.clone().unwrap())
            .collect();
        assert_eq!(names, ["a", "b", "c"]);
        assert_eq!(report.violations[0].snippet, "theorem a : True := trivial");
        assert_eq!(report.violations[2].line, 3);
    }

    #[test]
    fn flags_prop_valued_true() {
        let report = scan(
            "def Foo : Prop := True\n\
             abbrev Safe (x : Nat) : Prop := True\n\
             def Real (n : Nat) : Prop := n = n\n\
             def NotAProp : Bool := true\n\
             theorem t : Prop := True\n",
        );
        assert_eq!(rules(&report), ["prop-true", "prop-true"]);
        assert_eq!(report.violations[1].declaration.as_deref(), Some("Safe"));
    }

    #[test]
    fn a_declaration_ends_at_the_next_command_not_the_next_declaration() {
        // Lean is layout-sensitive: anything belonging to a command is
        // indented. `end`, a lone attribute and `open` are not declarations,
        // so before this fix the body of `A` read as `True end Foo`, and the
        // rule missed every `Prop := True` written across two lines --
        // including `Silmaril.Crypto.Ed25519.verify`, a stub that accepts
        // every signature.
        let report = scan(concat!(
            "namespace Foo\n",
            "def A : Prop :=\n  True\n",
            "end Foo\n",
            "def B : Prop :=\n  True\n",
            "@[simp]\n",
            "theorem C : 1 = 1 := rfl\n",
            "def D : Prop :=\n  1 = 1\n",
            "end\n",
        ));
        assert_eq!(rules(&report), ["prop-true", "prop-true"]);
        let named: Vec<_> = report
            .violations
            .iter()
            .filter_map(|v| v.declaration.as_deref())
            .collect();
        assert_eq!(named, ["A", "B"]);
    }

    #[test]
    fn flags_false_hypotheses() {
        let report = scan(
            "theorem a (h : False) : P := h.elim\n\
             theorem b (_ : False) : P := by simp\n\
             theorem c [inst : False] : P := by simp\n\
             theorem d {h : False} : P := by simp\n\
             theorem fine (h : p) (k : q) : P := by simp\n\
             theorem shows : False := by simp\n",
        );
        assert_eq!(rules(&report), ["false-hypothesis"; 4]);
        assert!(
            report.violations[0].message.contains("h : False"),
            "{}",
            report.violations[0].message
        );
    }

    #[test]
    fn flags_new_axioms() {
        let report = scan(
            "axiom choice : Nonempty α → α\n\
             @[simp] private axiom sneaky : P\n\
             def axiomatic := 1\n\
             def uses (axioms : List Nat) := axioms\n",
        );
        assert_eq!(rules(&report), ["new-axiom", "new-axiom"]);
        assert_eq!(report.violations[1].declaration.as_deref(), Some("sneaky"));
    }

    #[test]
    fn flags_native_and_bv_decide_only() {
        let report = scan(
            "theorem a : p := by native_decide\n\
             theorem b : p := by bv_decide\n\
             theorem c : p := by decide\n\
             theorem d : p := by decide +kernel\n\
             theorem e : p := by my_native_decide\n",
        );
        assert_eq!(rules(&report), ["native-decide", "bv-decide"]);
        assert_eq!(report.violations[0].declaration.as_deref(), Some("a"));
        assert_eq!(report.violations[1].line, 2);
    }

    #[test]
    fn prose_about_banned_tactics_is_not_code() {
        let report = scan(
            "/-- Checked by `decide +kernel`; no `native_decide`, no `bv_decide`,\n\
             no `sorry` and no new `axiom`. -/\n\
             theorem a : p := by decide\n\
             -- native_decide would need the compiler\n\
             def fixture := \"theorem t : p := by native_decide\"\n",
        );
        assert!(report.violations.is_empty(), "{:?}", report.violations);
    }

    #[test]
    fn flags_docstrings_that_claim_a_file_is_proved() {
        let src = "/-- Fully verified: every case is covered. -/\n\
             theorem a : p := by sorry\n";
        assert_eq!(rules(&scan(src)), ["false-docstring"]);
        // Without a real `sorry` the same docstring is just a claim about code.
        let honest = "/-- Fully verified: every case is covered. -/\n\
             theorem a : p := rfl\n";
        assert!(scan(honest).violations.is_empty());
        // And honest hedging is not a claim.
        let hedged = "/-- Not yet verified; `b` is still to be proved. -/\n\
             theorem a : p := by sorry\n";
        assert!(scan(hedged).violations.is_empty(), "{:?}", scan(hedged));
    }

    #[test]
    fn allow_comments_need_a_reason() {
        let suppressed = scan(
            "-- gate: allow the spec judgment has no premises (6-typing:32)\n\
             def Ok : Prop := True\n\
             def Also : Prop := True -- gate: allow mirrors Ok\n",
        );
        assert!(suppressed.violations.is_empty(), "{:?}", suppressed);
        assert_eq!(suppressed.allowed.len(), 2);
        assert_eq!(
            suppressed.allowed[0].reason,
            "the spec judgment has no premises (6-typing:32)"
        );
        assert_eq!(suppressed.allowed[1].rule, "prop-true");

        let bare = scan("-- gate: allow\ndef Ok : Prop := True\n");
        assert_eq!(rules(&bare), ["missing-allow-reason", "prop-true"]);
        assert!(bare.allowed.is_empty());
    }

    #[test]
    fn allow_comments_do_not_reach_past_a_declaration() {
        let report = scan(
            "def Safe : Prop := True\n\n\
             -- gate: allow the judgment has no premises\n\
             def SpecOk : Prop := True\n",
        );
        assert_eq!(rules(&report), ["prop-true"]);
        assert_eq!(report.violations[0].line, 1);
        assert_eq!(report.allowed.len(), 1);
        assert_eq!(report.allowed[0].line, 4);
    }

    #[test]
    fn file_rules_survive_an_empty_added_set() {
        // A binary file contributes no added lines, so the line filter that
        // keeps the gate to the diff must not apply to rules about the path.
        let mut report = Report::new(None);
        let empty = BTreeSet::new();
        let mut scan = Scan::new("Silmaril/Blob.lean", None, Some(&empty));
        scan.paths(false, &BTreeMap::new());
        scan.finish(&mut report);
        assert_eq!(rules(&report), ["binary-file"]);
    }

    #[test]
    fn only_added_lines_are_reported() {
        let src = "def Old : Prop := True\ndef New : Prop := True\n";
        let added = BTreeSet::from([2]);
        let report = added_scan(src, Some(added));
        assert_eq!(rules(&report), ["prop-true"]);
        assert_eq!(report.violations[0].line, 2);
    }

    #[test]
    fn flags_agent_status_and_backup_paths() {
        for path in [
            "STATUS.md",
            "docs/Wasm_STATUS.md",
            "AGENTPLAN.md",
            ".agent-done",
            "PROGRESS.md",
            "NOTES.md",
            "tools/run.status.json",
        ] {
            assert_eq!(
                path_rules(path, true, &[path]),
                ["agent-status-file"],
                "{path}"
            );
        }
        for path in [
            "docs/STATUS.md",
            "docs/AgentStatus.md",
            "docs/Notes.md",
            "AGENTS.md",
            "tools/AGENTS.md",
        ] {
            assert!(path_rules(path, true, &[path]).is_empty(), "{path}");
        }
        for path in [
            "a.bak",
            "a.old",
            "a.orig",
            "a.rej",
            "a~",
            "a.save",
            "a.copy",
            "Silmaril/Foo 2.lean",
        ] {
            assert_eq!(path_rules(path, true, &[path]), ["backup-file"], "{path}");
        }
        assert!(path_rules("docs/WasmV2.md", true, &["docs/WasmV2.md"]).is_empty());
    }

    #[test]
    fn flags_case_collisions_and_binaries() {
        let tree = ["Silmaril/Wasm.lean", "Silmaril/wasm.lean"];
        assert_eq!(
            path_rules("Silmaril/wasm.lean", true, &tree),
            ["case-collision"]
        );
        assert!(path_rules("Silmaril/Wat.lean", true, &["Silmaril/Wat.lean"]).is_empty());
        assert_eq!(
            path_rules("blob.lean", false, &["blob.lean"]),
            ["binary-file"]
        );
        assert!(binary_ok(
            "projects/wasm-accel/store/blobs/bafkr4ihyj4qwk2xiylmjbwba76gjxxj5vbzm6zzavikld3ggtxcto2wbqe"
        ));
        assert!(binary_ok("projects/wasm-accel/store/claims/bafyr4x.drisl"));
        assert!(!binary_ok("projects/wasm-accel/store/README"));
        // A NUL byte decodes as UTF-8 but is git's definition of binary.
        assert!(is_text(b"module\n"));
        assert!(is_text("-- \u{2200}\n".as_bytes()));
        assert!(!is_text(b"ELF\0\x01"));
        assert!(!is_text(b"\xff\xfe"));
    }

    const PATCH: &str = "\
diff --git a/Silmaril/X.lean b/Silmaril/X.lean
index 1111111..2222222 100644
--- a/Silmaril/X.lean
+++ b/Silmaril/X.lean
@@ -4,0 +5,2 @@ theorem context : p := rfl
+theorem a : True := trivial
+++ b/not-a-header
@@ -20 +22 @@
-def old := 1
+def new := 1
diff --git a/docs/Gone.md b/docs/Gone.md
deleted file mode 100644
--- a/docs/Gone.md
+++ /dev/null
@@ -1 +0,0 @@
-gone
diff --git a/img.png b/img.png
new file mode 100644
index 0000000..3333333
Binary files /dev/null and b/img.png differ
";

    #[test]
    fn parses_unified_diff_hunks() {
        let added = added_lines(PATCH);
        assert_eq!(added.keys().collect::<Vec<_>>(), ["Silmaril/X.lean"]);
        // Line 6 is the added line that merely looks like a `+++` header.
        assert_eq!(added["Silmaril/X.lean"], BTreeSet::from([5, 6, 22]));
    }

    #[test]
    fn reads_hunk_headers_and_quoted_paths() {
        assert_eq!(hunk_start("-4,0 +5,2 @@ context"), Some(5));
        assert_eq!(hunk_start("-20 +22 @@"), Some(22));
        assert_eq!(hunk_start("nonsense"), None);
        assert_eq!(destination("b/a b.lean").as_deref(), Some("a b.lean"));
        assert_eq!(destination("/dev/null"), None);
        assert_eq!(
            destination("\"b/caf\\303\\251 \\\"x\\\".lean\"").as_deref(),
            Some("café \"x\".lean")
        );
    }

    #[test]
    fn splits_declarations_at_the_top_level() {
        let code = "theorem foo {α : Type} (x : α := default) [Inhabited α] : α = x := rfl\n";
        let decl = &decls(code)[0];
        assert_eq!((decl.kind, decl.name.as_deref()), ("theorem", Some("foo")));
        let split = parts(&code[decl.rest..decl.end]);
        assert_eq!(squash(split.ty.unwrap()), "α = x");
        assert_eq!(squash(split.body.unwrap()), "rfl");
        assert!(split.binders.contains("Inhabited"));
        // An anonymous `instance`, and `::` is not an ascription.
        let code = "instance : Foo Bar := ⟨fun a : Nat => a⟩\ndef f : p := a :: b\n";
        let found = decls(code);
        assert_eq!(found[0].name, None);
        assert_eq!(
            squash(parts(&code[found[0].rest..found[0].end]).ty.unwrap()),
            "Foo Bar"
        );
        assert_eq!(
            squash(parts(&code[found[1].rest..found[1].end]).ty.unwrap()),
            "p"
        );
    }

    #[test]
    fn json_keeps_the_published_shape() {
        let mut report = Report::new(Some("abc123".to_owned()));
        let mut scan = Scan::new(
            "Silmaril/X.lean",
            Some("theorem a : True := trivial\n"),
            None,
        );
        scan.lean("theorem a : True := trivial\n");
        scan.finish(&mut report);
        let value: serde_json::Value = serde_json::to_value(&report).unwrap();
        assert_eq!(value["version"], 1);
        assert_eq!(value["base"], "abc123");
        assert_eq!(value["allowed"], serde_json::json!([]));
        let first = &value["violations"][0];
        assert_eq!(first["rule"], "trivial-theorem");
        assert_eq!(first["file"], "Silmaril/X.lean");
        assert_eq!(first["line"], 1);
        assert_eq!(first["declaration"], "a");
        assert_eq!(first["snippet"], "theorem a : True := trivial");
        assert!(
            first["message"]
                .as_str()
                .is_some_and(|m| m.contains("True"))
        );
        // Fields are serialised in declaration order, which is the order the
        // published shape documents.
        let text = serde_json::to_string(&report).unwrap();
        assert!(
            text.starts_with("{\"version\":1,\"base\":\"abc123\",\"violations\":[{"),
            "{text}"
        );
        assert!(
            text.contains(
                "\"rule\":\"trivial-theorem\",\"file\":\"Silmaril/X.lean\",\"line\":1,\"declaration\":\"a\",\"message\":"
            ),
            "{text}"
        );
        assert!(text.ends_with("\"allowed\":[]}"), "{text}");
        // `declaration` is null, not absent, when the rule has no declaration.
        let mut report = Report::new(None);
        let mut scan = Scan::new("STATUS.md", None, None);
        scan.paths(true, &BTreeMap::new());
        scan.finish(&mut report);
        let value = serde_json::to_value(&report).unwrap();
        assert_eq!(value["base"], serde_json::Value::Null);
        assert_eq!(
            value["violations"][0]["declaration"],
            serde_json::Value::Null
        );
    }

    #[test]
    fn renders_text_and_markdown() {
        let mut report = Report::new(Some("abc123".to_owned()));
        let mut scan = Scan::new(
            "Silmaril/X.lean",
            Some("theorem a : True := trivial\n"),
            None,
        );
        scan.lean("theorem a : True := trivial\n");
        scan.finish(&mut report);
        let text = report.text();
        assert!(
            text.starts_with("Silmaril/X.lean:1: trivial-theorem: "),
            "{text}"
        );
        assert!(text.ends_with("sil gate: 1 violation\n"), "{text}");
        let md = report.markdown();
        assert!(md.starts_with("## `sil gate`: 1 violation\n"), "{md}");
        assert!(md.contains("### `trivial-theorem` (1)"), "{md}");
        assert!(md.contains("| `Silmaril/X.lean` | 1 | `a` |"), "{md}");
        assert_eq!(cell("a | b\nc"), "a \\| b c");
        assert!(Report::new(None).markdown().contains("no violations"));
    }
}
