//! Module indexes and import closures, for prefetching a targeted restore.
//!
//! A revision map is keyed by Lake's input hash, which only Lake computes,
//! during the build. A module index names, per package revision, the input
//! each module had in the recorded build: `build` reads it from the module
//! traces Lake leaves in the build folder, and `put` publishes it beside the
//! map, under `lake/<scope>/modules/<owner>/<repo>/<commit>/<package>`, as
//! Zstandard JSON `{"modules": {<module>: <input>}}`.
//!
//! A targeted restore then reads the targets' import closure from the
//! sources alone, looks each module up in the indexes of the revision it
//! restores, and places those entries' files before Lake runs. The prefetch
//! is only a guess: a module whose input changed since is not mapped by its
//! entry, so Lake fetches or builds it as before.

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet, HashSet, VecDeque},
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
};

use covalence_kv_trait::Kv;
use covalence_lib_data::Bytes;
use covalence_lib_serde::{
    Deserialize, Serialize,
    serde::{Serializer, de},
};

use crate::{
    error::{Error, IoResult, Result, encode, json},
    mapping,
    project::{Package, Project, Source},
};

pub(crate) mod trace;

/// A package revision's modules, by name, and the input each had.
#[derive(Default, Deserialize, Serialize)]
#[serde(crate = "covalence_lib_serde::serde", deny_unknown_fields)]
pub(crate) struct Index {
    pub modules: BTreeMap<String, String>,
}

fn store_error(operation: impl Into<String>) -> impl FnOnce(covalence_kv_trait::Error) -> Error {
    move |source| Error::Store {
        operation: operation.into(),
        source,
    }
}

fn trace_workers() -> usize {
    std::thread::available_parallelism()
        .map_or(1, usize::from)
        .min(4)
}

impl Index {
    /// A full build walk skips links, but the indexer starts inside these
    /// roots. Use its separate traversal for linked or inaccessible roots.
    pub(crate) fn linked_root(build: &Path) -> bool {
        ["lib", "lib/lean", "ir"]
            .iter()
            .any(|dir| match build.join(dir).symlink_metadata() {
                Ok(meta) => !meta.is_dir(),
                Err(error) => error.kind() != io::ErrorKind::NotFound,
            })
    }

    /// The modules whose traces under a package's `build` folder name an
    /// input of its recorded `mapping`. A module's trace is
    /// `lib/lean/<A>/<B>.trace` for module `A.B`.
    pub fn record(build: &Path, mapping: &Path) -> Result<Self> {
        let inputs = mapping::inputs(mapping)?;
        Self::traced(build, |input| inputs.contains(input))
    }

    /// Index only traces whose inputs belong to this publication.
    pub fn traced(build: &Path, contains: impl Fn(&str) -> bool + Sync) -> Result<Self> {
        let mut modules = BTreeMap::new();
        for folder in ["lib/lean", "ir"] {
            let paths = crate::project::files(&build.join(folder), "trace")?;
            let scan = |batch: &[PathBuf]| -> Result<Vec<_>> {
                let mut rows = Vec::new();
                for path in batch {
                    if let Some(name) = Self::trace_name(build, path)
                        && let Some(input) = trace::input(path)?
                        && contains(&input)
                    {
                        rows.push((name, input));
                    }
                }
                Ok(rows)
            };
            if paths.len() < PARALLEL_TRACES {
                modules.extend(scan(&paths)?);
                continue;
            }
            // Bound both concurrent trace reads and the rows waiting for
            // insertion. Consume paths as we go, releasing their storage.
            let workers = trace_workers();
            let mut paths = paths.into_iter();
            while !paths.as_slice().is_empty() {
                let window: Vec<_> = paths.by_ref().take(8192).collect();
                let batches: Vec<_> = window.chunks(128).collect();
                // Keep errors and duplicate names in traversal order, not
                // worker completion order.
                for rows in
                    crate::storage::parallel_with(workers, &batches, |_, batch| Ok(scan(batch)))?
                {
                    modules.extend(rows?);
                }
            }
        }
        Ok(Self { modules })
    }

    /// The index key of a module or native facet trace, if any.
    pub fn trace_name(build: &Path, trace: &Path) -> Option<String> {
        let path = trace.strip_prefix(build).ok()?;
        let (relative, facets) = match path.strip_prefix("lib/lean") {
            Ok(path) => (path, false),
            Err(_) => (path.strip_prefix("ir").ok()?, true),
        };
        // lib/lean/A/B.trace records A.B, ir/A/B.c.o.export.trace A.B:c.o.export.
        let stem = relative.with_extension("");
        let name = stem.to_str()?;
        match name.split_once('.') {
            Some((path, facet)) if facets => Some(format!("{}:{facet}", path.replace('/', "."))),
            None if !facets => Some(name.replace('/', ".")),
            _ => None,
        }
    }

    /// The inputs of `module` and of its facets, such as its native objects.
    pub fn inputs<'a>(&'a self, module: &'a str) -> impl Iterator<Item = &'a String> + 'a {
        let facets = format!("{module}:");
        self.modules.get(module).into_iter().chain(
            self.modules
                .range(facets.clone()..)
                .take_while(move |(name, _)| name.starts_with(&facets))
                .map(|(_, input)| input),
        )
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).operation("create module index directory")?;
        }
        crate::atomic::write(path, encode(self)?, "save module index")
    }

    fn read(kv: &dyn Kv, key: &str) -> Result<Option<Vec<u8>>> {
        let Some(bytes) = kv
            .get(key.as_bytes())
            .map_err(store_error("read module index"))?
        else {
            return Ok(None);
        };
        let raw = zstd::decode_all(&bytes[..]).operation("decode module index")?;
        Ok(Some(raw))
    }
}

/// Strip comments from one header line, carrying nested block depth across lines.
fn uncommented<'a>(line: &'a str, depth: &mut usize, scratch: &'a mut String) -> &'a str {
    if *depth == 0 && !line.contains('-') {
        return line;
    }
    scratch.clear();
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match (c, chars.peek()) {
            ('/', Some('-')) => {
                chars.next();
                *depth += 1;
            }
            ('-', Some('/')) if *depth > 0 => {
                chars.next();
                *depth -= 1;
            }
            ('-', Some('-')) if *depth == 0 => break,
            _ if *depth == 0 => scratch.push(c),
            _ => {}
        }
    }
    scratch
}

/// Visit each import in header order, borrowing plain names while parsing.
pub(crate) fn for_each_import(source: &str, mut visit: impl FnMut(Cow<'_, str>)) {
    let mut depth = 0;
    let mut scratch = String::new();
    for line in source.lines() {
        let line = uncommented(line, &mut depth, &mut scratch).trim();
        if line.is_empty() || line == "module" || line == "prelude" {
            continue;
        }
        let mut words = line.split_whitespace().peekable();
        while words
            .next_if(|word| matches!(*word, "public" | "private" | "meta"))
            .is_some()
        {}
        if words.next() != Some("import") {
            break;
        }
        for word in words.filter(|word| *word != "all") {
            if word.contains(['«', '»']) {
                visit(Cow::Owned(word.replace(['«', '»'], "")));
            } else {
                visit(Cow::Borrowed(word));
            }
        }
    }
}

// Mark a name on enqueue, not on dequeue. The first occurrence still sets
// the search order, but a shared import needs no further queue entries.
#[derive(Default)]
struct Pending {
    seen: HashSet<String>,
    queue: VecDeque<String>,
}

impl Pending {
    fn add(&mut self, name: Cow<'_, str>) {
        if !self.seen.contains(name.as_ref()) {
            self.seen.insert(name.to_string());
            self.queue.push_back(name.into_owned());
        }
    }
}

/// The result of looking for a module in source folder order.
pub(crate) enum Lookup<'a> {
    /// The first package and file that match.
    Found(&'a str, PathBuf),
    /// Every candidate or a parent returned `NotFound`.
    Absent,
    /// No file matched, but a candidate existed or could not be checked.
    Uncertain,
}

/// Where a workspace's modules live: each package's source folders, from
/// its directory and the `srcDir` settings of a `lakefile.toml`.
pub(crate) struct Sources {
    roots: Vec<(String, PathBuf)>,
}

/// One import walk over a stable set of sources, in package order.
pub(crate) struct Search<'s> {
    roots: &'s [(String, PathBuf)],
    namespaces: BTreeMap<String, Namespace>,
}

// Only probe as far as the first match requires. A later module may
// need to continue the search past all previously seen candidates.
#[derive(Default)]
struct Namespace {
    checked: usize,
    candidates: Vec<usize>,
}

impl Namespace {
    fn candidate(&mut self, roots: &[(String, PathBuf)], name: &str, slot: usize) -> Option<usize> {
        if let Some(&i) = self.candidates.get(slot) {
            return Some(i);
        }
        // A missing A/B.lean says nothing about A/C.lean. Skip a folder
        // only if A itself is absent. Keep even dangling symlinks.
        while self.checked < roots.len() {
            let i = self.checked;
            self.checked += 1;
            let path = roots[i].1.join(name);
            if !path
                .symlink_metadata()
                .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
            {
                self.candidates.push(i);
                return Some(i);
            }
        }
        None
    }
}

impl<'s> Search<'s> {
    fn namespace<'a>(&mut self, module: &'a str) -> Option<(&'a str, &mut Namespace)> {
        let (name, _) = module.split_once('.')?;
        if self.roots.len() < 2 || name.is_empty() || module.contains(['/', '\\', '\0']) {
            return None;
        }
        // A unique name needs no extra I/O. Start probing directories
        // only when a second module uses the same namespace.
        if !self.namespaces.contains_key(name) {
            self.namespaces
                .insert(name.to_owned(), Namespace::default());
            return None;
        }
        self.namespaces.get_mut(name).map(|entry| (name, entry))
    }

    /// The package and file of `module`, if a source folder holds it.
    pub fn find(&mut self, module: &str) -> Option<(&'s str, PathBuf)> {
        match self.lookup(module) {
            Lookup::Found(package, path) => Some((package, path)),
            _ => None,
        }
    }

    /// Like `find`, distinguishing misses that are safe to reuse within a scan.
    pub fn lookup(&mut self, module: &str) -> Lookup<'s> {
        let relative = format!("{}.lean", module.replace('.', "/"));
        let mut miss = Lookup::Absent;
        let roots = self.roots;
        let mut namespace = self.namespace(module);
        let candidates = (0..roots.len()).map_while(|slot| match &mut namespace {
            Some((name, entry)) => entry.candidate(roots, name, slot),
            None => Some(slot),
        });
        for i in candidates {
            let (package, root) = &roots[i];
            let path = root.join(&relative);
            match path.metadata() {
                Ok(meta) if meta.is_file() => return Lookup::Found(package, path),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                _ => miss = Lookup::Uncertain,
            }
        }
        miss
    }
}

impl Sources {
    pub fn new(project: &Project, packages: &[Package]) -> Result<Self> {
        let mut roots = Vec::new();
        for package in packages {
            let dir = project.root.join(&package.dir);
            let mut dirs = BTreeSet::from([PathBuf::new()]);
            match fs::read_to_string(dir.join("lakefile.toml")) {
                Ok(config) => dirs.extend(
                    config
                        .lines()
                        .filter_map(|line| line.trim().strip_prefix("srcDir"))
                        .filter_map(|rest| quoted(rest).into_iter().next())
                        .map(PathBuf::from),
                ),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(source) => {
                    return Err(Error::Io {
                        operation: format!("read {}", dir.join("lakefile.toml").display()),
                        source,
                    });
                }
            }
            roots.extend(
                dirs.into_iter()
                    .map(|sub| (package.name.clone(), dir.join(sub))),
            );
        }
        Ok(Self { roots })
    }

    /// Each package's source folders, by package name.
    pub fn roots(&self) -> &[(String, PathBuf)] {
        &self.roots
    }

    /// Start a search over the source folders for one import walk.
    pub fn search(&self) -> Search<'_> {
        Search {
            roots: &self.roots,
            namespaces: BTreeMap::new(),
        }
    }

    /// The modules `targets` name and everything they import, by package.
    /// A target that is no module of these sources is looked up as a
    /// library or executable of the root `lakefile.toml`, else skipped.
    pub fn closure(
        &self,
        root: &Path,
        targets: &[String],
    ) -> Result<BTreeMap<String, BTreeSet<String>>> {
        let config = match fs::read_to_string(root.join("lakefile.toml")) {
            Ok(config) => config,
            Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
            Err(source) => {
                return Err(Error::Io {
                    operation: "read lakefile.toml".into(),
                    source,
                });
            }
        };
        let mut search = self.search();
        let mut pending = Pending::default();
        for target in targets.iter().filter(|target| !target.starts_with('-')) {
            let target = target
                .trim_start_matches('+')
                .split(':')
                .next()
                .unwrap_or_default();
            if search.find(target).is_some() {
                pending.add(Cow::Borrowed(target));
            } else {
                for name in self.target_modules(&config, root, target) {
                    pending.add(Cow::Owned(name));
                }
            }
        }
        let mut closure: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
        while let Some(module) = pending.queue.pop_front() {
            // Lean's own modules come with the toolchain.
            let Some((package, path)) = search.find(&module) else {
                continue;
            };
            let source = fs::read_to_string(&path).map_err(|source| Error::Io {
                operation: format!("read {}", path.display()),
                source,
            })?;
            closure.entry(package).or_default().insert(module);
            for_each_import(&source, |name| pending.add(name));
        }
        Ok(closure
            .into_iter()
            .map(|(name, modules)| (name.to_owned(), modules))
            .collect())
    }

    /// The modules of library or executable `name` in a `lakefile.toml`:
    /// its `root` or `roots` (the name by default) and the modules its
    /// `globs` match (`X.+` the submodules of `X`, `X.*` also `X`).
    pub fn target_modules(&self, config: &str, root: &Path, name: &str) -> Vec<String> {
        let Some(section) = config.split("\n[[").skip(1).find(|section| {
            (section.starts_with("lean_lib]]") || section.starts_with("lean_exe]]"))
                && setting(section, "name").first().map(String::as_str) == Some(name)
        }) else {
            return Vec::new();
        };
        let source = setting(section, "srcDir")
            .into_iter()
            .next()
            .map_or_else(|| root.to_owned(), |dir| root.join(dir));
        let mut modules = setting(section, "roots");
        modules.extend(setting(section, "root"));
        let globs = setting(section, "globs");
        if modules.is_empty() && globs.is_empty() {
            modules.push(name.to_owned());
        }
        for glob in globs {
            let pattern = Glob::parse(&glob);
            if let Some(name) = pattern.exact {
                modules.push(name.to_owned());
            }
            let Some(prefix) = pattern.below else {
                continue;
            };
            let dir = source.join(prefix.replace('.', "/"));
            if let Ok(files) = crate::project::files(&dir, "lean") {
                modules.extend(files.into_iter().filter_map(|file| {
                    let relative = file.strip_prefix(&source).ok()?.with_extension("");
                    Some(relative.to_str()?.replace('/', "."))
                }));
            }
        }
        modules
    }
}

/// One `[[lean_lib]]` table of a `lakefile.toml`, as Lake reads its modules.
struct Library {
    name: String,
    /// `roots`, else the library's name.
    roots: Vec<String>,
    /// `globs`, else one glob per root.
    globs: Vec<String>,
    /// `srcDir`, under the package directory.
    source: PathBuf,
}

/// A Lake glob can name one module, its strict submodules, or both.
struct Glob<'a> {
    exact: Option<&'a str>,
    below: Option<&'a str>,
}

impl<'a> Glob<'a> {
    fn parse(glob: &'a str) -> Self {
        let (exact, below) = match (glob.strip_suffix(".+"), glob.strip_suffix(".*")) {
            (Some(prefix), _) => (None, Some(prefix)),
            (_, Some(prefix)) => (Some(prefix), Some(prefix)),
            _ => (Some(glob), None),
        };
        Self { exact, below }
    }

    fn matches(&self, module: &str) -> bool {
        self.exact == Some(module)
            || self.below.is_some_and(|prefix| {
                module
                    .strip_prefix(prefix)
                    .is_some_and(|rest| rest.starts_with('.'))
            })
    }
}

impl Library {
    fn parse(config: &str, dir: &Path) -> Vec<Self> {
        format!("\n{config}")
            .split("\n[[")
            .filter(|section| section.starts_with("lean_lib]]"))
            .filter_map(|section| {
                let name = setting(section, "name").into_iter().next()?;
                let mut roots = setting(section, "roots");
                if roots.is_empty() {
                    roots.push(name.clone());
                }
                let mut globs = setting(section, "globs");
                if globs.is_empty() {
                    globs.clone_from(&roots);
                }
                let source = setting(section, "srcDir")
                    .into_iter()
                    .next()
                    .map_or_else(|| dir.to_owned(), |sub| dir.join(sub));
                Some(Self {
                    name,
                    roots,
                    globs,
                    source,
                })
            })
            .collect()
    }

    /// The roots under which the library claims every module.
    fn claimed_roots(&self) -> impl Iterator<Item = &String> {
        self.roots.iter().filter(|root| {
            self.globs
                .iter()
                .any(|glob| Glob::parse(glob).matches(root))
        })
    }
}

/// Library positions in declaration order, by exact module or strict prefix.
/// Like `LeanLibConfig.isBuildableModule`, a matching glob claims the module,
/// and a glob matching a library root also claims all its descendants.
#[derive(Default)]
struct Claims<'a> {
    exact: BTreeMap<&'a str, Vec<usize>>,
    below: BTreeMap<&'a str, Vec<usize>>,
}

impl<'a> Claims<'a> {
    fn add(&mut self, index: usize, glob: &'a str) {
        let pattern = Glob::parse(glob);
        if let Some(name) = pattern.exact {
            self.exact.entry(name).or_default().push(index);
        }
        if let Some(prefix) = pattern.below {
            self.below.entry(prefix).or_default().push(index);
        }
    }

    /// Could any module name be claimed by two declarations?
    fn may_overlap(&self) -> bool {
        let mut owners = Vec::new();
        let mut shared = |module: &str| {
            self.owners(module, &mut owners);
            owners.len() > 1
        };
        // A conflict involving an exact claim has to occur at its key.
        // Otherwise two strict prefixes match the same name. Both also
        // match the longer prefix followed by a dot (even for equal keys).
        self.exact.keys().any(|name| shared(name))
            || self
                .below
                .keys()
                .any(|prefix| shared(&format!("{prefix}.")))
    }

    fn owners(&self, module: &str, owners: &mut Vec<usize>) {
        owners.clear();
        if let Some(matches) = self.exact.get(module) {
            owners.extend(matches);
        }
        for (end, _) in module.match_indices('.') {
            if let Some(matches) = self.below.get(&module[..end]) {
                owners.extend(matches);
            }
        }
        // Several globs or roots can name the same library. Keep distinct
        // declarations even when their names coincide.
        owners.sort_unstable();
        owners.dedup();
    }
}

/// Fails when a module belongs to more than one Lake library of its package.
///
/// A build that reaches such a module through each library uses whichever
/// library's settings (its `needs`, its options) it reaches first, so the
/// module's trace, and with it the input hash a cache is keyed by, differs
/// between runs. The error names each module and its libraries. Only
/// packages with a `lakefile.toml` on disk are checked.
pub(crate) fn one_library(project: &Project, packages: &[Package]) -> Result<()> {
    let sources = Sources { roots: Vec::new() };
    let mut shared = Vec::new();
    for package in packages {
        let dir = project.root.join(&package.dir);
        let config = match fs::read_to_string(dir.join("lakefile.toml")) {
            Ok(config) => config,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(source) => {
                return Err(Error::Io {
                    operation: format!("read {}", dir.join("lakefile.toml").display()),
                    source,
                });
            }
        };
        let libraries = Library::parse(&config, &dir);
        if libraries.len() < 2 {
            continue;
        }
        let mut claims = Claims::default();
        for (index, library) in libraries.iter().enumerate() {
            for glob in &library.globs {
                claims.add(index, glob);
            }
            for root in library.claimed_roots() {
                claims.below.entry(root).or_default().push(index);
            }
        }
        // Disjoint declarations need no witnesses. Only target expansion
        // is best-effort: still walk every claimed root for its I/O errors.
        let may_overlap = claims.may_overlap();
        let mut modules = BTreeSet::new();
        for library in &libraries {
            if may_overlap {
                modules.extend(sources.target_modules(&config, &dir, &library.name));
            }
            for root in library.claimed_roots() {
                let folder = library.source.join(root.replace('.', "/"));
                let files = crate::project::files(&folder, "lean")?;
                if !may_overlap {
                    continue;
                }
                modules.insert(root.clone());
                for file in files {
                    let Some(module) =
                        file.strip_prefix(&library.source)
                            .ok()
                            .and_then(|relative| {
                                relative.with_extension("").to_str().map(str::to_owned)
                            })
                    else {
                        continue;
                    };
                    modules.insert(module.replace('/', "."));
                }
            }
        }
        let mut owners = Vec::new();
        for module in modules {
            claims.owners(&module, &mut owners);
            if owners.len() > 1 {
                let owners = owners
                    .iter()
                    .map(|&i| libraries[i].name.as_str())
                    .collect::<Vec<_>>();
                shared.push(format!(
                    "{module} (package {}): {}",
                    package.name,
                    owners.join(", ")
                ));
            }
        }
    }
    if shared.is_empty() {
        return Ok(());
    }
    let count = shared.len();
    shared.truncate(20);
    Err(crate::error::invalid(format!(
        "{count} module(s) belong to more than one Lake library, so a build uses \
         whichever library's settings it reaches first and their traces differ between \
         runs; narrow the `roots` or `globs` so each module has one library \
         (a library's default root, its name, claims every module under it):\n  {}",
        shared.join("\n  ")
    )))
}

// Both the recording and the published index store a sorted map. Borrow
// its strings in that order for binary search and linear merges.
#[derive(Default, Deserialize, Serialize)]
#[serde(crate = "covalence_lib_serde::serde", deny_unknown_fields)]
struct SortedIndex<'a> {
    #[serde(
        borrow,
        deserialize_with = "sorted_rows",
        serialize_with = "write_rows"
    )]
    modules: Vec<(&'a str, &'a str)>,
}

fn write_rows<S: Serializer>(
    rows: &[(&str, &str)],
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    serializer.collect_map(rows.iter().copied())
}

fn sorted_rows<'de, D: de::Deserializer<'de>>(
    reader: D,
) -> std::result::Result<Vec<(&'de str, &'de str)>, D::Error> {
    struct Rows;
    impl<'de> de::Visitor<'de> for Rows {
        type Value = Vec<(&'de str, &'de str)>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a sorted module index")
        }

        fn visit_map<M: de::MapAccess<'de>>(
            self,
            mut map: M,
        ) -> std::result::Result<Self::Value, M::Error> {
            let mut rows = Vec::new();
            while let Some((name, input)) = map.next_entry::<&str, &str>()? {
                if let Some(&(previous, _)) = rows.last()
                    && previous >= name
                {
                    return Err(de::Error::custom("module keys not strictly increasing"));
                }
                rows.push((name, input));
            }
            Ok(rows)
        }
    }
    reader.deserialize_map(Rows)
}

impl<'a> SortedIndex<'a> {
    fn parse(raw: &'a [u8], fallback: &'a mut Index) -> Result<Self> {
        if let Ok(index) = serde_json::from_slice(raw) {
            return Ok(index);
        }
        // Escapes need owned strings. Let the original decoder resolve
        // duplicate and unordered keys and report malformed input.
        *fallback = json(raw)?;
        Ok(Self {
            modules: fallback
                .modules
                .iter()
                .map(|(name, input)| (name.as_str(), input.as_str()))
                .collect(),
        })
    }

    /// Keep the recorded row on ties, even when its input will be filtered out.
    fn merge(&mut self, existing: &Self) {
        let mut merged = Vec::with_capacity(existing.modules.len() + self.modules.len());
        let mut old = existing.modules.iter().copied().peekable();
        for &(name, input) in &self.modules {
            while let Some(row) = old.next_if(|&(key, _)| key < name) {
                merged.push(row);
            }
            old.next_if(|&(key, _)| key == name);
            merged.push((name, input));
        }
        merged.extend(old);
        self.modules = merged;
    }

    fn retain_mapped<T>(&mut self, entries: &BTreeMap<String, T>) {
        // Inputs are hashes, so name order scatters lookups across the tree.
        // Only build a borrowed lookup table when it costs at most one key
        // per probe. A narrow recording can cover very little of a map.
        if entries.len() <= self.modules.len() {
            let keys: HashSet<_> = entries.keys().map(String::as_str).collect();
            self.modules.retain(|&(_, input)| keys.contains(input));
        } else {
            self.modules
                .retain(|&(_, input)| entries.contains_key(input));
        }
    }

    fn put(&self, kv: &dyn Kv, key: &str) -> Result<()> {
        let bytes = zstd::encode_all(&encode(self)?[..], 3).operation("encode module index")?;
        kv.put(key.as_bytes(), Bytes::from(bytes))
            .map_err(store_error("publish module index"))
    }
}

/// Publish only mapped modules. Git pins accumulate contributions from
/// different publishers; repository packages replace the previous index.
pub(crate) fn publish<T>(
    project: &Project,
    kv: &dyn Kv,
    scope: &str,
    package: &Package,
    commit: &str,
    entries: &BTreeMap<String, T>,
) -> Result<()> {
    let path = project.modules(&package.name);
    let raw = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(source) => {
            return Err(Error::Io {
                operation: format!("read {}", path.display()),
                source,
            });
        }
    };
    let mut local = Index::default();
    let mut recorded = SortedIndex::parse(&raw, &mut local)?;
    let key = project.modules_key(scope, package, commit)?;
    let published = Index::read(kv, &key)?;
    let mut remote = Index::default();
    // Equal bytes have already passed the full local decoder. The union
    // is identical too, but removing unmapped inputs can still change it.
    if published.as_deref() == Some(&raw) {
        let before = recorded.modules.len();
        recorded.retain_mapped(entries);
        if recorded.modules.len() == before {
            return Ok(());
        }
    } else {
        let existing = match published.as_deref() {
            Some(bytes) => SortedIndex::parse(bytes, &mut remote)?,
            None => SortedIndex::default(),
        };
        if matches!(package.source, Source::Git { .. }) && !existing.modules.is_empty() {
            recorded.merge(&existing);
        }
        recorded.retain_mapped(entries);
        if recorded.modules == existing.modules {
            return Ok(());
        }
    }
    if recorded.modules.is_empty() {
        return Ok(());
    }
    recorded.put(kv, &key)
}

#[derive(Debug, Default, PartialEq)]
struct Selection<'a> {
    found: usize,
    first_miss: Option<&'a str>,
    inputs: BTreeSet<String>,
}

/// Count exact hits, but select facet inputs even for absent module keys.
fn select<'a>(raw: &[u8], modules: &'a BTreeSet<String>) -> Result<Selection<'a>> {
    let mut selected = Selection::default();
    let Ok(index) = serde_json::from_slice::<SortedIndex<'_>>(raw) else {
        // Escapes need owned strings. Preserve last-wins duplicates, unordered
        // maps and all diagnostics by retrying the original decoder.
        let index: Index = json(raw)?;
        for module in modules {
            if index.modules.contains_key(module) {
                selected.found += 1;
            } else {
                selected.first_miss.get_or_insert(module);
            }
            selected.inputs.extend(index.inputs(module).cloned());
        }
        return Ok(selected);
    };
    let rows = index.modules;
    let mut facets = String::new();
    for module in modules {
        if let Ok(i) = rows.binary_search_by_key(&module.as_str(), |&(name, _)| name) {
            selected.found += 1;
            selected.inputs.insert(rows[i].1.to_owned());
        } else {
            selected.first_miss.get_or_insert(module);
        }
        // Submodules can sort between the exact key and its facets.
        facets.clear();
        facets.push_str(module);
        facets.push(':');
        let start = rows.partition_point(|&(name, _)| name < facets.as_str());
        for &(name, input) in &rows[start..] {
            if !name.starts_with(&facets) {
                break;
            }
            selected.inputs.insert(input.to_owned());
        }
    }
    Ok(selected)
}

/// One source walk serves both revision maps and the by-input snapshot.
#[derive(Default)]
pub(crate) struct Prefetch {
    pub closure: BTreeMap<String, BTreeSet<String>>,
    pub inputs: BTreeMap<String, BTreeSet<String>>,
    indexed: usize,
    // Only an isolated miss in the root can be left to demand.
    root_gap: Option<String>,
}

impl Prefetch {
    /// Only explicit modules: a library, executable or facet can build much
    /// more than the imports visible from its namesake source file.
    pub fn can_defer_seed(&self, targets: &[String], limit: usize) -> bool {
        let total = self.closure.values().map(BTreeSet::len).sum::<usize>();
        self.indexed > 0
            && total <= limit
            && total == self.indexed + usize::from(self.root_gap.is_some())
            && !targets.is_empty()
            && targets.iter().all(|target| {
                target.strip_prefix('+').is_some_and(|name| {
                    !name.contains([':', '+', '/', '\\'])
                        && self.root_gap.as_deref() != Some(name)
                        && self.closure.values().any(|modules| modules.contains(name))
                })
            })
    }
}

/// The inputs to place before a targeted build, by package: each module of
/// the `targets`' import closure that the index of the revision restored
/// (`commit` for this repository's packages, its pin for a Git dependency)
/// names.
pub(crate) fn prefetch(
    project: &Project,
    kv: &dyn Kv,
    scope: &str,
    packages: &[Package],
    commit: Option<&str>,
    targets: &[String],
) -> Result<Prefetch> {
    let closure = Sources::new(project, packages)?.closure(&project.root, targets)?;
    let wanted = packages
        .iter()
        .filter(|package| closure.contains_key(&package.name))
        .filter_map(|package| {
            let commit = match &package.source {
                crate::project::Source::Repository => commit?,
                crate::project::Source::Git { commit, .. } => commit.as_str(),
            };
            Some(
                project
                    .modules_key(scope, package, commit)
                    .map(|key| (package, key)),
            )
        })
        .collect::<Result<Vec<_>>>()?;
    // Release each index in the worker, not after the last package arrives.
    let selections = crate::storage::parallel(&wanted, |_, (package, key)| {
        Index::read(kv, key)?
            .as_deref()
            .map(|raw| select(raw, &closure[&package.name]))
            .transpose()
    })?;
    let mut inputs = BTreeMap::new();
    let (mut found, mut total) = (0, 0);
    let mut root_gap = None;
    for ((package, _), selection) in wanted.iter().zip(selections) {
        let size = closure[&package.name].len();
        total += size;
        if let Some(selected) = selection {
            // A new import in the root may have no row in the published
            // revision. Leave it to Lake, never invent an input for it.
            if package.name == packages[0].name && selected.found > 0 && selected.found + 1 == size
            {
                root_gap = selected.first_miss.map(str::to_owned);
            }
            found += selected.found;
            inputs.insert(package.name.clone(), selected.inputs);
        }
    }
    println!("Lake cache: prefetching {found} of the {total} workspace modules the targets import");
    Ok(Prefetch {
        closure,
        inputs,
        indexed: found,
        root_gap,
    })
}

/// A fully covered pin and, when unambiguous, its index from the same traces.
pub(crate) struct PinRecording {
    rows: BTreeMap<String, String>,
    index: Option<Index>,
}

impl PinRecording {
    /// Write and validate the mapping before advertising any of its inputs.
    pub(crate) fn write(self, build: &Path, mapping: &Path) -> Result<Index> {
        mapping::write(mapping, &self.rows)?;
        // Pool descriptors are not trusted. Check the entire file just as
        // Index::record does, even if no trace supplied an index key.
        let inputs = mapping::inputs(mapping)?;
        if let Some(index) = self.index
            && inputs.iter().eq(self.rows.keys())
        {
            return Ok(index);
        }
        Index::traced(build, |input| inputs.contains(input))
    }
}

/// The mapping a replay of Git dependency `package` would record, when the
/// pool's map of its pin already holds every output this build used: the
/// input of each trace in its build folder, which the root build just
/// checked. `None` when any input is missing from the map, so a replay must
/// record it; an incomplete map never stands in for a recording.
pub(crate) fn pooled_mapping(
    project: &Project,
    kv: &Arc<dyn Kv>,
    scope: &str,
    package: &Package,
) -> Result<Option<PinRecording>> {
    let Source::Git { commit, .. } = &package.source else {
        return Ok(None);
    };
    let remote = crate::pool::store(kv.clone(), scope)?;
    let local = crate::local::Local::open(project)?;
    let key = project.revision_key(scope, package, commit)?;
    let Some(root) = crate::storage::pointer(&**kv, &key)? else {
        return Ok(None);
    };
    let nodes = local.nodes();
    crate::pool::download_nodes(&remote, &*nodes, root)?;
    let map = covalence_cas_prolly::LexiconTree::open(nodes, root);
    let build = project.root.join(&package.dir).join(".lake/build");
    traced_outputs(&build, crate::pool::output_count(&map)?, |wanted| {
        crate::pool::outputs(&map, wanted)
    })
}

const PARALLEL_TRACES: usize = 256;
// After an early gap, parsing traces with long dependency lists can cost
// more than filtering saves. Keep small pins on the lazy path and budget
// at most one speculative trace per 128 map rows on larger pins.
const LARGE_PIN: u64 = 4096;
const ROWS_PER_TRACE: u64 = 128;

fn traced_outputs(
    build: &Path,
    pin_rows: u64,
    load: impl FnOnce(Option<&HashSet<&str>>) -> Result<BTreeMap<String, String>>,
) -> Result<Option<PinRecording>> {
    let walk = crate::project::files_with_kind(build, "trace");
    // Small dependencies can name their inputs before the pin scan, so a
    // narrow build need not hold an entire package's output descriptors.
    // Never read ahead through links or special files. Keep large walks
    // on the batched path, which can stop at the first coverage gap.
    let mut reads = Vec::new();
    let outputs = if pin_rows >= LARGE_PIN
        && let Ok((paths, true)) = &walk
        && paths.len() < PARALLEL_TRACES
        && paths.len() as u64 <= pin_rows / ROWS_PER_TRACE
    {
        for path in paths {
            let input = trace::input(path);
            // Stop at a definite gap too. A checked map key is always
            // 16 bytes, but a trace can contain an arbitrary string.
            let stop = match &input {
                Ok(Some(key)) => key.len() != 16,
                Ok(None) => false,
                Err(_) => true,
            };
            reads.push(input);
            if stop {
                break;
            }
        }
        let wanted = reads
            .iter()
            .filter_map(|r| r.as_ref().ok()?.as_deref())
            .collect();
        load(Some(&wanted))?
    } else {
        load(None)?
    };
    // Map errors precede walk errors. Consume buffered results in order:
    // a missing input still takes precedence over a later read failure.
    let (paths, regular) = walk?;
    covered_outputs(build, paths, outputs, regular, reads)
}

fn covered_outputs(
    build: &Path,
    paths: Vec<PathBuf>,
    mut outputs: BTreeMap<String, String>,
    regular: bool,
    reads: Vec<Result<Option<String>>>,
) -> Result<Option<PinRecording>> {
    let mut rows = BTreeMap::new();
    let mut index = (regular && !Index::linked_root(build)).then(Index::default);
    let mut include = |path: &Path, input: String| {
        use std::collections::btree_map::Entry;
        let row = match rows.entry(input) {
            Entry::Occupied(row) => row,
            Entry::Vacant(row) => {
                let Some(output) = outputs.remove(row.key()) else {
                    return false;
                };
                row.insert_entry(output)
            }
        };
        // Several names can share an input. A name collision, however,
        // needs the indexer's lib/lean then ir ordering.
        if let Some(candidate) = &mut index
            && let Some(name) = Index::trace_name(build, path)
            && candidate.modules.insert(name, row.key().clone()).is_some()
        {
            index = None;
        }
        true
    };
    // Don't start workers for a small dependency or a pin missing even
    // the first few inputs. Release processed paths as the mapping grows.
    let workers = if regular && paths.len() >= PARALLEL_TRACES {
        trace_workers()
    } else {
        1
    };
    let first = if workers == 1 { paths.len() } else { 32 };
    let mut paths = paths.into_iter();
    let mut reads = reads.into_iter();
    for path in paths.by_ref().take(first) {
        if let Some(input) = reads.next().unwrap_or_else(|| trace::input(&path))?
            && !include(&path, input)
        {
            return Ok(None);
        }
    }
    while !paths.as_slice().is_empty() {
        // Bound speculative reads on a partially covered pin. Keep errors
        // as ordered results: an earlier gap must still trigger a replay
        // even if another worker encounters a later unreadable file.
        let window: Vec<_> = paths.by_ref().take(1024).collect();
        let batches: Vec<_> = window.chunks(32).collect();
        let reads = crate::storage::parallel_with(workers, &batches, |_, batch| {
            Ok(batch
                .iter()
                .map(|path| trace::input(path))
                .collect::<Vec<_>>())
        })?;
        for (path, result) in window.iter().zip(reads.into_iter().flatten()) {
            if let Some(input) = result?
                && !include(path, input)
            {
                return Ok(None);
            }
        }
    }
    Ok(Some(PinRecording { rows, index }))
}

/// The quoted strings in `text`.
fn quoted(text: &str) -> Vec<String> {
    text.split('"')
        .skip(1)
        .step_by(2)
        .map(str::to_owned)
        .collect()
}

/// The string values of `key` in one TOML table, a string or an array.
pub(crate) fn setting(section: &str, key: &str) -> Vec<String> {
    let mut lines = section.lines();
    while let Some(line) = lines.next() {
        let Some(rest) = line.trim().strip_prefix(key) else {
            continue;
        };
        let Some(value) = rest.trim_start().strip_prefix('=') else {
            continue;
        };
        let value = value.split('#').next().unwrap_or_default();
        if !value.trim_start().starts_with('[') || value.contains(']') {
            return quoted(value);
        }
        let mut text = value.to_owned();
        for line in lines.by_ref() {
            let line = line.split('#').next().unwrap_or_default();
            text.push_str(line);
            if line.contains(']') {
                break;
            }
        }
        return quoted(&text);
    }
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deferral_counts_imports_across_packages_and_requires_every_target() {
        let mut plan = Prefetch {
            closure: BTreeMap::from([
                ("root".into(), BTreeSet::from(["A".into()])),
                ("dep".into(), BTreeSet::from(["B".into()])),
            ]),
            indexed: 2,
            ..Default::default()
        };
        let targets = ["+A".into()];
        assert!(plan.can_defer_seed(&targets, 2));
        assert!(!plan.can_defer_seed(&targets, 1));
        for other in ["A", "+A:olean", "+Missing", "--wfail", "++A"] {
            assert!(!plan.can_defer_seed(&["+A".into(), other.into()], 2));
        }
        plan.indexed = 1;
        assert!(!plan.can_defer_seed(&targets, 2));
    }

    #[test]
    fn one_unindexed_root_import_still_counts_toward_the_limit() {
        let dir = workspace(&[
            (
                "lake-manifest.json",
                r#"{"name":"demo","packages":[{"name":"dep","type":"path","dir":"dep"}]}"#,
            ),
            ("A.lean", "import New\nimport B"),
            ("New.lean", "import C"),
            ("dep/B.lean", ""),
            ("dep/C.lean", ""),
        ]);
        let project = Project {
            root: dir.path().to_owned(),
            repository: "example/demo".into(),
            workspace: String::new(),
            record: dir.path().join("record"),
            lean: Default::default(),
        };
        let packages = project.packages().unwrap();
        let commit = "a".repeat(40);
        let kv = covalence_kv_memory::MemoryKv::default();
        let put = |package, raw: &str| {
            let key = project.modules_key("t", package, &commit).unwrap();
            kv.put(
                key.as_bytes(),
                zstd::encode_all(raw.as_bytes(), 3).unwrap().into(),
            )
            .unwrap();
        };
        let targets = ["+A".into()];
        let plan = |targets: &[String]| {
            prefetch(&project, &kv, "t", &packages, Some(&commit), targets).unwrap()
        };
        put(&packages[0], r#"{"modules":{"A":"a"}}"#);
        assert!(!plan(&targets).can_defer_seed(&targets, 4));
        put(&packages[1], r#"{"modules":{"B":"b","C":"c"}}"#);
        let narrow = plan(&targets);
        assert!(narrow.can_defer_seed(&targets, 4));
        assert!(!narrow.can_defer_seed(&targets, 3));
        assert_eq!(narrow.inputs["demo"], BTreeSet::from(["a".into()]));
        assert_eq!(
            narrow.inputs["dep"],
            BTreeSet::from(["b".into(), "c".into()])
        );
        let explicit = ["+A".into(), "+New".into()];
        assert!(!plan(&explicit).can_defer_seed(&explicit, 4));
        fs::write(dir.path().join("Other.lean"), "").unwrap();
        fs::write(dir.path().join("New.lean"), "import C\nimport Other").unwrap();
        assert!(!plan(&targets).can_defer_seed(&targets, 5));
        put(
            &packages[0],
            r#"{"modules":{"A":"a","New":"n","Other":"o"}}"#,
        );
        put(&packages[1], r#"{"modules":{"B":"b"}}"#);
        assert!(!plan(&targets).can_defer_seed(&targets, 5));
    }

    #[test]
    fn prefetch_selection_matches_exact_and_facet_lookups() {
        let modules = ["A", "A:x", "B", "Missing", "β"].map(String::from).into();
        let sorted = r#"{"modules":{"A":"a","A.Sub":"skip","A:c":"c","A:x":"x","A:x:y":"y","A:z":"a","AA":"skip","B:c":"b","β":"z"}}"#;
        let expected = Selection {
            found: 3,
            first_miss: Some("B"),
            inputs: ["a", "b", "c", "x", "y", "z"].map(String::from).into(),
        };
        assert!(serde_json::from_str::<SortedIndex<'_>>(sorted).is_ok());
        assert_eq!(select(sorted.as_bytes(), &modules).unwrap(), expected);
        // Noncanonical inputs keep the original map semantics, including
        // duplicate names, escaped facets and an overwritten exact hit.
        let other = r#"{"modules":{"β":"z","A":"old","B:c":"b","A:x:y":"y","A:x":"x","\u0041:c":"c","A":"\u0061"}}"#;
        assert_eq!(select(other.as_bytes(), &modules).unwrap(), expected);
        let duplicate = br#"{"modules":{"A":"old","A":"new"}}"#;
        assert_eq!(
            select(duplicate, &modules).unwrap(),
            Selection {
                found: 1,
                first_miss: Some("A:x"),
                inputs: BTreeSet::from(["new".into()])
            }
        );
    }

    #[test]
    fn prefetch_checks_the_whole_index_before_returning_any_hits() {
        let modules = BTreeSet::from(["A".to_owned()]);
        for raw in [
            r#"{"modules":{"A":"a","Z":false}}"#,
            r#"{"modules":{"A":"a","Z":"z"}"#,
            r#"{"modules":{"A":"a"},"other":{}}"#,
            r#"{"modules":{"A":"a"},"modules":{}}"#,
            r#"{"modules":{"A":"a"}}{}"#,
        ] {
            let error = json::<Index>(raw.as_bytes()).err().unwrap();
            assert_eq!(
                select(raw.as_bytes(), &modules).unwrap_err().to_string(),
                error.to_string()
            );
        }
    }

    fn imports(source: &str) -> Vec<String> {
        let mut modules = Vec::new();
        for_each_import(source, |name| modules.push(name.into_owned()));
        modules
    }

    #[test]
    fn headers_name_every_import_form() {
        let source = "/- Copyright\n  notice -/\nmodule -- the module system\n\npublic import Mathlib.Data.Nat\nimport all Moria.A Moria.B\npublic meta import «riscv-zkvm».X\n-- a comment\nimport Std\n\nnamespace Moria\nimport Not.Header\n";
        assert_eq!(
            imports(source),
            [
                "Mathlib.Data.Nat",
                "Moria.A",
                "Moria.B",
                "riscv-zkvm.X",
                "Std"
            ]
        );
    }

    #[test]
    fn header_comments_keep_line_boundaries_and_nested_depth() {
        let source = "module -- /- not a block\r\n\
                      /- outer /- inner -/\r\nimport Hidden\n--/ public import A\n\
                      im/- joined -/port «β-γ».B -- import Hidden\n\
                      import C /- across\nlines -/ import D\n\
                      def x := 0\nimport TooLate";
        assert_eq!(imports(source), ["A", "β-γ.B", "C", "D"]);
        assert_eq!(imports("import A\n/- open\nimport Hidden"), ["A"]);
    }

    fn workspace(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (name, text) in files {
            let path = dir.path().join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        dir
    }

    #[test]
    fn replay_moves_each_traced_output_once_and_requires_coverage() {
        let trace = r#"{"depHash":"0000000000000001"}"#;
        let dir = workspace(&[
            ("A.trace", trace),
            ("ir/B.trace", trace),
            ("old.trace", "{}"),
        ]);
        let used = ("0000000000000001".to_owned(), "null".to_owned());
        let outputs = BTreeMap::from([used.clone(), ("0000000000000002".into(), "true".into())]);
        assert_eq!(
            traced_outputs(dir.path(), LARGE_PIN - 1, |wanted| {
                assert!(wanted.is_none());
                Ok(outputs.clone())
            })
            .unwrap()
            .map(|pin| pin.rows),
            Some(BTreeMap::from([used]))
        );
        fs::write(
            dir.path().join("C.trace"),
            r#"{"depHash":"0000000000000003"}"#,
        )
        .unwrap();
        assert!(
            traced_outputs(dir.path(), LARGE_PIN, |_| Ok(outputs))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn a_wider_walk_on_a_midsize_pin_stays_lazy_at_the_first_gap() {
        let dir = workspace(&[]);
        let build = dir.path();
        let limit = LARGE_PIN / ROWS_PER_TRACE;
        for i in 0..=limit {
            fs::write(
                build.join(format!("{i}.trace")),
                r#"{"depHash":"0000000000000001"}"#,
            )
            .unwrap();
        }
        for (rows, filtered) in [(LARGE_PIN, false), ((limit + 1) * ROWS_PER_TRACE, true)] {
            let pin = traced_outputs(build, rows, |wanted| {
                assert_eq!(wanted.is_some(), filtered);
                Ok(BTreeMap::new())
            })
            .unwrap();
            assert!(pin.is_none());
        }
    }

    #[test]
    fn narrow_pin_selects_distinct_inputs_and_uses_the_same_trace_reads() {
        let input = "0000000000000001";
        let trace = r#"{"depHash":"0000000000000001"}"#;
        let dir = workspace(&[
            ("lib/lean/A.trace", trace),
            ("lib/lean/B.trace", trace),
            ("old.trace", "{}"),
        ]);
        let build = dir.path();
        let pin = traced_outputs(build, LARGE_PIN, |wanted| {
            assert_eq!(wanted, Some(&HashSet::from([input])));
            fs::remove_dir_all(build.join("lib/lean")).unwrap();
            Ok(BTreeMap::from([(input.into(), "null".into())]))
        })
        .unwrap()
        .unwrap();
        assert_eq!(pin.rows.len(), 1);
        assert_eq!(
            pin.index.unwrap().modules,
            BTreeMap::from([
                ("A".to_owned(), input.to_owned()),
                ("B".to_owned(), input.to_owned()),
            ])
        );
    }

    #[test]
    fn pin_records_each_module_and_facet_but_checks_every_mapping_row() {
        let trace = r#"{"depHash":"0000000000000001"}"#;
        let dir = workspace(&[
            ("lib/lean/A/B.trace", trace),
            ("lib/lean/A/C.trace", trace),
            ("ir/A/B.c.o.trace", trace),
            ("lib/lean/Bad.trace", r#"{"depHash":"other"}x"#),
            ("extra.trace", r#"{"depHash":"0000000000000002"}"#),
        ]);
        let build = dir.path();
        let mapping = build.join("pin.jsonl");
        let input = "0000000000000001";
        let pin = |extra: &str| {
            let outputs = BTreeMap::from([
                (input.to_owned(), "null".to_owned()),
                ("0000000000000002".to_owned(), extra.to_owned()),
            ]);
            traced_outputs(build, LARGE_PIN, |_| Ok(outputs))
                .unwrap()
                .unwrap()
        };
        let valid = pin("true");
        assert!(valid.index.is_some());
        let index = valid.write(build, &mapping).unwrap();
        assert_eq!(
            index.modules,
            Index::record(build, &mapping).unwrap().modules
        );
        assert_eq!(index.modules.len(), 3);
        assert_eq!(index.modules["A.B:c.o"], input);
        let error = pin(r#""../bad""#).write(build, &mapping).err().unwrap();
        assert_eq!(error.to_string(), "invalid artifact filename");
    }

    #[test]
    fn pin_reindexes_collisions_and_linked_roots_in_index_order() {
        let first = r#"{"depHash":"0000000000000001"}"#;
        let last = r#"{"depHash":"0000000000000002"}"#;
        let dir = workspace(&[
            ("build/lib/lean/X:c.trace", first),
            ("build/ir/X.c.trace", last),
            ("build/other.trace", last),
        ]);
        let build = dir.path().join("build");
        let mapping = dir.path().join("pin.jsonl");
        let check = || {
            let outputs = BTreeMap::from([
                ("0000000000000001".to_owned(), "null".to_owned()),
                ("0000000000000002".to_owned(), "true".to_owned()),
            ]);
            let pin = traced_outputs(&build, LARGE_PIN, |_| Ok(outputs))
                .unwrap()
                .unwrap();
            assert!(pin.index.is_none());
            let index = pin.write(&build, &mapping).unwrap();
            assert_eq!(index.modules["X:c"], "0000000000000002");
        };
        check();
        let external = dir.path().join("external");
        fs::rename(build.join("ir"), &external).unwrap();
        std::os::unix::fs::symlink(external, build.join("ir")).unwrap();
        check();
    }

    #[test]
    fn pin_coverage_keeps_gaps_and_read_errors_in_walk_order() {
        let dir = workspace(&[
            ("hit.trace", r#"{"depHash":"old","depHash":"hit"}"#),
            ("gap.trace", r#"{"depHash":"gap"}"#),
            ("bad.trace", r#"{"depHash":"gap"}[]"#),
        ]);
        let root = dir.path();
        let used = ("hit".to_owned(), "null".to_owned());
        let outputs = BTreeMap::from([used.clone(), ("unused".into(), "[]".into())]);
        let check = |paths: &[PathBuf]| {
            covered_outputs(root, paths.to_vec(), outputs.clone(), true, Vec::new())
                .map(|pin| pin.map(|p| p.rows))
        };
        let buffered = |paths: Vec<PathBuf>| {
            let reads = paths.iter().map(|p| trace::input(p)).collect();
            covered_outputs(root, paths, outputs.clone(), true, reads)
        };
        let gap = root.join("gap.trace");
        let gone = root.join("gone.trace");
        assert!(buffered(vec![gap.clone(), gone.clone()]).unwrap().is_none());
        assert!(matches!(buffered(vec![gone, gap]), Err(Error::Io { .. })));
        let mut paths = vec![root.join("hit.trace"); 1200];
        paths[1030] = root.join("bad.trace");
        assert_eq!(check(&paths).unwrap(), Some(BTreeMap::from([used])));
        paths[1090] = root.join("gap.trace");
        paths[1170] = root.join("gone.trace");
        assert_eq!(check(&paths).unwrap(), None);
        paths.swap(1090, 1170);
        let Error::Io { operation, .. } = check(&paths).unwrap_err() else {
            panic!("expected read error")
        };
        assert_eq!(operation, format!("read {}", paths[1090].display()));
    }

    #[test]
    fn pin_walk_does_not_speculate_through_links() {
        let dir = workspace(&[("hit.trace", r#"{"depHash":"hit"}"#)]);
        let root = dir.path();
        std::os::unix::fs::symlink("missing", root.join("other.txt")).unwrap();
        assert!(crate::project::files_with_kind(root, "trace").unwrap().1);
        std::os::unix::fs::symlink("hit.trace", root.join("link.trace")).unwrap();
        let (paths, regular) = crate::project::files_with_kind(root, "trace").unwrap();
        assert!(!regular);
        assert_eq!(paths.len(), 2);
        let outputs = BTreeMap::from([("hit".to_owned(), "null".to_owned())]);
        assert_eq!(
            traced_outputs(root, LARGE_PIN, |wanted| {
                assert!(wanted.is_none());
                Ok(outputs.clone())
            })
            .unwrap()
            .map(|pin| pin.rows),
            Some(outputs)
        );
    }

    fn check(dir: &tempfile::TempDir) -> Result<()> {
        let project = Project {
            root: dir.path().to_owned(),
            repository: "example/demo".into(),
            workspace: String::new(),
            record: dir.path().join("record"),
            lean: Default::default(),
        };
        let package = Package {
            name: "demo".into(),
            source: crate::project::Source::Repository,
            dir: PathBuf::new(),
        };
        one_library(&project, &[package])
    }

    /// Erebor's shape: library `Demo` keeps its default root `Demo`, so it
    /// claims `Formal`'s modules too.
    const SHARED: &str = "name = \"demo\"\n[[lean_lib]]\nname = \"Formal\"\nroots = [\"Demo.Spec.Problem\"]\nglobs = [\"Demo.Spec.+\"]\n\n[[lean_lib]]\nname = \"Demo\"\nglobs = [\"Demo\", \"Demo.App.+\"]\nneeds = [\"records\"]\n";
    const SOURCES: [(&str, &str); 4] = [
        ("Demo.lean", "import Demo.App.Main\n"),
        ("Demo/App/Main.lean", "import Demo.Spec.Problem\n"),
        ("Demo/Spec/Problem.lean", "import Demo.Spec.Defs\n"),
        ("Demo/Spec/Defs.lean", "-- leaf\n"),
    ];

    #[test]
    fn a_module_two_libraries_claim_fails_naming_both() {
        let mut files = SOURCES.to_vec();
        files.push(("lakefile.toml", SHARED));
        let message = check(&workspace(&files)).unwrap_err().to_string();
        assert!(message.contains("2 module(s)"), "{message}");
        assert!(
            message.contains("Demo.Spec.Defs (package demo): Formal, Demo"),
            "{message}"
        );
        assert!(
            message.contains("Demo.Spec.Problem (package demo): Formal, Demo"),
            "{message}"
        );
        assert!(!message.contains("Demo.App.Main ("), "{message}");
    }

    #[test]
    fn libraries_with_disjoint_roots_pass() {
        let fixed = SHARED.replace(
            "name = \"Demo\"\n",
            "name = \"Demo\"\nroots = [\"Demo.App.Main\"]\n",
        );
        let mut files = SOURCES.to_vec();
        files.push(("lakefile.toml", &fixed));
        check(&workspace(&files)).unwrap();
    }

    #[test]
    fn an_exact_glob_can_conflict_with_an_implicit_subtree_without_files() {
        let config = r#"name = "demo"
[[lean_lib]]
name = "A"
[[lean_lib]]
name = "Other"
globs = ["A.B"]
"#;
        let message = check(&workspace(&[("lakefile.toml", config)]))
            .unwrap_err()
            .to_string();
        assert!(
            message.ends_with("A.B (package demo): A, Other"),
            "{message}"
        );
    }

    #[test]
    fn overlapping_strict_globs_need_a_shared_descendant() {
        let config = r#"name = "demo"
[[lean_lib]]
name = "Outer"
globs = ["A.+"]
[[lean_lib]]
name = "Inner"
globs = ["A.B.+"]
"#;
        let dir = workspace(&[
            ("lakefile.toml", config),
            ("A/B.lean", ""),
            ("A/BC/C.lean", ""),
        ]);
        check(&dir).unwrap();
        fs::create_dir(dir.path().join("A/B")).unwrap();
        fs::write(dir.path().join("A/B/C.lean"), "").unwrap();
        let message = check(&dir).unwrap_err().to_string();
        assert!(message.contains("1 module(s)"), "{message}");
        assert!(
            message.ends_with("A.B.C (package demo): Outer, Inner"),
            "{message}"
        );
    }

    #[test]
    fn disjoint_libraries_still_report_claimed_root_errors() {
        let config = r#"name = "demo"
[[lean_lib]]
name = "First"
[[lean_lib]]
name = "Second"
"#;
        let dir = workspace(&[("lakefile.toml", config), ("Second", "not a directory")]);
        let error = check(&dir).unwrap_err();
        assert!(matches!(error, Error::Io { operation, source }
            if operation == format!("read {}", dir.path().join("Second").display())
                && source.kind() == io::ErrorKind::NotADirectory));
    }

    #[test]
    fn claims_keep_declaration_order_and_count_each_library_once() {
        let config = r#"name = "demo"
[[lean_lib]]
name = "First"
globs = ["A.+", "A.B.*", "A.B"]
[[lean_lib]]
name = "Other"
roots = ["A"]
globs = ["A.B"]
[[lean_lib]]
name = "First"
globs = ["A.*"]
"#;
        let dir = workspace(&[
            ("lakefile.toml", config),
            ("A/B.lean", ""),
            ("A/B/C.lean", ""),
            ("AB/C.lean", ""),
        ]);
        let message = check(&dir).unwrap_err().to_string();
        assert!(message.contains("2 module(s)"), "{message}");
        assert!(
            message.ends_with(
                "A.B (package demo): First, Other, First\n  A.B.C (package demo): First, First"
            ),
            "{message}"
        );
    }

    #[test]
    fn globs_match_lakes_forms() {
        let glob_matches = |glob: &str, module: &str| Glob::parse(glob).matches(module);
        assert!(glob_matches("A.+", "A.B.C"));
        assert!(!glob_matches("A.+", "A"));
        assert!(glob_matches("A.*", "A"));
        assert!(glob_matches("A.*", "A.B"));
        assert!(!glob_matches("A.*", "AB.C"));
        assert!(glob_matches("A", "A"));
        assert!(!glob_matches("A", "A.B"));
    }

    #[test]
    fn namespace_search_keeps_split_packages_and_starts_fresh_each_walk() {
        let dir = workspace(&[
            ("first/Space/B.lean", ""),
            ("last/Space/A.lean", ""),
            ("last/Space/B.lean", ""),
            ("last/Space/C.lean", ""),
            ("early/Space.lean", ""),
        ]);
        let sources = Sources {
            roots: ["early", "first", "last"]
                .map(|name| (name.to_owned(), dir.path().join(name)))
                .into(),
        };
        let mut search = sources.search();
        assert_eq!(search.find("Space.A").unwrap().0, "last");
        assert_eq!(search.find("Space.B").unwrap().0, "first");
        assert_eq!(search.find("Space.C").unwrap().0, "last");
        assert_eq!(search.find("Space").unwrap().0, "early");
        fs::create_dir(dir.path().join("early/Space")).unwrap();
        fs::write(dir.path().join("early/Space/C.lean"), "").unwrap();
        let mut next = sources.search();
        assert_eq!(next.find("Space.A").unwrap().0, "last");
        assert_eq!(next.find("Space.C").unwrap().0, "early");
    }

    #[test]
    fn split_namespace_probes_only_as_far_as_needed_and_keeps_root_order() {
        let dir = workspace(&[
            ("first/N/A.lean", ""),
            ("gap/Other.lean", ""),
            ("middle/N/B.lean", ""),
            ("last/N/A.lean", ""),
            ("last/N/B.lean", ""),
            ("last/N/C.lean", ""),
        ]);
        let sources = Sources {
            roots: ["first", "gap", "middle", "last"]
                .map(|name| (name.to_owned(), dir.path().join(name)))
                .into(),
        };
        let mut search = sources.search();
        assert_eq!(search.find("N.A").unwrap().0, "first");
        assert_eq!(search.namespaces["N"].checked, 0);
        assert_eq!(search.find("N.B").unwrap().0, "middle");
        assert_eq!(search.namespaces["N"].checked, 3);
        assert_eq!(search.find("N.C").unwrap().0, "last");
        assert_eq!(search.namespaces["N"].candidates, [0, 2, 3]);
        assert!(matches!(search.lookup("N.D"), Lookup::Absent));
        assert_eq!(search.find("N.B").unwrap().0, "middle");
        assert_eq!(search.find("N.A").unwrap().0, "first");
    }

    #[test]
    fn uncertain_and_dangling_namespaces_after_a_gap_are_still_searched() {
        let dir = workspace(&[("N/A.lean", ""), ("last/N/B.lean", "")]);
        let root = dir.path();
        fs::create_dir(root.join("links")).unwrap();
        std::os::unix::fs::symlink("../missing", root.join("links/N")).unwrap();
        let sources = Sources {
            roots: ["", "gap", "links", "last"]
                .map(|name| (name.to_owned(), root.join(name)))
                .into(),
        };
        let mut search = sources.search();
        assert!(search.find("N.A").is_some());
        assert!(matches!(search.lookup("N.C"), Lookup::Absent));
        // A dangling link is not a missing namespace. A later lookup
        // must see errors through the link, not remember an absent root.
        std::os::unix::fs::symlink("missing", root.join("missing")).unwrap();
        assert!(matches!(search.lookup("N.D"), Lookup::Uncertain));
        assert_eq!(search.find("N.B").unwrap().0, "last");
    }

    #[test]
    fn an_unreadable_namespace_does_not_count_as_absent_or_hide_a_later_match() {
        let dir = workspace(&[("last/Loop/C.lean", "")]);
        std::os::unix::fs::symlink("Loop", dir.path().join("Loop")).unwrap();
        let sources = Sources {
            roots: vec![
                ("first".into(), dir.path().to_owned()),
                ("last".into(), dir.path().join("last")),
            ],
        };
        let mut search = sources.search();
        for module in ["Loop.A", "Loop.B"] {
            assert!(matches!(search.lookup(module), Lookup::Uncertain));
        }
        assert_eq!(search.find("Loop.C").unwrap().0, "last");
    }

    #[test]
    fn shared_imports_keep_the_first_breadth_first_read_error() {
        let dir = workspace(&[
            ("Root.lean", "import B A B\n"),
            ("B.lean", "import Root «Shared» Shared\n"),
            ("A.lean", "import Earlier Shared\n"),
            ("Shared.lean", "import B\n"),
            ("Earlier.lean", ""),
        ]);
        let root = dir.path();
        let sources = Sources {
            roots: vec![("demo".to_owned(), root.to_owned())],
        };
        let walk = || sources.closure(root, &["+Root".into(), "Root:olean".into()]);
        assert_eq!(walk().unwrap()["demo"].len(), 5);
        // Even a byte after the header must abort the walk. A follows B
        // but precedes either of their imports, regardless of sort order.
        for name in ["Earlier", "Shared", "A"] {
            let path = root.join(format!("{name}.lean"));
            fs::write(&path, b"def x := 1\n\xff").unwrap();
            let Error::Io { operation, source } = walk().unwrap_err() else {
                panic!("expected source read error");
            };
            assert_eq!(operation, format!("read {}", path.display()));
            assert_eq!(source.kind(), io::ErrorKind::InvalidData);
        }
    }

    #[test]
    fn closures_follow_imports_through_packages_and_toml_targets() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let files: [(&str, &str); 7] = [
            (
                "lakefile.toml",
                "name = \"demo\"\n[[lean_lib]]\nname = \"Demo\"\nglobs = [\n  \"Demo.+\", # all\n]\n[[lean_exe]]\nname = \"tool\"\nroot = \"Main\"\nsrcDir = \"tools\"\n",
            ),
            (
                "Demo/A.lean",
                "module\npublic import Demo.B\nimport Dep.X\n",
            ),
            ("Demo/B.lean", "import Init\n"),
            ("Demo/Unused.lean", "import Dep.Y\n"),
            ("tools/Main.lean", "import Demo.A\n"),
            ("dep/lakefile.toml", "name = \"dep\"\n"),
            ("dep/Dep/X.lean", "-- leaf\n"),
        ];
        for (name, text) in files {
            let path = root.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        let sources = Sources {
            roots: vec![
                ("demo".into(), root.to_owned()),
                ("demo".into(), root.join("tools")),
                ("dep".into(), root.join("dep")),
            ],
        };
        let set = |items: &[&str]| {
            items
                .iter()
                .map(|item| (*item).to_owned())
                .collect::<BTreeSet<_>>()
        };
        let tool = sources.closure(root, &["tool".into()]).unwrap();
        assert_eq!(tool["demo"], set(&["Demo.A", "Demo.B", "Main"]));
        assert_eq!(tool["dep"], set(&["Dep.X"]));
        let module = sources.closure(root, &["Demo.B".into()]).unwrap();
        assert_eq!(module["demo"], set(&["Demo.B"]));
        let library = sources
            .closure(root, &["Demo".into(), "--wfail".into()])
            .unwrap();
        assert_eq!(library["demo"], set(&["Demo.A", "Demo.B", "Demo.Unused"]));
        assert!(
            sources
                .closure(root, &["missing".into()])
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn publication_resolves_overrides_before_filtering_and_preserves_wire_bytes() {
        let dir = workspace(&[]);
        let project = Project {
            root: dir.path().to_owned(),
            repository: "example/demo".into(),
            workspace: String::new(),
            record: dir.path().to_owned(),
            lean: Default::default(),
        };
        let commit = "a".repeat(40);
        let mut package = Package {
            name: "demo".into(),
            source: Source::Git {
                repository: project.repository.clone(),
                commit: commit.clone(),
            },
            dir: PathBuf::new(),
        };
        let entries = ["old", "new", "kept"]
            .map(|input| (input.to_owned(), ()))
            .into();
        let kv = covalence_kv_memory::MemoryKv::default();
        let key = project.modules_key("t", &package, &commit).unwrap();
        let path = project.modules(&package.name);
        let frame = |raw: &str| zstd::encode_all(raw.as_bytes(), 3).unwrap();
        let read = || kv.get(key.as_bytes()).unwrap().unwrap();
        let run = |package: &Package| publish(&project, &kv, "t", package, &commit, &entries);
        run(&package).unwrap();
        assert!(Index::read(&kv, &key).unwrap().is_none());
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let old = r#"{"modules":{"A":"old","B":"old","C":"kept","Z":"kept"}}"#;
        let updated = r#"{"modules":{"A":"new","B":"missing","D":"new"}}"#;
        for recorded in [
            updated,
            r#"{"modules":{"D":"new","B":"missing","A":"old","\u0041":"n\u0065w"}}"#,
        ] {
            kv.put(key.as_bytes(), frame(old).into()).unwrap();
            fs::write(&path, recorded).unwrap();
            run(&package).unwrap();
            assert_eq!(
                &read()[..],
                frame(r#"{"modules":{"A":"new","C":"kept","D":"new","Z":"kept"}}"#)
            );
        }
        // Identical documents can still contain a now unmapped input.
        kv.put(key.as_bytes(), frame(updated).into()).unwrap();
        fs::write(&path, updated).unwrap();
        run(&package).unwrap();
        let expected = frame(r#"{"modules":{"A":"new","D":"new"}}"#);
        assert_eq!(&read()[..], expected);
        package.source = Source::Repository;
        kv.put(key.as_bytes(), frame(old).into()).unwrap();
        run(&package).unwrap();
        assert_eq!(&read()[..], expected);
        fs::write(&path, r#"{"modules":{"A":"missing"}}"#).unwrap();
        run(&package).unwrap();
        assert_eq!(&read()[..], expected);

        // Replacement must still validate the complete previous document.
        for bad in [
            frame(r#"{"modules":{"A":"old","Z":false}}"#),
            frame(old)[..6].to_vec(),
        ] {
            kv.put(key.as_bytes(), bad.clone().into()).unwrap();
            fs::write(&path, updated).unwrap();
            assert!(run(&package).is_err());
            assert_eq!(&read()[..], bad);
        }
    }

    #[test]
    fn batched_index_filters_whole_traces_and_keeps_facet_precedence() {
        let dir = workspace(&[
            ("lib/lean/Demo:A.trace", r#"{"depHash":"shadowed"}"#),
            ("ir/Demo.A.trace", r#"{"depHash":"facet"}"#),
            ("lib/lean/Stub.trace", r#"{"depHash":"incomplete"}x"#),
        ]);
        let build = dir.path();
        let lib = build.join("lib/lean");
        // A dotted lib stem is not a module trace. Do not even read it.
        std::os::unix::fs::symlink("missing", lib.join("Skip.o.trace")).unwrap();
        let mut expected = BTreeMap::from([("Demo:A".to_owned(), "facet".to_owned())]);
        for i in 0..513 {
            let name = format!("M{i}");
            let hash = if i % 3 == 0 {
                "unmapped".to_owned()
            } else {
                let hash = format!("{i:016x}");
                expected.insert(name.clone(), hash.clone());
                hash
            };
            fs::write(
                lib.join(format!("{name}.trace")),
                format!(r#"{{"depHash":"old","depHash":"{hash}"}}"#),
            )
            .unwrap();
        }
        let index = Index::traced(build, |hash| hash != "unmapped").unwrap();
        assert_eq!(index.modules, expected);
    }

    #[test]
    fn batched_index_reports_the_first_unreadable_trace_in_walk_order() {
        let dir = workspace(&[("target", r#"{"depHash":"used"}"#)]);
        let build = dir.path();
        let lib = build.join("lib/lean");
        fs::create_dir_all(&lib).unwrap();
        for i in 0..385 {
            std::os::unix::fs::symlink(build.join("target"), lib.join(format!("M{i}.trace")))
                .unwrap();
        }
        assert_eq!(Index::traced(build, |_| true).unwrap().modules.len(), 385);
        // Break every link without changing the directory's enumeration.
        let paths = crate::project::files(&lib, "trace").unwrap();
        fs::remove_file(build.join("target")).unwrap();
        let Err(Error::Io { operation, .. }) = Index::traced(build, |_| true) else {
            panic!("expected an unreadable trace");
        };
        assert_eq!(operation, format!("read {}", paths[0].display()));
    }

    #[test]
    fn indexes_record_modules_whose_trace_names_a_recorded_input() {
        let dir = tempfile::tempdir().unwrap();
        let build = dir.path().join("build");
        fs::create_dir_all(build.join("lib/lean/Demo")).unwrap();
        let trace = |name: &str, input: &str| {
            fs::write(
                build.join(name),
                format!(r#"{{"depHash": "{input}", "outputs": {{}}}}"#),
            )
            .unwrap();
        };
        trace("lib/lean/Demo/A.trace", "00000000000000aa");
        trace("lib/lean/Demo.trace", "00000000000000bb");
        trace("lib/lean/Demo/Stale.trace", "00000000000000cc");
        fs::create_dir_all(build.join("ir/Demo")).unwrap();
        trace("ir/Demo/A.c.o.export.trace", "00000000000000dd");
        let mapping = dir.path().join("demo.jsonl");
        fs::write(
            &mapping,
            "\"2026-03-17\"\n[\"00000000000000aa\",\"00000000000000a1.ltar\"]\n[\"00000000000000bb\",\"00000000000000b1.ltar\"]\n[\"00000000000000dd\",\"00000000000000d1.o\"]\n",
        )
        .unwrap();
        let index = Index::record(&build, &mapping).unwrap();
        assert_eq!(
            index.modules,
            BTreeMap::from([
                ("Demo".into(), "00000000000000bb".into()),
                ("Demo.A".into(), "00000000000000aa".into()),
                ("Demo.A:c.o.export".into(), "00000000000000dd".into()),
            ])
        );
        assert_eq!(
            index.inputs("Demo.A").collect::<Vec<_>>(),
            ["00000000000000aa", "00000000000000dd"]
        );
        assert_eq!(
            index.inputs("Demo").collect::<Vec<_>>(),
            ["00000000000000bb"]
        );
        let kv = covalence_kv_memory::MemoryKv::default();
        let key = "lake/t/modules/o/r/c/demo";
        SortedIndex::parse(&encode(&index).unwrap(), &mut Index::default())
            .unwrap()
            .put(&kv, key)
            .unwrap();
        let read: Index = json(&Index::read(&kv, key).unwrap().unwrap()).unwrap();
        assert_eq!(read.modules, index.modules);
        assert!(Index::read(&kv, "absent").unwrap().is_none());
    }
}
