//! The extraction pipeline: discover (with content CIDs) → look up the
//! cache → extract what is missing (in parallel) → measure sources → write
//! the changed modules.

use crate::{
    Error, Result,
    cache::{self, Blobs},
    db::{Db, ModuleRecord, UpdateStats},
    keys::{self, Key},
    source::{ModuleInput, Source},
};
use olean::ModuleFacts;
use rayon::prelude::*;
use rustc_hash::FxHashMap;
use std::{sync::Arc, time::Instant};

#[derive(Default, Debug, Clone, serde::Serialize)]
#[doc = "The extract stats representation."]
pub struct ExtractStats {
    /// The source kind (`olean`, `json`, …).
    pub source: String,
    #[doc = "Modules in dense index order."]
    pub modules: usize,
    #[doc = "The unchanged recorded for this value."]
    pub unchanged: usize,
    #[doc = "The cache hits recorded for this value."]
    pub cache_hits: usize,
    #[doc = "The extracted recorded for this value."]
    pub extracted: usize,
    /// `cache_hits / (cache_hits + extracted)`: the share of decoded modules
    /// served by the cache (1 when nothing needed decoding).
    pub cache_hit_rate: f64,
    #[doc = "The failed recorded for this value."]
    pub failed: Vec<(String, String)>,
    #[doc = "The files hashed recorded for this value."]
    pub files_hashed: usize,
    #[doc = "The bytes hashed recorded for this value."]
    pub bytes_hashed: u64,
    #[doc = "The bytes extracted recorded for this value."]
    pub bytes_extracted: u64,
    /// Modules whose `.lean` source was found and measured.
    pub sources_measured: usize,
    #[doc = "The lean versions recorded for this value."]
    pub lean_versions: Vec<String>,
    #[doc = "The secs discover recorded for this value."]
    pub secs_discover: f64,
    #[doc = "The secs extract recorded for this value."]
    pub secs_extract: f64,
    #[doc = "The secs db recorded for this value."]
    pub secs_db: f64,
    #[doc = "The update recorded for this value."]
    pub update: UpdateStats,
    /// Whether auxiliary classification was re-derived (rules changed).
    pub reclassified: bool,
}

/// Brings the database up to date with what `source` provides (only modules
/// under one of the `only` prefixes, when given). `force` ignores the cache
/// and the database's facts keys.
pub fn extract(
    db: &mut Db,
    blobs: &dyn Blobs,
    source: &mut dyn Source,
    only: &[String],
    force: bool,
) -> Result<ExtractStats> {
    let mut st = ExtractStats {
        source: source.kind().to_owned(),
        ..Default::default()
    };
    let t = Instant::now();
    let known = db.stat_cache()?;
    let found = source.discover(&known)?;
    if source.kind() == "olean" {
        for v in &found.lean_versions {
            if !olean::format::supports_lean_version(v) {
                return Err(Error::other(format!(
                    "the .olean files were written by Lean {v}; this reader supports Lean {} \
                     (set OLEAN_ALLOW_ANY_VERSION=1 to try anyway: every layout is checked)",
                    olean::layout::SUPPORTED_LEAN_VERSIONS.join(", ")
                )));
            }
        }
    }
    st.lean_versions = found.lean_versions.clone();
    let mut mods: Vec<ModuleInput> = found.modules;
    if !only.is_empty() {
        mods.retain(|m| {
            only.iter()
                .any(|p| lean_graph_model::filter::under(&m.name, p))
        });
    }
    st.modules = mods.len();
    st.files_hashed = found.fresh_stats.len();
    st.bytes_hashed = found.bytes_hashed;
    db.put_stats(&found.fresh_stats)?;
    st.secs_discover = t.elapsed().as_secs_f64();

    let t = Instant::now();
    let stored = if force {
        FxHashMap::default()
    } else {
        db.facts_keys()?
    };
    let keys: Vec<Key> = mods
        .iter()
        .map(|m| keys::facts(source.kind(), &m.content))
        .collect();
    let changed: Vec<bool> = mods
        .iter()
        .zip(&keys)
        .map(|(m, k)| stored.get(&m.name) != Some(&k.to_string()))
        .collect();
    let n_changed = changed.iter().filter(|c| **c).count();
    let bulk = force || db.is_empty()? || n_changed * 2 > mods.len();
    st.unchanged = mods.len() - n_changed;
    // Facts are needed for changed modules, and for all of them in bulk mode.
    struct Got {
        facts: Option<Arc<ModuleFacts>>,
        cached: bool,
        bytes: u64,
        error: Option<String>,
        /// `(decl name index, source bytes)` and the source file's size.
        src: Option<(Vec<(u32, u32)>, u64)>,
    }
    let src = &*source;
    let got: Vec<Got> = mods
        .par_iter()
        .zip(&keys)
        .zip(&changed)
        .map(|((m, key), &ch)| -> Got {
            let mut g = Got {
                facts: None,
                cached: false,
                bytes: 0,
                error: None,
                src: None,
            };
            if !ch && !bulk {
                return g;
            }
            if !force
                && let Ok(Some(b)) = blobs.get(key)
                && let Ok(f) = cache::decode(key, &b)
            {
                g.facts = Some(Arc::new(f));
                g.cached = true;
            } else {
                match src.facts(m) {
                    Ok(f) => {
                        let _ = blobs.put(key, &cache::encode(&f));
                        g.bytes = f.bytes;
                        g.facts = Some(Arc::new(f));
                    }
                    Err(e) => g.error = Some(e.to_string()),
                }
            }
            if let (Some(f), Some(p)) = (&g.facts, &m.source)
                && let Ok(text) = std::fs::read_to_string(p)
            {
                g.src = Some((source_bytes(&text, &f.ranges), text.len() as u64));
            }
            g
        })
        .collect();
    st.secs_extract = t.elapsed().as_secs_f64();

    // Imports by module: from fresh facts, else from the database.
    let stored_imports = db.stored_imports()?;
    let mut imports: FxHashMap<&str, Vec<String>> = FxHashMap::default();
    for (m, g) in mods.iter().zip(&got) {
        let v = match &g.facts {
            Some(f) => f.imports.iter().map(|i| i.module.clone()).collect(),
            None => stored_imports.get(&m.name).cloned().unwrap_or_default(),
        };
        imports.insert(&m.name, v);
    }
    let key_of: FxHashMap<&str, &Key> = mods
        .iter()
        .zip(&keys)
        .map(|(m, k)| (m.name.as_str(), k))
        .collect();
    let mut closure: FxHashMap<String, Key> = FxHashMap::default();
    fn close(
        m: &str,
        imports: &FxHashMap<&str, Vec<String>>,
        key_of: &FxHashMap<&str, &Key>,
        memo: &mut FxHashMap<String, Key>,
    ) -> Option<Key> {
        if let Some(k) = memo.get(m) {
            return Some(*k);
        }
        let own = key_of.get(m)?;
        let deps: Vec<(String, Option<Key>)> = imports
            .get(m)
            .into_iter()
            .flatten()
            .map(|i| (i.clone(), close(i, imports, key_of, memo)))
            .collect();
        let k = keys::closure(own, &deps);
        memo.insert(m.to_owned(), k);
        Some(k)
    }
    for m in &mods {
        close(&m.name, &imports, &key_of, &mut closure);
    }

    let mut records = Vec::new();
    for ((m, key), g) in mods.iter().zip(&keys).zip(&got) {
        if let Some(e) = &g.error {
            st.failed.push((m.name.clone(), e.clone()));
            continue;
        }
        if g.facts.is_some() {
            if g.cached {
                st.cache_hits += 1;
            } else {
                st.extracted += 1;
                st.bytes_extracted += g.bytes;
            }
            st.sources_measured += g.src.is_some() as usize;
        }
        records.push(ModuleRecord {
            input: m,
            facts_key: key.to_string(),
            closure_key: closure[&m.name].to_string(),
            facts: g.facts.as_deref(),
            src_bytes: g.src.as_ref().map(|s| s.0.as_slice()),
            src_size: g.src.as_ref().map(|s| s.1),
        });
    }
    let decoded = st.cache_hits + st.extracted;
    st.cache_hit_rate = if decoded == 0 {
        1.0
    } else {
        st.cache_hits as f64 / decoded as f64
    };
    let t = Instant::now();
    st.update = db.update(&records, bulk)?;
    st.reclassified = db.reclassify_if_needed()?;
    st.secs_db = t.elapsed().as_secs_f64();
    Ok(st)
}

/// Bytes of each declaration's source range: `(decl, bytes)` for the
/// ranges that fall inside `text`. Lines are 1-based, columns count
/// codepoints (Lean's `Position`).
pub fn source_bytes(text: &str, ranges: &[olean::Range]) -> Vec<(u32, u32)> {
    let mut starts = vec![0usize];
    starts.extend(text.match_indices('\n').map(|(i, _)| i + 1));
    let offset = |line: u32, col: u32| -> Option<usize> {
        let start = *starts.get((line as usize).checked_sub(1)?)?;
        let rest = &text[start..];
        let end = rest.find('\n').unwrap_or(rest.len());
        let line = &rest[..end];
        let within = line
            .char_indices()
            .nth(col as usize)
            .map_or(line.len(), |(i, _)| i);
        Some(start + within)
    };
    ranges
        .iter()
        .filter_map(|r| {
            let a = offset(r.line, r.col)?;
            let b = offset(r.end_line, r.end_col)?;
            Some((r.decl, b.saturating_sub(a) as u32))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_bytes_count_codepoint_columns() {
        let text = "def a := 1\ntheorem b : ∀ x, x = x :=\n  fun _ => rfl\n";
        let r = |decl, line, col, end_line, end_col| olean::Range {
            decl,
            line,
            col,
            end_line,
            end_col,
        };
        let got = source_bytes(
            text,
            &[r(0, 1, 0, 1, 10), r(1, 2, 0, 3, 15), r(2, 9, 0, 9, 1)],
        );
        // `∀` is three bytes and one column.
        assert_eq!(got, vec![(0, 10), (1, 28 + 14)]);
    }
}
