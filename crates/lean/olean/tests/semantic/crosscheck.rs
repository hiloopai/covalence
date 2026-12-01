//! Cross-check against Lean itself: `tests/semantic/lean/Dump.lean` prints, in Lean's
//! own decoding, every constant of some modules with its kind and its type
//! and value constants; the reader must print exactly the same lines.
//!
//! Needs a Lean toolchain and built `.olean` files, so it is skipped (with a
//! message) when they are missing. Configure with:
//! - `LEAN_GRAPH_LEAN`: the `lean` binary (default: `lean` on `PATH`, else
//!   the elan toolchain `leanprover--lean4---v4.35.0-rc4`);
//! - `LEAN_GRAPH_LEAN_PATH`: the search path (`LEAN_PATH` syntax) holding the
//!   modules (default: the core-comp campaign's build, when present);
//! - `LEAN_GRAPH_CROSSCHECK_MODULES`: comma-separated module names.

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    process::Command,
};

const DEFAULT_MODULES: &[&str] = &[
    "Init.Prelude",
    "Init.Core",
    "Silmaril.Compile.Core.Spec",
    "Silmaril.Compile.Core.Verified",
    "Mathlib.Algebra.Group.Defs",
    "Mathlib.Order.Basic",
    "Batteries.Data.List.Basic",
];

fn lean_binary() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("LEAN_GRAPH_LEAN") {
        return Some(p.into());
    }
    let home = std::env::var("HOME").ok()?;
    let elan = Path::new(&home).join(".elan/toolchains/leanprover--lean4---v4.35.0-rc4/bin/lean");
    if elan.exists() {
        return Some(elan);
    }
    Command::new("lean")
        .arg("--version")
        .output()
        .ok()
        .map(|_| "lean".into())
}

fn lean_path() -> Option<String> {
    if let Ok(p) = std::env::var("LEAN_GRAPH_LEAN_PATH") {
        return Some(p);
    }
    None
}

fn sysroot_lib(lean: &Path) -> Option<PathBuf> {
    let out = Command::new(lean).arg("--print-prefix").output().ok()?;
    let prefix = String::from_utf8(out.stdout).ok()?;
    Some(Path::new(prefix.trim()).join("lib/lean"))
}

fn find_olean(dirs: &[PathBuf], module: &str) -> Option<PathBuf> {
    let rel = format!("{}.olean", module.replace('.', "/"));
    dirs.iter().map(|d| d.join(&rel)).find(|p| p.exists())
}

/// The reader's rendering of a module, in `Dump.lean`'s format.
fn rust_lines(olean: &Path, module: &str) -> BTreeSet<String> {
    let mut m = covalence_lean_olean::Module::open(olean).unwrap();
    let f = m.facts(module).unwrap();
    let render = |refs: &[u32]| {
        let mut v: Vec<&str> = refs.iter().map(|&i| f.name(i)).collect();
        v.sort();
        v.dedup();
        v.join(",")
    };
    f.decls
        .iter()
        .map(|d| {
            format!(
                "{}\t{}\t{}\t{}",
                f.name(d.name),
                d.kind.as_str(),
                render(&d.type_refs),
                render(&d.value_refs)
            )
        })
        .collect()
}

/// Whether a module and everything it imports transitively are built.
fn is_complete(
    dirs: &[PathBuf],
    m: &str,
    memo: &mut std::collections::HashMap<String, bool>,
) -> bool {
    if let Some(&b) = memo.get(m) {
        return b;
    }
    memo.insert(m.to_owned(), true); // imports are acyclic; this only guards re-entry
    let ok = match find_olean(dirs, m).map(|p| covalence_lean_olean::Module::open(&p)) {
        Some(Ok(module)) => {
            let imports: Vec<String> = module
                .data
                .imports
                .iter()
                .map(|i| module.names.get(i.module).to_owned())
                .collect();
            imports.iter().all(|i| is_complete(dirs, i, memo))
        }
        _ => false,
    };
    memo.insert(m.to_owned(), ok);
    ok
}

/// Built modules under a name prefix, over the search path.
fn modules_under(dirs: &[PathBuf], prefix: &str) -> Vec<String> {
    let mut v = Vec::new();
    for d in dirs {
        let mut stack = vec![d.join(prefix.replace('.', "/"))];
        while let Some(x) = stack.pop() {
            for e in std::fs::read_dir(&x).into_iter().flatten().flatten() {
                let q = e.path();
                if q.is_dir() {
                    stack.push(q);
                } else if q.extension().is_some_and(|e| e == "olean") {
                    let rel = q.strip_prefix(d).unwrap().with_extension("");
                    v.push(rel.to_string_lossy().replace('/', "."));
                }
            }
        }
    }
    v.sort();
    v.dedup();
    v
}

#[test]
fn reader_matches_lean() {
    let (Some(lean), Some(path)) = (lean_binary(), lean_path()) else {
        eprintln!("skipping: no Lean toolchain or no built modules (see the test's doc comment)");
        return;
    };
    let mut dirs: Vec<PathBuf> = path.split(':').map(PathBuf::from).collect();
    dirs.extend(sysroot_lib(&lean));
    let modules: Vec<String> = match std::env::var("LEAN_GRAPH_CROSSCHECK_MODULES") {
        Ok(s) if s.starts_with("prefix:") => {
            let all = modules_under(&dirs, &s["prefix:".len()..]);
            // Lean refuses to import a module whose imports are not all built (partial builds).
            let mut complete: std::collections::HashMap<String, bool> = Default::default();
            all.into_iter()
                .filter(|m| is_complete(&dirs, m, &mut complete))
                .collect()
        }
        Ok(s) => s.split(',').map(str::to_owned).collect(),
        Err(_) => DEFAULT_MODULES
            .iter()
            .filter(|m| find_olean(&dirs, m).is_some())
            .map(|m| m.to_string())
            .collect(),
    };
    assert!(
        !modules.is_empty(),
        "none of the cross-check modules is built"
    );
    // One Lean run imports every module and prints `module, name, kind, type, value` lines.
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/semantic/lean/Dump.lean");
    let out = Command::new(&lean)
        .env("LEAN_PATH", &path)
        .arg("--run")
        .arg(&script)
        .args(&modules)
        .output()
        .expect("could not run lean");
    assert!(
        out.status.success(),
        "Dump.lean failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    let mut by_module: std::collections::BTreeMap<&str, BTreeSet<String>> = Default::default();
    for l in stdout.lines() {
        let (m, rest) = l.split_once('\t').unwrap();
        by_module.entry(m).or_default().insert(rest.to_owned());
    }
    let mut total = 0;
    for module in &modules {
        let expected = by_module.remove(module.as_str()).unwrap_or_default();
        let actual = rust_lines(&find_olean(&dirs, module).unwrap(), module);
        let missing: Vec<_> = expected.difference(&actual).take(5).collect();
        let extra: Vec<_> = actual.difference(&expected).take(5).collect();
        assert!(
            missing.is_empty() && extra.is_empty(),
            "{module}: reader disagrees with Lean\n  only in Lean: {missing:#?}\n  only in reader: {extra:#?}"
        );
        total += expected.len();
    }
    eprintln!(
        "{} modules, {total} constants: reader and Lean agree",
        modules.len()
    );
}

/// DAG sizes, tree sizes and depths of types and values agree with Lean's
/// (`Expr.numObjs`, a memoised `Expr.sizeWithoutSharing`, depth).
#[test]
fn sizes_match_lean() {
    let (Some(lean), Some(path)) = (lean_binary(), lean_path()) else {
        eprintln!("skipping: no Lean toolchain or no built modules (see the test's doc comment)");
        return;
    };
    let mut dirs: Vec<PathBuf> = path.split(':').map(PathBuf::from).collect();
    dirs.extend(sysroot_lib(&lean));
    let modules: Vec<&str> = DEFAULT_MODULES
        .iter()
        .copied()
        .filter(|m| find_olean(&dirs, m).is_some())
        .collect();
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/semantic/lean/Dump.lean");
    let out = Command::new(&lean)
        .env("LEAN_PATH", &path)
        .arg("--run")
        .arg(&script)
        .arg("--sizes")
        .args(&modules)
        .output()
        .expect("could not run lean");
    assert!(
        out.status.success(),
        "Dump.lean --sizes failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let expected: BTreeSet<String> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    let mut actual = BTreeSet::new();
    for m in &modules {
        let mut module =
            covalence_lean_olean::Module::open(&find_olean(&dirs, m).unwrap()).unwrap();
        let f = module.facts(m).unwrap();
        for d in &f.decls {
            actual.insert(format!(
                "{m}\t{}\t{},{},{}\t{},{},{}",
                f.name(d.name),
                d.type_size,
                d.type_tree,
                d.type_depth,
                d.value_size,
                d.value_tree,
                d.value_depth
            ));
        }
    }
    let missing: Vec<_> = expected.difference(&actual).take(5).collect();
    let extra: Vec<_> = actual.difference(&expected).take(5).collect();
    assert!(
        missing.is_empty() && extra.is_empty(),
        "sizes disagree\n  only in Lean: {missing:#?}\n  only in reader: {extra:#?}"
    );
    eprintln!(
        "{} modules, {} constants: sizes agree",
        modules.len(),
        expected.len()
    );
}

/// Flags decoded from environment-extension entries, on known declarations
/// of `Init.Prelude` (instances, classes, structures, projections, matchers).
#[test]
fn extension_flags() {
    let Some(lean) = lean_binary() else {
        eprintln!("skipping: no Lean toolchain");
        return;
    };
    let Some(lib) = sysroot_lib(&lean) else {
        return;
    };
    let path = lib.join("Init/Prelude.olean");
    if !path.exists() {
        return;
    }
    let mut m = covalence_lean_olean::Module::open(&path).unwrap();
    let f = m.facts("Init.Prelude").unwrap();
    let flags = |n: &str| {
        f.decls
            .iter()
            .find(|d| f.name(d.name) == n)
            .unwrap_or_else(|| panic!("{n} not in Init.Prelude"))
            .flags
    };
    use covalence_lean_olean::facts::flag::*;
    assert_ne!(
        flags("instAddNat") & INSTANCE,
        0,
        "instAddNat is an instance"
    );
    assert_ne!(flags("Add") & CLASS, 0, "Add is a class");
    assert_ne!(flags("Prod") & STRUCTURE, 0, "Prod is a structure");
    assert_ne!(
        flags("Prod.fst") & PROJECTION,
        0,
        "Prod.fst is a projection"
    );
    assert_eq!(flags("Nat.add") & (INSTANCE | CLASS | STRUCTURE), 0);
    let head = f
        .decls
        .iter()
        .find(|d| f.name(d.name) == "instAddNat")
        .unwrap()
        .type_head;
    assert_eq!(
        head.map(|h| f.name(h)),
        Some("Add"),
        "an instance's type head is its class"
    );
}
