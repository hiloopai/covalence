//! Locked milestone statements.
//!
//! A proof may change freely. A *statement* may not: weakening it — an extra
//! hypothesis, a narrowed conclusion, `True` in place of the real property —
//! turns a passing build into a lie, and it is exactly what an agent reaches
//! for when a proof is hard (`rinard2026axon`). `s2n-bignum-bench`
//! (`rao2026bench`) makes the same point from the other side: compare the
//! axioms a theorem rests on before and after, and reject the run if they grew.
//!
//! So `specs/locked.json` pins, for each milestone, the declaration that states
//! it, a hash of its elaborated type, and the axioms the proof uses.
//! `sil spec check` fails if any of those moved; changing one means changing
//! the manifest in the same pull request, where a human or Claude reviews the
//! statement diff on its own. See #1098 and `docs/Spec.md`.

use crate::{pins::sha256, run};
use clap::{Args as ClapArgs, Subcommand};
use covalence_lib_cli::clap;
use covalence_lib_error::miette;
use miette::{IntoDiagnostic, Result, WrapErr, bail, miette};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    fs,
    path::Path,
    process::Command,
};

/// The manifest of locked statements.
pub const MANIFEST: &str = "specs/locked.json";

#[derive(ClapArgs)]
#[doc = "The args representation."]
pub struct Args {
    #[command(subcommand)]
    command: Option<SpecCommand>,
    /// Skip the build; use the artifacts already in `.lake`
    #[arg(long, global = true)]
    no_build: bool,
}

impl Args {
    /// What `sil ci` runs. It builds: `lake build --wfail` makes the default
    /// targets, and the statement dumper is not one of them.
    pub fn check() -> Self {
        Self {
            command: Some(SpecCommand::Check),
            no_build: false,
        }
    }
}

#[derive(Subcommand)]
enum SpecCommand {
    /// Fail if a locked statement changed or disappeared (the CI check)
    Check,
    /// List the locked statements
    List,
    /// Deliberately (re)lock a statement, rewriting the manifest
    Lock(LockArgs),
}

#[derive(ClapArgs)]
struct LockArgs {
    /// The spec ID to lock, or `--all` for every marked declaration
    #[arg(required_unless_present = "all")]
    id: Option<String>,
    /// The declaration that states it; required the first time an ID is locked
    /// unless it carries `@[milestone "…"]`
    #[arg(long)]
    declaration: Option<String>,
    /// Why the statement changed; recorded in the manifest
    #[arg(long)]
    reason: Option<String>,
    /// Lock every marked declaration that is not locked yet
    #[arg(long, conflicts_with_all = ["id", "declaration"])]
    all: bool,
}

// --- the manifest ----------------------------------------------------------

/// `specs/locked.json`.
#[derive(Debug, Default, Deserialize, Serialize)]
pub struct Manifest {
    /// The schema version.
    pub version: u32,
    /// The toolchain the hashes were taken under, so a mismatch after an
    /// upgrade is diagnosable rather than mysterious.
    pub toolchain: String,
    /// The locked statements, sorted by ID.
    pub specs: Vec<Locked>,
}

/// One locked statement.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Locked {
    /// The spec ID.
    pub id: String,
    /// The declaration that states it.
    pub declaration: String,
    /// The statement, pretty-printed. Not what is compared — it is here so that
    /// the manifest's diff shows the reviewer what changed.
    pub statement: String,
    /// `sha256:…` of the canonical encoding of the elaborated type.
    pub statement_hash: String,
    /// The axioms the proof rests on, sorted.
    pub axioms: Vec<String>,
    /// Why this entry was last written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl Manifest {
    #[doc = "Read the specified input."]
    pub fn read(root: &Path) -> Result<Self> {
        let path = root.join(MANIFEST);
        if !path.exists() {
            return Ok(Self {
                version: 1,
                toolchain: toolchain(root)?,
                specs: Vec::new(),
            });
        }
        let text = fs::read_to_string(&path)
            .into_diagnostic()
            .wrap_err_with(|| format!("reading {MANIFEST}"))?;
        let manifest: Self = serde_json::from_str(&text)
            .into_diagnostic()
            .wrap_err_with(|| format!("parsing {MANIFEST}"))?;
        if manifest.version != 1 {
            bail!("{MANIFEST}: unknown schema version {}", manifest.version);
        }
        let mut seen = BTreeSet::new();
        for locked in &manifest.specs {
            if !seen.insert(locked.id.as_str()) {
                bail!("{MANIFEST}: {} is listed twice", locked.id);
            }
        }
        Ok(manifest)
    }

    fn write(&mut self, root: &Path) -> Result<()> {
        self.specs.sort_by(|a, b| a.id.cmp(&b.id));
        let path = root.join(MANIFEST);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).into_diagnostic()?;
        }
        let text = serde_json::to_string_pretty(self).into_diagnostic()? + "\n";
        fs::write(&path, text)
            .into_diagnostic()
            .wrap_err_with(|| format!("writing {MANIFEST}"))
    }

    fn get(&self, id: &str) -> Option<&Locked> {
        self.specs.iter().find(|locked| locked.id == id)
    }
}

fn toolchain(root: &Path) -> Result<String> {
    Ok(fs::read_to_string(root.join("lean-toolchain"))
        .into_diagnostic()
        .wrap_err("reading lean-toolchain")?
        .trim()
        .to_owned())
}

// --- what Lean reports -----------------------------------------------------

/// One declaration, as `scripts/Spec.lean` reports it.
#[derive(Clone, Debug, Deserialize)]
struct Dumped {
    /// The ID from `@[milestone "…"]`, absent when the manifest asked for it.
    id: Option<String>,
    declaration: String,
    kind: String,
    statement: String,
    encoding: String,
    axioms: Vec<String>,
}

impl Dumped {
    /// The pinned hash. The *encoding* is hashed, not the pretty-printed form:
    /// notation, `open`s and pretty-printer options change the latter without
    /// changing what the theorem says.
    fn hash(&self) -> String {
        format!("sha256:{}", sha256(self.encoding.as_bytes()))
    }

    fn lock(&self, id: &str, reason: Option<String>) -> Locked {
        Locked {
            id: id.to_owned(),
            declaration: self.declaration.clone(),
            statement: self.statement.clone(),
            statement_hash: self.hash(),
            axioms: self.axioms.clone(),
            reason,
        }
    }
}

/// Runs the Lean dumper, asking it about the manifest's declarations -- and
/// any the caller names -- as well as the marked ones, so a milestone can be
/// locked without editing the module it lives in.
fn dump(
    root: &Path,
    manifest: &Manifest,
    extra: Option<&str>,
    no_build: bool,
) -> Result<Vec<Dumped>> {
    if !no_build {
        let mut build = Command::new("lake");
        build.current_dir(root).args(["build", "spec", "Silmaril"]);
        run(build)?;
    }
    let output = Command::new("lake")
        .current_dir(root)
        .args(["env", ".lake/build/bin/spec"])
        .args(
            manifest
                .specs
                .iter()
                .map(|locked| locked.declaration.as_str())
                .chain(extra),
        )
        .output()
        .into_diagnostic()
        .wrap_err("running the Lean statement dumper")?;
    if !output.status.success() {
        bail!(
            "the Lean statement dumper failed ({}):\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    }
    serde_json::from_slice(&output.stdout)
        .into_diagnostic()
        .wrap_err("parsing the Lean statement dumper's output")
}

// --- the commands ----------------------------------------------------------

#[doc = "Return or compute run spec from the supplied inputs."]
pub fn run_spec(root: &Path, args: Args) -> Result<()> {
    let mut manifest = Manifest::read(root)?;
    match args.command.unwrap_or(SpecCommand::Check) {
        SpecCommand::Check => {
            let dumped = dump(root, &manifest, None, args.no_build)?;
            let problems = check(&manifest, &dumped, &toolchain(root)?);
            print!("{}", report(&manifest, &problems));
            if problems.iter().any(Problem::is_failure) {
                bail!("locked statements changed; review them and run `sil spec lock <ID>`");
            }
            Ok(())
        }
        SpecCommand::List => {
            print!("{}", list(&manifest));
            Ok(())
        }
        SpecCommand::Lock(lock) => {
            let dumped = dump(root, &manifest, lock.declaration.as_deref(), args.no_build)?;
            relock(&mut manifest, &dumped, &lock)?;
            manifest.toolchain = toolchain(root)?;
            manifest.write(root)
        }
    }
}

/// What `sil spec check` can find.
#[derive(Debug, PartialEq, Eq)]
enum Problem {
    /// The statement changed: the pinned hash no longer matches.
    Changed {
        id: String,
        declaration: String,
        was: String,
        now: String,
    },
    /// The declaration a locked ID names is gone.
    Vanished { id: String, declaration: String },
    /// The proof now rests on axioms the manifest does not list.
    Axioms { id: String, added: Vec<String> },
    /// A declaration is marked `@[milestone "…"]` but has never been locked.
    Unlocked { id: String, declaration: String },
    /// The manifest was written under a different toolchain.
    Toolchain { was: String, now: String },
}

impl Problem {
    /// Whether this fails the check. An unlocked marking is a reminder, not a
    /// regression — nothing was weakened, something was merely not pinned yet.
    /// A toolchain change explains hashes rather than condemning them.
    fn is_failure(&self) -> bool {
        matches!(
            self,
            Self::Changed { .. } | Self::Vanished { .. } | Self::Axioms { .. }
        )
    }
}

fn check(manifest: &Manifest, dumped: &[Dumped], toolchain: &str) -> Vec<Problem> {
    let by_declaration: BTreeMap<&str, &Dumped> = dumped
        .iter()
        .map(|entry| (entry.declaration.as_str(), entry))
        .collect();
    let mut problems = Vec::new();
    if !manifest.specs.is_empty() && manifest.toolchain != toolchain {
        problems.push(Problem::Toolchain {
            was: manifest.toolchain.clone(),
            now: toolchain.to_owned(),
        });
    }
    for locked in &manifest.specs {
        let Some(entry) = by_declaration.get(locked.declaration.as_str()) else {
            problems.push(Problem::Vanished {
                id: locked.id.clone(),
                declaration: locked.declaration.clone(),
            });
            continue;
        };
        let now = entry.hash();
        if now != locked.statement_hash {
            problems.push(Problem::Changed {
                id: locked.id.clone(),
                declaration: locked.declaration.clone(),
                was: locked.statement_hash.clone(),
                now,
            });
        }
        let pinned: BTreeSet<&str> = locked.axioms.iter().map(String::as_str).collect();
        let added: Vec<String> = entry
            .axioms
            .iter()
            .filter(|axiom| !pinned.contains(axiom.as_str()))
            .cloned()
            .collect();
        if !added.is_empty() {
            problems.push(Problem::Axioms {
                id: locked.id.clone(),
                added,
            });
        }
    }
    for entry in dumped {
        if let Some(id) = &entry.id
            && manifest.get(id).is_none()
        {
            problems.push(Problem::Unlocked {
                id: id.clone(),
                declaration: entry.declaration.clone(),
            });
        }
    }
    problems
}

fn report(manifest: &Manifest, problems: &[Problem]) -> String {
    let mut out = String::new();
    for problem in problems {
        match problem {
            Problem::Changed {
                id,
                declaration,
                was,
                now,
            } => {
                let _ = writeln!(
                    out,
                    "{id}: the statement of {declaration} changed\n  was {was}\n  now {now}"
                );
            }
            Problem::Vanished { id, declaration } => {
                let _ = writeln!(out, "{id}: {declaration} is no longer declared");
            }
            Problem::Axioms { id, added } => {
                let _ = writeln!(out, "{id}: now also rests on {}", added.join(", "));
            }
            Problem::Unlocked { id, declaration } => {
                let _ = writeln!(
                    out,
                    "{id}: {declaration} is marked but not locked; run `sil spec lock {id}`"
                );
            }
            Problem::Toolchain { was, now } => {
                let _ = writeln!(
                    out,
                    "note: the manifest was written under {was}, this checkout is {now}"
                );
            }
        }
    }
    if !problems.iter().any(Problem::is_failure) {
        let _ = writeln!(
            out,
            "{} locked statements are unchanged.",
            manifest.specs.len()
        );
    }
    out
}

fn list(manifest: &Manifest) -> String {
    let mut out = String::new();
    if manifest.specs.is_empty() {
        return "No locked statements.\n".to_owned();
    }
    for locked in &manifest.specs {
        let _ = writeln!(out, "{}  {}", locked.id, locked.declaration);
        for line in locked.statement.lines() {
            let _ = writeln!(out, "    {line}");
        }
    }
    out
}

/// Rewrites one entry, or every marked declaration that is not locked yet.
fn relock(manifest: &mut Manifest, dumped: &[Dumped], args: &LockArgs) -> Result<()> {
    if args.all {
        let mut added = 0;
        for entry in dumped {
            if let Some(id) = &entry.id
                && manifest.get(id).is_none()
            {
                manifest.specs.push(entry.lock(id, args.reason.clone()));
                added += 1;
            }
        }
        println!("Locked {added} newly marked statement(s) in {MANIFEST}.");
        return Ok(());
    }
    let id = args
        .id
        .as_deref()
        .ok_or_else(|| miette!("which spec ID?"))?;
    let declaration = args
        .declaration
        .clone()
        .or_else(|| manifest.get(id).map(|locked| locked.declaration.clone()))
        .or_else(|| {
            dumped
                .iter()
                .find(|entry| entry.id.as_deref() == Some(id))
                .map(|entry| entry.declaration.clone())
        })
        .ok_or_else(|| {
            miette!("{id} is not in {MANIFEST} and nothing is marked with it; pass --declaration")
        })?;
    let entry = dumped
        .iter()
        .find(|entry| entry.declaration == declaration)
        .ok_or_else(|| miette!("{declaration} is not declared in this checkout"))?;
    if entry.kind != "theorem" {
        eprintln!("warning: {declaration} is a {}, not a theorem", entry.kind);
    }
    if let Some(marked) = &entry.id
        && marked != id
    {
        bail!("{declaration} is marked `@[milestone \"{marked}\"]`, not {id}");
    }
    let locked = entry.lock(id, args.reason.clone());
    match manifest.specs.iter_mut().find(|existing| existing.id == id) {
        Some(existing) => {
            if existing.statement_hash == locked.statement_hash
                && existing.declaration == locked.declaration
            {
                println!("{id} is already locked at {}.", locked.statement_hash);
                return Ok(());
            }
            println!(
                "Relocking {id}:\n  was {}\n  now {}",
                existing.statement_hash, locked.statement_hash
            );
            *existing = locked;
        }
        None => {
            println!("Locking {id} at {}.", locked.statement_hash);
            manifest.specs.push(locked);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dumped(declaration: &str, id: Option<&str>, encoding: &str, axioms: &[&str]) -> Dumped {
        Dumped {
            id: id.map(str::to_owned),
            declaration: declaration.to_owned(),
            kind: "theorem".to_owned(),
            statement: format!("<{encoding}>"),
            encoding: encoding.to_owned(),
            axioms: axioms.iter().map(|a| (*a).to_owned()).collect(),
        }
    }

    fn manifest(entries: &[Dumped], ids: &[&str]) -> Manifest {
        Manifest {
            version: 1,
            toolchain: "leanprover/lean4:v4.35.0-rc2".to_owned(),
            specs: entries
                .iter()
                .zip(ids)
                .map(|(e, id)| e.lock(id, None))
                .collect(),
        }
    }

    const TOOLCHAIN: &str = "leanprover/lean4:v4.35.0-rc2";

    #[test]
    fn an_unchanged_statement_passes() {
        let entry = dumped("A.b", Some("SPEC-A"), "P(C(Nat;),C(True;))", &["propext"]);
        let manifest = manifest(std::slice::from_ref(&entry), &["SPEC-A"]);
        assert_eq!(check(&manifest, &[entry], TOOLCHAIN), []);
    }

    #[test]
    fn a_changed_statement_fails() {
        let before = dumped("A.b", Some("SPEC-A"), "the statement", &[]);
        let manifest = manifest(&[before], &["SPEC-A"]);
        let after = dumped("A.b", Some("SPEC-A"), "a weaker statement", &[]);
        let problems = check(&manifest, &[after], TOOLCHAIN);
        assert!(matches!(problems.as_slice(), [Problem::Changed { id, .. }] if id == "SPEC-A"));
        assert!(problems[0].is_failure());
    }

    #[test]
    fn a_vanished_declaration_fails() {
        let manifest = manifest(&[dumped("A.b", Some("SPEC-A"), "s", &[])], &["SPEC-A"]);
        let problems = check(&manifest, &[], TOOLCHAIN);
        assert!(matches!(problems.as_slice(), [Problem::Vanished { .. }]));
    }

    #[test]
    fn a_new_axiom_fails_even_when_the_statement_is_untouched() {
        let before = dumped("A.b", Some("SPEC-A"), "s", &["propext"]);
        let manifest = manifest(&[before], &["SPEC-A"]);
        let after = dumped("A.b", Some("SPEC-A"), "s", &["propext", "A.myAxiom"]);
        let problems = check(&manifest, &[after], TOOLCHAIN);
        assert_eq!(
            problems,
            [Problem::Axioms {
                id: "SPEC-A".to_owned(),
                added: vec!["A.myAxiom".to_owned()]
            }]
        );
    }

    #[test]
    fn dropping_an_axiom_is_not_a_failure() {
        let before = dumped("A.b", Some("SPEC-A"), "s", &["propext", "Classical.choice"]);
        let manifest = manifest(&[before], &["SPEC-A"]);
        let after = dumped("A.b", Some("SPEC-A"), "s", &["propext"]);
        assert_eq!(check(&manifest, &[after], TOOLCHAIN), []);
    }

    #[test]
    fn a_marked_but_unlocked_statement_is_reported_without_failing() {
        let entry = dumped("A.b", Some("SPEC-A"), "s", &[]);
        let problems = check(&Manifest::default(), &[entry], "");
        assert!(matches!(problems.as_slice(), [Problem::Unlocked { .. }]));
        assert!(!problems[0].is_failure());
    }

    #[test]
    fn a_toolchain_change_is_a_note_not_a_failure() {
        let entry = dumped("A.b", None, "s", &[]);
        let manifest = manifest(std::slice::from_ref(&entry), &["SPEC-A"]);
        let problems = check(&manifest, &[entry], "leanprover/lean4:v4.35.0-rc3");
        assert!(matches!(problems.as_slice(), [Problem::Toolchain { .. }]));
        assert!(!problems[0].is_failure());
    }

    #[test]
    fn an_unmarked_declaration_can_be_locked_from_the_manifest() {
        let entry = dumped("A.b", None, "s", &[]);
        let mut manifest = Manifest::default();
        let args = LockArgs {
            id: Some("SPEC-A".to_owned()),
            declaration: Some("A.b".to_owned()),
            reason: Some("the first lock".to_owned()),
            all: false,
        };
        relock(&mut manifest, &[entry], &args).unwrap();
        assert_eq!(manifest.specs.len(), 1);
        assert_eq!(manifest.specs[0].declaration, "A.b");
        assert_eq!(manifest.specs[0].reason.as_deref(), Some("the first lock"));
    }

    #[test]
    fn locking_an_id_the_declaration_does_not_claim_is_refused() {
        let entry = dumped("A.b", Some("SPEC-OTHER"), "s", &[]);
        let args = LockArgs {
            id: Some("SPEC-A".to_owned()),
            declaration: Some("A.b".to_owned()),
            reason: None,
            all: false,
        };
        assert!(relock(&mut Manifest::default(), &[entry], &args).is_err());
    }

    #[test]
    fn the_hash_follows_the_encoding_not_the_printed_form() {
        let mut entry = dumped("A.b", None, "P(C(Nat;),C(True;))", &[]);
        let hash = entry.hash();
        entry.statement = "a completely different rendering".to_owned();
        assert_eq!(entry.hash(), hash);
        entry.encoding.push('x');
        assert_ne!(entry.hash(), hash);
    }
}
