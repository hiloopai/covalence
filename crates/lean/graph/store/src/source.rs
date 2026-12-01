//! Where module facts come from: the [`Source`] trait.
//!
//! The pipeline does not know about `.olean` files: it asks a source for the
//! modules it has (with a content CID each, see [`crate::keys`]) and for the
//! [`ModuleFacts`] of those whose facts are not cached. Two sources are
//! built in:
//!
//! - [`OleanSource`]: `.olean` files on a search path, read by the `olean`
//!   crate (the default);
//! - [`JsonSource`]: a `lean-graph.facts.v1` JSON file
//!   (`lean-graph facts-dump` writes one), for fixtures and for facts produced
//!   by other tools.
//!
//! **Adding a source** (the seam for the planned `lean4export` cross-check):
//! implement [`Source`] with its own `kind` (it is mixed into facts keys, so
//! two sources never share cache entries), producing the same
//! [`ModuleFacts`]. [`compare_facts`] lists where two sources disagree on a
//! module, declaration by declaration (kinds, used constants, sizes).

use crate::{
    Error, Result,
    keys::{self, Key},
    scan::{self, ModuleFile, Root, StatCache},
};
use olean::ModuleFacts;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// A module a source can provide.
#[derive(Clone, Debug)]
pub struct ModuleInput {
    #[doc = "The Lean name."]
    pub name: String,
    #[doc = "The owning package name."]
    pub package: String,
    /// Where it is read from, for display (e.g. the `.olean` path).
    pub path: String,
    /// The `.lean` source, if known (for source sizes).
    pub source: Option<PathBuf>,
    /// The CID of everything extraction reads.
    pub content: Key,
    /// The source's own index of the module.
    pub index: usize,
}

/// What [`Source::discover`] found.
#[derive(Default)]
pub struct Discovery {
    #[doc = "Modules in dense index order."]
    pub modules: Vec<ModuleInput>,
    /// New stat-cache entries `(path, size, mtime_ns, cid)`.
    pub fresh_stats: Vec<(String, u64, i64, String)>,
    #[doc = "The bytes hashed recorded for this value."]
    pub bytes_hashed: u64,
    /// Lean versions found in file headers (empty if not applicable).
    pub lean_versions: Vec<String>,
}

/// A provider of module facts.
pub trait Source: Sync {
    /// Short name, mixed into facts keys: `olean`, `json`, …
    fn kind(&self) -> &'static str;
    /// Lists the modules with their content CIDs. `known` is the database's
    /// stat cache, for sources that hash files.
    fn discover(&mut self, known: &StatCache) -> Result<Discovery>;
    /// Extracts one module's facts.
    fn facts(&self, m: &ModuleInput) -> Result<ModuleFacts>;
}

/// `.olean` files under search-path roots.
pub struct OleanSource {
    #[doc = "The root declaration indices."]
    pub roots: Vec<Root>,
    files: Vec<ModuleFile>,
}

impl OleanSource {
    #[doc = "Construct an instance from the supplied inputs."]
    pub fn new(roots: Vec<Root>) -> OleanSource {
        OleanSource {
            roots,
            files: Vec::new(),
        }
    }
}

impl Source for OleanSource {
    fn kind(&self) -> &'static str {
        "olean"
    }

    fn discover(&mut self, known: &StatCache) -> Result<Discovery> {
        let mut files = scan::discover(&self.roots);
        let (fresh, read) = scan::hash_modules(&mut files, known)?;
        // Header versions of one module per root (cheap: 88 bytes each).
        let mut lean_versions: Vec<String> = Vec::new();
        for f in &files {
            if let Ok(v) = olean::format::read_lean_version(&f.parts[0].path)
                && !lean_versions.contains(&v)
            {
                lean_versions.push(v);
            }
            if lean_versions.len() > 4 {
                break;
            }
        }
        let modules = files
            .iter()
            .enumerate()
            .map(|(i, f)| ModuleInput {
                name: f.name.clone(),
                package: f.package.clone(),
                path: f.parts[0].path.to_string_lossy().into_owned(),
                source: f.source.clone(),
                content: f.content.expect("hashed"),
                index: i,
            })
            .collect();
        self.files = files;
        Ok(Discovery {
            modules,
            fresh_stats: fresh,
            bytes_hashed: read,
            lean_versions,
        })
    }

    fn facts(&self, m: &ModuleInput) -> Result<ModuleFacts> {
        let f = &self.files[m.index];
        let mut module = olean::Module::open(&f.parts[0].path)?;
        Ok(module.facts(&m.name)?)
    }
}

/// The schema of facts files.
pub const FACTS_SCHEMA: &str = "lean-graph.facts.v1";

/// A facts file: `{"schema": "lean-graph.facts.v1", "modules": [{"package", "facts"}]}`.
#[derive(Serialize, Deserialize)]
pub struct FactsFile {
    #[doc = "The schema recorded for this value."]
    pub schema: String,
    #[doc = "Modules in dense index order."]
    pub modules: Vec<PackagedFacts>,
}

#[derive(Serialize, Deserialize)]
#[doc = "The packaged facts representation."]
pub struct PackagedFacts {
    #[doc = "The owning package name."]
    pub package: String,
    #[doc = "The facts recorded for this value."]
    pub facts: ModuleFacts,
}

impl FactsFile {
    #[doc = "Read the specified input."]
    pub fn read(path: &Path) -> Result<FactsFile> {
        let text = std::fs::read_to_string(path).map_err(|e| Error::Io {
            path: path.to_path_buf(),
            source: e,
        })?;
        let f: FactsFile = serde_json::from_str(&text)
            .map_err(|e| Error::other(format!("{}: {e}", path.display())))?;
        if f.schema != FACTS_SCHEMA {
            return Err(Error::other(format!(
                "{}: schema {}, expected {FACTS_SCHEMA}",
                path.display(),
                f.schema
            )));
        }
        Ok(f)
    }
}

/// Module facts from a [`FactsFile`].
pub struct JsonSource {
    path: PathBuf,
    file: FactsFile,
}

impl JsonSource {
    #[doc = "Open the specified on-disk data."]
    pub fn open(path: &Path) -> Result<JsonSource> {
        Ok(JsonSource {
            path: path.to_path_buf(),
            file: FactsFile::read(path)?,
        })
    }
}

impl Source for JsonSource {
    fn kind(&self) -> &'static str {
        "json"
    }

    fn discover(&mut self, _known: &StatCache) -> Result<Discovery> {
        let mut modules = Vec::new();
        let mut lean_versions = Vec::new();
        for (i, m) in self.file.modules.iter().enumerate() {
            let bytes = serde_json::to_vec(&m.facts).expect("facts serialise");
            if !lean_versions.contains(&m.facts.lean_version) {
                lean_versions.push(m.facts.lean_version.clone());
            }
            modules.push(ModuleInput {
                name: m.facts.module.clone(),
                package: m.package.clone(),
                path: self.path.to_string_lossy().into_owned(),
                source: None,
                content: keys::raw(&bytes),
                index: i,
            });
        }
        modules.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(Discovery {
            modules,
            lean_versions,
            ..Discovery::default()
        })
    }

    fn facts(&self, m: &ModuleInput) -> Result<ModuleFacts> {
        Ok(self.file.modules[m.index].facts.clone())
    }
}

/// Where two extractions of one module disagree: missing declarations, and
/// per declaration the kind, the constants used in type and value, and the
/// DAG sizes. Names are compared as text, so the two may number names
/// differently.
pub fn compare_facts(a: &ModuleFacts, b: &ModuleFacts) -> Vec<String> {
    use std::collections::BTreeMap;
    /// Kind, type constants, value constants, type size, value size.
    type Summary = (String, Vec<String>, Vec<String>, u32, u32);
    let index = |f: &ModuleFacts| -> BTreeMap<String, Summary> {
        f.decls
            .iter()
            .map(|d| {
                let names = |v: &[u32]| {
                    let mut v: Vec<String> = v.iter().map(|&i| f.name(i).to_owned()).collect();
                    v.sort();
                    v
                };
                (
                    f.name(d.name).to_owned(),
                    (
                        d.kind.as_str().to_owned(),
                        names(&d.type_refs),
                        names(&d.value_refs),
                        d.type_size,
                        d.value_size,
                    ),
                )
            })
            .collect()
    };
    let (ia, ib) = (index(a), index(b));
    let mut out = Vec::new();
    for (n, x) in &ia {
        match ib.get(n) {
            None => out.push(format!("{n}: only in the first")),
            Some(y) => {
                for (what, differs) in [
                    ("kind", x.0 != y.0),
                    ("type constants", x.1 != y.1),
                    ("value constants", x.2 != y.2),
                    ("type size", x.3 != y.3),
                    ("value size", x.4 != y.4),
                ] {
                    if differs {
                        out.push(format!("{n}: {what} differ"));
                    }
                }
            }
        }
    }
    for n in ib.keys() {
        if !ia.contains_key(n) {
            out.push(format!("{n}: only in the second"));
        }
    }
    out
}
