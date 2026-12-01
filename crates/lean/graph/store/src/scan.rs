//! Finding modules on a search path and hashing their files.
//!
//! A *root* is a directory of `.olean` files laid out by module name (a
//! `LEAN_PATH` entry such as `.lake/build/lib/lean`); `A/B/C.olean` is module
//! `A.B.C`. The first root that has a module wins, as for Lean's search path.

use crate::{
    Error, Result,
    keys::{self, Key},
};
use rayon::prelude::*;
use rustc_hash::FxHashMap;
use std::path::{Path, PathBuf};

/// A search-path directory, the package its modules belong to, and where
/// their `.lean` sources are (for source sizes), if found.
#[derive(Clone, Debug)]
pub struct Root {
    #[doc = "The dir recorded for this value."]
    pub dir: PathBuf,
    #[doc = "The owning package name."]
    pub package: String,
    #[doc = "The source declaration index."]
    pub src: Option<PathBuf>,
}

impl Root {
    #[doc = "Construct an instance from the supplied inputs."]
    pub fn new(dir: PathBuf, package: String) -> Root {
        let src = infer_source_dir(&dir);
        Root { dir, package, src }
    }

    /// `name=dir`, or a bare `dir` whose package is inferred ([`infer_package`]).
    pub fn parse(s: &str) -> Root {
        match s.split_once('=') {
            Some((p, d)) if !p.contains('/') => Root::new(d.into(), p.into()),
            _ => Root::new(s.into(), infer_package(Path::new(s))),
        }
    }
}

/// Where a search-path directory's sources are: `<pkg>/.lake/build/lib/lean`
/// → `<pkg>`, a toolchain's `lib/lean` → `src/lean`. `None` if that
/// directory does not exist.
pub fn infer_source_dir(dir: &Path) -> Option<PathBuf> {
    let s = dir.to_string_lossy();
    let s = s.trim_end_matches('/');
    let cand = if let Some(p) = s.strip_suffix("/.lake/build/lib/lean") {
        PathBuf::from(p)
    } else {
        Path::new(s.strip_suffix("/lib/lean")?).join("src/lean")
    };
    cand.is_dir().then_some(cand)
}

/// `…/.lake/packages/<p>/…` → `p`; a toolchain's `lib/lean` → `lean4`;
/// `<project>/.lake/build/lib/lean` → `<project>`.
pub fn infer_package(dir: &Path) -> String {
    let s = dir.to_string_lossy();
    if let Some(i) = s.find("/.lake/packages/") {
        let rest = &s[i + "/.lake/packages/".len()..];
        return rest.split('/').next().unwrap_or("").to_owned();
    }
    if s.contains("/toolchains/") || s.contains("lean4") && s.ends_with("lib/lean") {
        return "lean4".into();
    }
    if let Some(i) = s.find("/.lake/") {
        return Path::new(&s[..i])
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
    }
    dir.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// One file of a module and its stat.
#[derive(Clone, Debug)]
pub struct FileStat {
    #[doc = "The path of the input or output file."]
    pub path: PathBuf,
    #[doc = "The size recorded for this value."]
    pub size: u64,
    #[doc = "The mtime ns recorded for this value."]
    pub mtime_ns: i64,
}

#[derive(Clone, Debug)]
#[doc = "The module file representation."]
pub struct ModuleFile {
    #[doc = "The Lean name."]
    pub name: String,
    #[doc = "The owning package name."]
    pub package: String,
    /// `X.olean`, then `X.olean.server` and `X.olean.private` if present.
    pub parts: Vec<FileStat>,
    /// The `.lean` source, if found.
    pub source: Option<PathBuf>,
    /// The content CID ([`keys::content`]), once hashed.
    pub content: Option<Key>,
}

fn stat(path: PathBuf) -> Option<FileStat> {
    let m = std::fs::metadata(&path).ok()?;
    let mtime_ns = m
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos() as i64);
    Some(FileStat {
        path,
        size: m.len(),
        mtime_ns,
    })
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let p = e.path();
        match e.file_type() {
            Ok(t) if t.is_dir() => walk(&p, out),
            Ok(_) if p.extension().is_some_and(|x| x == "olean") => out.push(p),
            _ => {}
        }
    }
}

/// Every module under the roots (first root wins), sorted by name.
pub fn discover(roots: &[Root]) -> Vec<ModuleFile> {
    let mut by_name: FxHashMap<String, ModuleFile> = FxHashMap::default();
    for root in roots {
        let mut files = Vec::new();
        walk(&root.dir, &mut files);
        for f in files {
            let Ok(rel) = f.strip_prefix(&root.dir) else {
                continue;
            };
            let name = rel.with_extension("").to_string_lossy().replace('/', ".");
            if by_name.contains_key(&name) {
                continue;
            }
            let parts: Vec<FileStat> = olean::module_parts(&f)
                .into_iter()
                .filter_map(stat)
                .collect();
            let source = root
                .src
                .as_ref()
                .map(|d| d.join(rel).with_extension("lean"))
                .filter(|p| p.is_file());
            by_name.insert(
                name.clone(),
                ModuleFile {
                    name,
                    package: root.package.clone(),
                    parts,
                    source,
                    content: None,
                },
            );
        }
    }
    let mut v: Vec<ModuleFile> = by_name.into_values().collect();
    v.sort_by(|a, b| a.name.cmp(&b.name));
    v
}

/// Known file CIDs: path → (size, mtime, part CID).
pub type StatCache = FxHashMap<String, (u64, i64, String)>;

/// A stat-cache entry: `(path, size, mtime_ns, part CID)`.
pub type FileCid = (String, u64, i64, String);

/// Fills in `content`, hashing only files whose size or mtime differs from
/// `known`. Returns the new or changed file entries and the bytes read.
pub fn hash_modules(mods: &mut [ModuleFile], known: &StatCache) -> Result<(Vec<FileCid>, u64)> {
    let results: Vec<Result<(Key, Vec<FileCid>, u64)>> = mods
        .par_iter()
        .map(|m| {
            let mut fresh = Vec::new();
            let mut read = 0;
            let mut parts = Vec::new();
            let mut exts = Vec::new();
            for p in &m.parts {
                let key = p.path.to_string_lossy().into_owned();
                let known = match known.get(&key) {
                    Some((size, mtime, cid)) if *size == p.size && *mtime == p.mtime_ns => {
                        keys::parse(cid)
                    }
                    _ => None,
                };
                let cid = match known {
                    Some(c) => c,
                    None => {
                        let bytes = std::fs::read(&p.path).map_err(|e| Error::Io {
                            path: p.path.clone(),
                            source: e,
                        })?;
                        read += bytes.len() as u64;
                        let cid = keys::raw(&bytes);
                        fresh.push((key, p.size, p.mtime_ns, cid.to_string()));
                        cid
                    }
                };
                let ext = p.path.to_string_lossy();
                exts.push(
                    ext.rsplit_once(".olean")
                        .map_or("", |(_, e)| e)
                        .trim_start_matches('.')
                        .to_owned(),
                );
                parts.push((p.size, cid));
            }
            let parts: Vec<keys::Part> = exts
                .iter()
                .zip(parts)
                .map(|(ext, (size, cid))| keys::Part { ext, size, cid })
                .collect();
            Ok((keys::content(&parts), fresh, read))
        })
        .collect();
    let mut fresh_all = Vec::new();
    let mut read_all = 0;
    for (m, r) in mods.iter_mut().zip(results) {
        let (content, fresh, read) = r?;
        m.content = Some(content);
        fresh_all.extend(fresh);
        read_all += read;
    }
    Ok((fresh_all, read_all))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packages() {
        assert_eq!(
            infer_package(Path::new(
                "/x/core-comp/.lake/packages/mathlib/.lake/build/lib/lean"
            )),
            "mathlib"
        );
        assert_eq!(
            infer_package(Path::new("/x/core-comp/.lake/build/lib/lean")),
            "core-comp"
        );
        assert_eq!(
            infer_package(Path::new(
                "/h/.elan/toolchains/leanprover--lean4---v4.35.0-rc4/lib/lean"
            )),
            "lean4"
        );
        let r = Root::parse("silmaril=/x/.lake/build/lib/lean");
        assert_eq!(r.package, "silmaril");
    }
}
