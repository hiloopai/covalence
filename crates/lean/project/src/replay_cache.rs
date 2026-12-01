use covalence_lib_error::miette;
use miette::{IntoDiagnostic, Result, WrapErr};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeSet, HashSet},
    fs,
    path::{Path, PathBuf},
};
use walkdir::WalkDir;

// leanchecker selects module prefixes from every .olean on its search path.
// Cached artifacts for deleted or moved modules must not enter that replay.
#[doc = "Return or compute prune from the supplied inputs."]
pub fn prune(root: &Path) -> Result<()> {
    let library = root.join(".lake/build/lib/lean");
    let modules = library.join("Silmaril");
    if modules.is_dir() {
        prune_dir(root, &library, &modules)?;
    }
    Ok(())
}

fn prune_dir(root: &Path, library: &Path, directory: &Path) -> Result<()> {
    for entry in fs::read_dir(directory).into_diagnostic()? {
        let entry = entry.into_diagnostic()?;
        let path = entry.path();
        if entry.file_type().into_diagnostic()?.is_dir() {
            prune_dir(root, library, &path)?;
        } else if path.extension().is_some_and(|ext| ext == "olean") {
            let relative = path.strip_prefix(library).into_diagnostic()?;
            if !root.join(relative.with_extension("lean")).is_file() {
                // Removing the module object is sufficient to exclude it from
                // replay and forces Lake to rebuild if its source returns.
                fs::remove_file(&path).into_diagnostic().wrap_err_with(|| {
                    format!("could not remove stale module {}", path.display())
                })?;
            }
        }
    }
    Ok(())
}

/// Kernel replay of a module is a function of its `.olean` files and those of
/// its transitive imports. Lake's `depHash` covers the source, options,
/// toolchain and the imported `.olean` hashes; the trace's `o` outputs pin the
/// module's own `.olean` files. A module whose pair of hashes was in a passing
/// full replay need not be replayed again.
///
/// The ledger lives in `.lake/build`, so on CI it travels with the
/// `actions/cache` entry that only main saves, after its full replay.
pub const LEDGER: &str = ".lake/build/replayed-ledger.tsv";
const LEDGER_HEADER: &str = "# sil replay ledger v1";
/// A change to any of these invalidates the whole ledger. The ledger also
/// stands for "passed `sil lint`", whose verdict depends on the axiom policy.
const PINNED: [&str; 4] = [
    "lean-toolchain",
    "lakefile.toml",
    "lake-manifest.json",
    "scripts/axioms.json",
];

fn pins_digest(root: &Path) -> Result<String> {
    let mut hasher = Sha256::new();
    for name in PINNED {
        let path = root.join(name);
        let bytes = fs::read(&path)
            .into_diagnostic()
            .wrap_err_with(|| format!("could not read {}", path.display()))?;
        hasher.update(name.as_bytes());
        hasher.update([0]);
        hasher.update((bytes.len() as u64).to_le_bytes());
        hasher.update(&bytes);
    }
    Ok(data_encoding::HEXLOWER.encode(&hasher.finalize()))
}

/// Every `Silmaril` module with an `.olean`, as `leanchecker Silmaril` selects
/// them, with its trace file. Sorted by module name.
pub fn library_modules(root: &Path) -> Result<Vec<(String, PathBuf)>> {
    let library = root.join(".lake/build/lib/lean");
    let mut modules = Vec::new();
    if library.join("Silmaril.olean").is_file() {
        modules.push(("Silmaril".to_owned(), library.join("Silmaril.trace")));
    }
    let tree = library.join("Silmaril");
    if tree.is_dir() {
        for entry in WalkDir::new(&tree) {
            let entry = entry.into_diagnostic()?;
            let path = entry.path();
            if !entry.file_type().is_file() || path.extension().is_none_or(|ext| ext != "olean") {
                continue;
            }
            let relative = path
                .strip_prefix(&library)
                .into_diagnostic()?
                .with_extension("");
            let name: Vec<_> = relative
                .components()
                .map(|c| c.as_os_str().to_string_lossy())
                .collect();
            modules.push((name.join("."), path.with_extension("trace")));
        }
    }
    modules.sort();
    Ok(modules)
}

/// `depHash` and the `.olean` output hashes from a Lake trace file.
fn trace_key(trace: &str) -> Option<(String, String)> {
    let json: serde_json::Value = serde_json::from_str(trace).ok()?;
    let dep = json["depHash"].as_str()?.to_owned();
    let oleans = match &json["outputs"]["o"] {
        serde_json::Value::String(one) => one.clone(),
        serde_json::Value::Array(many) => many
            .iter()
            .map(|v| v.as_str().map(str::to_owned))
            .collect::<Option<Vec<_>>>()?
            .join(","),
        _ => return None,
    };
    (!dep.is_empty() && !oleans.is_empty()).then_some((dep, oleans))
}

/// `module\tdepHash\toleans` for every module whose trace is readable.
fn current_entries(root: &Path) -> Result<BTreeSet<String>> {
    Ok(library_modules(root)?
        .iter()
        .filter_map(|(module, trace)| {
            let (dep, oleans) = trace_key(&fs::read_to_string(trace).ok()?)?;
            Some(format!("{module}\t{dep}\t{oleans}"))
        })
        .collect())
}

/// Records every current module as replayed. Call only after a replay that
/// covered every module not already in a valid ledger.
pub fn record(root: &Path) -> Result<usize> {
    let entries = current_entries(root)?;
    let mut text = format!("{LEDGER_HEADER}\t{}\n", pins_digest(root)?);
    for entry in &entries {
        text.push_str(entry);
        text.push('\n');
    }
    let path = root.join(LEDGER);
    let partial = path.with_extension("tsv.partial");
    fs::write(&partial, text).into_diagnostic()?;
    fs::rename(&partial, &path)
        .into_diagnostic()
        .wrap_err_with(|| format!("could not write {}", path.display()))?;
    Ok(entries.len())
}

/// Why the ledger cannot be used, or the modules it does not cover.
pub enum Changed {
    #[doc = "The full case."]
    Full(String),
    #[doc = "The modules case."]
    Modules {
        #[doc = "The changed recorded for this value."]
        changed: Vec<String>,
        #[doc = "The total recorded for this value."]
        total: usize,
    },
}

/// The modules that are not recorded in the ledger with their current hashes.
pub fn changed(root: &Path) -> Result<Changed> {
    let Ok(text) = fs::read_to_string(root.join(LEDGER)) else {
        return Ok(Changed::Full(format!("no ledger at {LEDGER}")));
    };
    let mut lines = text.lines();
    let digest = pins_digest(root)?;
    match lines.next().and_then(|h| h.split_once('\t')) {
        Some((LEDGER_HEADER, recorded)) if recorded == digest => {}
        Some((LEDGER_HEADER, _)) => {
            return Ok(Changed::Full(format!(
                "{} changed since the ledger was written",
                PINNED.join(", ")
            )));
        }
        _ => return Ok(Changed::Full("the ledger header is unreadable".to_owned())),
    }
    let replayed: HashSet<&str> = lines.collect();
    let modules = library_modules(root)?;
    let changed = modules
        .iter()
        .filter(|(module, trace)| {
            let key = fs::read_to_string(trace).ok().and_then(|t| trace_key(&t));
            key.is_none_or(|(dep, oleans)| {
                !replayed.contains(format!("{module}\t{dep}\t{oleans}").as_str())
            })
        })
        .map(|(module, _)| module.clone())
        .collect();
    Ok(Changed::Modules {
        changed,
        total: modules.len(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn moved_modules_are_removed_without_touching_live_modules_or_dependencies() {
        let id = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("sil-replay-{}-{id}", std::process::id()));
        let write = |file: &str| {
            let path = root.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "fixture").unwrap();
        };
        let live = ".lake/build/lib/lean/Silmaril/LambdaSSA/Syntax.olean";
        let stale = ".lake/build/lib/lean/Silmaril/SSA/Syntax.olean";
        let dependency = ".lake/packages/dependency/.lake/build/lib/lean/Silmaril/Old.olean";
        write("Silmaril/LambdaSSA/Syntax.lean");
        write(live);
        write(stale);
        write(dependency);
        write(".lake/build/lib/lean/Lint.olean");
        prune(&root).unwrap();
        assert!(root.join(live).is_file());
        assert!(!root.join(stale).exists());
        assert!(root.join(dependency).is_file());
        assert!(root.join(".lake/build/lib/lean/Lint.olean").is_file());
        prune(&root).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    fn fixture(tag: &str) -> PathBuf {
        let id = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("sil-{tag}-{}-{id}", std::process::id()));
        for pin in PINNED {
            let path = root.join(pin);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, pin).unwrap();
        }
        root
    }

    fn module(root: &Path, name: &str, dep: &str) {
        let base = root
            .join(".lake/build/lib/lean")
            .join(name.replace('.', "/"));
        fs::create_dir_all(base.parent().unwrap()).unwrap();
        fs::write(base.with_extension("olean"), "olean").unwrap();
        fs::write(base.with_extension("olean.server"), "server").unwrap();
        fs::write(
            base.with_extension("trace"),
            format!(r#"{{"depHash":"{dep}","outputs":{{"o":["{dep}0.olean","{dep}1.olean.server"],"i":"x.ilean"}}}}"#),
        )
        .unwrap();
    }

    fn changed_names(root: &Path) -> Vec<String> {
        match changed(root).unwrap() {
            Changed::Modules { changed, .. } => changed,
            Changed::Full(reason) => panic!("unexpected full replay: {reason}"),
        }
    }

    #[test]
    fn ledger_reports_only_modules_with_new_hashes() {
        let root = fixture("ledger");
        assert!(matches!(changed(&root).unwrap(), Changed::Full(_)));
        module(&root, "Silmaril", "a1");
        module(&root, "Silmaril.Basic", "b1");
        module(&root, "Silmaril.X86.Decode", "c1");
        // Dependencies and scripts are never replayed by `leanchecker Silmaril`.
        module(&root, "Lint", "d1");
        assert_eq!(
            library_modules(&root)
                .unwrap()
                .into_iter()
                .map(|(m, _)| m)
                .collect::<Vec<_>>(),
            ["Silmaril", "Silmaril.Basic", "Silmaril.X86.Decode"]
        );
        assert_eq!(record(&root).unwrap(), 3);
        assert!(changed_names(&root).is_empty());

        module(&root, "Silmaril.X86.Decode", "c2");
        module(&root, "Silmaril.X86.New", "e1");
        fs::remove_file(root.join(".lake/build/lib/lean/Silmaril/Basic.trace")).unwrap();
        assert_eq!(
            changed_names(&root),
            ["Silmaril.Basic", "Silmaril.X86.Decode", "Silmaril.X86.New"]
        );
        // Reverting to a recorded state needs no replay.
        module(&root, "Silmaril.X86.Decode", "c1");
        module(&root, "Silmaril.Basic", "b1");
        assert_eq!(changed_names(&root), ["Silmaril.X86.New"]);

        fs::write(root.join("lean-toolchain"), "leanprover/lean4:v9").unwrap();
        assert!(matches!(changed(&root).unwrap(), Changed::Full(_)));
        fs::write(root.join("lean-toolchain"), "lean-toolchain").unwrap();
        fs::write(root.join(LEDGER), "garbage\n").unwrap();
        assert!(matches!(changed(&root).unwrap(), Changed::Full(_)));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn trace_keys_accept_single_and_listed_oleans() {
        assert_eq!(
            trace_key(r#"{"depHash":"d","outputs":{"o":"x.olean"}}"#),
            Some(("d".into(), "x.olean".into()))
        );
        assert_eq!(
            trace_key(r#"{"depHash":"d","outputs":{"o":["x.olean","y.olean.server"]}}"#),
            Some(("d".into(), "x.olean,y.olean.server".into()))
        );
        assert_eq!(trace_key(r#"{"depHash":"d","outputs":{}}"#), None);
        assert_eq!(trace_key("not json"), None);
    }
}
