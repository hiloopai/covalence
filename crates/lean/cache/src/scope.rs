//! `scope`: the part of a list of Lake targets that a diff can change.
//!
//! A module's Lake trace covers its source, its imports' outputs, the
//! toolchain, the workspace's configuration and the `needs` of its library.
//! A change from `base` therefore reaches each changed module and every
//! module importing it, and the modules of a library whose `needs` input
//! changed. Lake does not trace files a module reads while elaborating, so
//! `include_str` and `include_bytes` readers count as changed too.
//!
//! Anything else returns the targets unchanged: a change to a package's
//! Lake configuration, its manifest or the toolchain, a workspace this
//! cannot read (a `lakefile.lean`), and any changed file it cannot attribute
//! to a module. Callers name the files Lake never reads with `--exclude`.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    fs, io,
    path::{Component, Path, PathBuf},
    process::Command,
    sync::Arc,
};

use crate::{
    error::{Error, IoResult, Result, invalid},
    modules::{Lookup, Search, Sources, for_each_import, setting},
    project::{Project, Source, output},
};

/// Files whose change can change every module's trace.
const CONFIG: [&str; 4] = [
    "lakefile.toml",
    "lakefile.lean",
    "lake-manifest.json",
    "lean-toolchain",
];

/// The `targets` a change from `base` can affect, narrowed to modules
/// (`+Module`) inside a library. `excludes` are Git glob pathspecs, from the
/// repository's root, of files Lake never reads.
pub(crate) fn scope(
    project: &Project,
    base: &str,
    excludes: &[String],
    targets: &[String],
) -> Result<Vec<String>> {
    if targets.is_empty() {
        return Err(invalid("scope needs the targets to narrow"));
    }
    if let Some(option) = targets.iter().find(|target| target.starts_with('-')) {
        return Err(invalid(format!(
            "scope takes Lake targets, not options such as {option}"
        )));
    }
    let changed = changed(&project.root, base, excludes)?;
    let (targets, reason) = narrow(project, &changed, targets)?;
    match reason {
        Some(reason) => eprintln!("Lake cache: scope is every target: {reason}"),
        None => eprintln!(
            "Lake cache: scope is {} target(s) for {} changed file(s)",
            targets.len(),
            changed.len()
        ),
    }
    Ok(targets)
}

/// Every file that differs between `base` and the working tree, untracked
/// files included, as absolute paths.
fn changed(root: &Path, base: &str, excludes: &[String]) -> Result<BTreeSet<PathBuf>> {
    let git = |args: &[&str]| {
        let mut command = Command::new("git");
        command.current_dir(root).args(args).arg("--").arg(":(top)");
        command.args(
            excludes
                .iter()
                .map(|pattern| format!(":(top,glob,exclude){pattern}")),
        );
        output("git", &mut command)
    };
    let top = PathBuf::from(output(
        "git",
        Command::new("git")
            .current_dir(root)
            .args(["rev-parse", "--show-toplevel"]),
    )?);
    let tracked = git(&["diff", "--name-only", "--no-renames", "-z", base])?;
    let untracked = git(&[
        "ls-files",
        "--full-name",
        "--others",
        "--exclude-standard",
        "-z",
    ])?;
    Ok(tracked
        .split('\0')
        .chain(untracked.split('\0'))
        .filter(|path| !path.is_empty())
        .map(|path| top.join(path))
        .collect())
}

/// `path` without `.` and `..` components, which Git paths and source
/// folders such as `../..` can hold.
fn normal(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// One package of this repository: the root or a path dependency.
struct Package {
    dir: PathBuf,
    config: String,
}

// Readers share a frozen view of the graph for one batch. Only names
// first seen in this batch need to outlive the source text as strings.
enum Import {
    Known(usize),
    New(String),
}

/// Keep only edges, not a batch of potentially large source files.
struct Edges {
    imports: Vec<Import>,
    includes: Vec<String>,
}

fn read_edges(path: &Path, ids: &HashMap<Arc<str>, usize>) -> Result<Edges> {
    let source = fs::read_to_string(path).map_err(|source| Error::Io {
        operation: format!("read {}", path.display()),
        source,
    })?;
    let mut imports = Vec::new();
    for_each_import(&source, |name| {
        imports.push(match ids.get(name.as_ref()) {
            Some(&id) => Import::Known(id),
            None => Import::New(name.into_owned()),
        });
    });
    Ok(Edges {
        imports,
        includes: includes(&source),
    })
}

#[derive(Debug, PartialEq, Eq)]
enum Resolution {
    // Not yet probed, or an uncertain lookup that must be retried.
    Unresolved,
    Absent,
    Local,
}

struct Node {
    name: Arc<str>,
    resolution: Resolution,
    importers: Vec<usize>,
}

/// Store each name once. Both change propagation and library reduction
/// need only reverse edges, including those from missing imports.
struct Graph<'s> {
    search: Search<'s>,
    ids: HashMap<Arc<str>, usize>,
    nodes: Vec<Node>,
}

impl<'s> Graph<'s> {
    fn new(sources: &'s Sources) -> Self {
        Self {
            search: sources.search(),
            ids: HashMap::new(),
            nodes: Vec::new(),
        }
    }

    fn intern(&mut self, module: &str) -> usize {
        if let Some(&id) = self.ids.get(module) {
            return id;
        }
        let id = self.nodes.len();
        let name: Arc<str> = Arc::from(module);
        self.ids.insert(Arc::clone(&name), id);
        self.nodes.push(Node {
            name,
            resolution: Resolution::Unresolved,
            importers: Vec::new(),
        });
        id
    }

    // Keep target membership as IDs rather than retaining every expanded
    // module name a second time for the final library reduction.
    fn modules(&mut self, names: Vec<String>) -> Vec<usize> {
        names.into_iter().map(|name| self.intern(&name)).collect()
    }

    fn add(
        &mut self,
        start: &[usize],
        mut on_source: impl FnMut(&str, &Path, Vec<String>),
    ) -> Result<()> {
        let mut queue: VecDeque<_> = start.iter().copied().collect();
        while !queue.is_empty() {
            // Resolve names in walk order. Reserve each hit immediately so
            // duplicate imports in the same batch still read one file.
            let mut batch = Vec::new();
            for id in queue.drain(..queue.len().min(1024)) {
                let node = &mut self.nodes[id];
                if node.resolution != Resolution::Unresolved {
                    continue;
                }
                match self.search.lookup(&node.name) {
                    Lookup::Found(_, path) => {
                        node.resolution = Resolution::Local;
                        batch.push((id, path));
                    }
                    Lookup::Absent => node.resolution = Resolution::Absent,
                    Lookup::Uncertain => {}
                }
            }
            // Only fan out wide frontiers. Return read errors as ordered
            // results, not worker failures: the first in queue order wins.
            let results = if batch.len() < 64 {
                batch
                    .iter()
                    .map(|(_, path)| read_edges(path, &self.ids))
                    .collect()
            } else {
                crate::storage::parallel_with(2, &batch, |_, (_, path)| {
                    Ok(read_edges(path, &self.ids))
                })?
            };
            for ((id, path), result) in batch.into_iter().zip(results) {
                let edges = result?;
                for import in edges.imports {
                    let dependency = match import {
                        Import::Known(id) => id,
                        Import::New(name) => self.intern(&name),
                    };
                    self.nodes[dependency].importers.push(id);
                    queue.push_back(dependency);
                }
                on_source(&self.nodes[id].name, &path, edges.includes);
            }
        }
        Ok(())
    }

    fn affected(&self, mut queue: Vec<usize>) -> Vec<bool> {
        let mut affected = vec![false; self.nodes.len()];
        while let Some(id) = queue.pop() {
            if !affected[id] {
                affected[id] = true;
                queue.extend(&self.nodes[id].importers);
            }
        }

        affected
    }
}

/// What a target stands for: modules, or a target this cannot read.
enum Target {
    Library(Vec<usize>),
    Modules(Vec<usize>),
    Unknown,
}

/// The narrowed targets, or all of them with the reason.
fn narrow(
    project: &Project,
    changed: &BTreeSet<PathBuf>,
    targets: &[String],
) -> Result<(Vec<String>, Option<String>)> {
    let everything = |reason: String| Ok((targets.to_vec(), Some(reason)));
    // Any Lake configuration, also one of a workspace elsewhere in the repository.
    if let Some(path) = changed.iter().find(|path| {
        path.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| CONFIG.contains(&name))
    }) {
        return everything(format!("{} changed", path.display()));
    }
    let all = project.packages()?;
    let ours: Vec<_> = all
        .into_iter()
        .filter(|package| package.source == Source::Repository)
        .collect();
    let mut packages = Vec::new();
    for package in &ours {
        let dir = normal(&project.root.join(&package.dir));
        let config = match fs::read_to_string(dir.join("lakefile.toml")) {
            Ok(config) => config,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return everything(format!("{} has no lakefile.toml", package.name));
            }
            Err(source) => {
                return Err(Error::Io {
                    operation: format!("read {}", dir.join("lakefile.toml").display()),
                    source,
                });
            }
        };
        packages.push(Package { dir, config });
    }
    let sources = Sources::new(project, &ours)?;
    let mut graph = Graph::new(&sources);
    let root = &packages[0];
    let kinds: Vec<Target> = targets
        .iter()
        .map(|target| {
            // Lake reads a bare name as a library or executable before a module.
            if let Some(module) = target.strip_prefix('+') {
                return Target::Modules(vec![graph.intern(module)]);
            }
            let modules = || sources.target_modules(&root.config, &root.dir, target);
            match section(&root.config, target) {
                Some("lean_lib") => Target::Library(graph.modules(modules())),
                Some(_) => Target::Modules(graph.modules(modules())),
                None if graph.search.find(target).is_some() => {
                    Target::Modules(vec![graph.intern(target)])
                }
                None => Target::Unknown,
            }
        })
        .collect();
    let mut seeds = BTreeSet::new();
    let mut attributed = BTreeSet::new();
    for path in changed {
        if path
            .extension()
            .is_some_and(|extension| extension == "lean")
        {
            attributed.insert(path);
            for (_, dir) in sources.roots() {
                if let Ok(relative) = path.strip_prefix(normal(dir)) {
                    let module = relative.with_extension("");
                    if let Some(module) = module.to_str() {
                        seeds.insert(module.replace('/', "."));
                    }
                }
            }
        }
    }
    let mut track_includes = |module: &str, file: &Path, paths: Vec<String>| {
        let dir = file.parent().unwrap_or(file);
        for included in paths {
            if let Some(path) = changed.get(&normal(&dir.join(included))) {
                seeds.insert(module.to_owned());
                attributed.insert(path);
            }
        }
    };
    let mut reread = BTreeMap::new();
    for kind in &kinds {
        if let Target::Library(modules) | Target::Modules(modules) = kind {
            graph.add(modules, |module, path, paths| {
                // Removing .. across a symlink can name a different file. Preserve
                // the normalized include read and its error order for those paths.
                if path.components().any(|part| part == Component::ParentDir) {
                    reread.insert(module.to_owned(), normal(path));
                } else {
                    track_includes(module, path, paths);
                }
            })?;
        }
    }
    for (module, file) in reread {
        let source = fs::read_to_string(&file).operation(format!("read {}", file.display()))?;
        track_includes(&module, &file, includes(&source));
    }
    let mut changed_modules = Vec::new();
    for package in &packages {
        for (library, needs) in needs(&package.config, &package.dir) {
            let reached: Vec<_> = match needs {
                Some(paths) => changed
                    .iter()
                    .filter(|changed| paths.iter().any(|path| changed.starts_with(path)))
                    .collect(),
                // A need on another target: any change can reach it.
                None => changed.iter().collect(),
            };
            if !reached.is_empty() {
                attributed.extend(reached);
                let modules = sources.target_modules(&package.config, &package.dir, &library);
                // Only the original target graph can attribute included files.
                let ids = graph.modules(modules);
                graph.add(&ids, |_, _, _| {})?;
                changed_modules.extend(ids);
            }
        }
    }
    if let Some(path) = changed.iter().find(|path| !attributed.contains(path)) {
        return everything(format!(
            "{} is no module, included file or `needs` input; --exclude it if Lake never reads it",
            path.display()
        ));
    }

    changed_modules.extend(seeds.iter().filter_map(|name| graph.ids.get(name.as_str())));
    let affected = graph.affected(changed_modules);
    // A deleted seed can mark callers without being a local target itself.
    let affected_local =
        |&id: &usize| affected[id] && graph.nodes[id].resolution == Resolution::Local;
    let mut member = vec![false; graph.nodes.len()];
    let mut narrowed = Vec::new();
    for (target, kind) in targets.iter().zip(&kinds) {
        match kind {
            Target::Unknown => narrowed.push(target.clone()),
            Target::Modules(modules) => {
                if modules.iter().any(affected_local) {
                    narrowed.push(target.clone());
                }
            }
            // A library's affected modules, less those another one imports:
            // Lake builds a module's imports first.
            Target::Library(modules) => {
                // Mark the whole library before testing importers. Clear only
                // its own marks afterwards: libraries can overlap.
                for &id in modules {
                    member[id] = affected_local(&id);
                }
                let mut roots = Vec::new();
                for &id in modules {
                    let node = &graph.nodes[id];
                    if member[id] && !node.importers.iter().any(|&other| member[other]) {
                        roots.push(node.name.as_ref());
                    }
                }
                for &id in modules {
                    member[id] = false;
                }
                roots.sort_unstable();
                roots.dedup();
                narrowed.extend(roots.into_iter().map(|name| format!("+{name}")));
            }
        }
    }
    let mut seen = BTreeSet::new();
    narrowed.retain(|target| seen.insert(target.clone()));
    Ok((narrowed, None))
}

/// `lean_lib` or `lean_exe`, for the table of target `name`.
fn section(config: &str, name: &str) -> Option<&'static str> {
    config.split("\n[[").skip(1).find_map(|section| {
        let kind = ["lean_lib", "lean_exe"]
            .into_iter()
            .find(|kind| section.starts_with(&format!("{kind}]]")))?;
        (setting(section, "name").first().map(String::as_str) == Some(name)).then_some(kind)
    })
}

/// Each library with `needs`, and the paths of those inputs; `None` when a
/// need is not an `input_dir` or `input_file` of this package.
fn needs(config: &str, dir: &Path) -> Vec<(String, Option<Vec<PathBuf>>)> {
    let sections: Vec<&str> = config.split("\n[[").skip(1).collect();
    let inputs: BTreeMap<String, PathBuf> = sections
        .iter()
        .filter(|section| section.starts_with("input_dir]]") || section.starts_with("input_file]]"))
        .filter_map(|section| {
            let name = setting(section, "name").into_iter().next()?;
            let path = setting(section, "path").into_iter().next()?;
            Some((name, normal(&dir.join(path))))
        })
        .collect();
    sections
        .iter()
        .filter(|section| section.starts_with("lean_lib]]"))
        .filter_map(|section| {
            let needs = setting(section, "needs");
            if needs.is_empty() {
                return None;
            }
            let name = setting(section, "name").into_iter().next()?;
            let paths = needs
                .iter()
                .map(|need| inputs.get(need).cloned())
                .collect::<Option<Vec<_>>>();
            Some((name, paths))
        })
        .collect()
}

/// The paths of the `include_str` and `include_bytes` terms in `source`.
fn includes(source: &str) -> Vec<String> {
    source
        .match_indices("include_")
        .filter_map(|(at, prefix)| {
            let rest = &source[at + prefix.len()..];
            let arg = rest
                .strip_prefix("str")
                .or_else(|| rest.strip_prefix("bytes"))?;
            let literal = arg.trim_start().strip_prefix('"')?;
            Some(literal.split_once('"')?.0.to_owned())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(root: &Path, args: &[&str]) {
        let status = Command::new("git")
            .current_dir(root)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }

    fn write(root: &Path, name: &str, text: &str) {
        let path = root.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    /// A committed workspace: library `Demo` (`Demo.*`), whose `Demo.Data`
    /// reads `data/table.txt`; library `Self` with a `needs` input; tool
    /// `tool` on `Demo.A`; and path dependency `dep`, which `Demo.A` imports.
    fn workspace() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let files = [
            (
                "lakefile.toml",
                "name = \"demo\"\n[[require]]\nname = \"dep\"\npath = \"dep\"\n[[lean_lib]]\nname = \"Demo\"\nglobs = [\"Demo.*\"]\n[[lean_lib]]\nname = \"Self\"\nsrcDir = \"self\"\nneeds = [\"records\"]\n[[input_dir]]\nname = \"records\"\npath = \"records\"\n[[lean_exe]]\nname = \"tool\"\nroot = \"Main\"\nsrcDir = \"tools\"\n",
            ),
            (
                "lake-manifest.json",
                r#"{"version": "1.1.0", "packagesDir": ".lake/packages", "name": "demo", "packages": [{"type": "path", "name": "dep", "dir": "dep", "inherited": false, "scope": ""}]}"#,
            ),
            ("lean-toolchain", "leanprover/lean4:v4.0.0\n"),
            ("Demo.lean", "import Demo.A\nimport Demo.Data\n"),
            (
                "Demo/A.lean",
                "module\npublic import Demo.B\nimport Dep.X\n",
            ),
            ("Demo/B.lean", "import Demo.Gone\n"),
            ("Demo/Gone.lean", "-- leaf\n"),
            (
                "Demo/Data.lean",
                "def table := include_str \"../data/table.txt\"\n",
            ),
            ("Demo/Leaf.lean", "import Demo.B\n"),
            ("data/table.txt", "1 2 3\n"),
            ("self/Self.lean", "import Demo.B\n"),
            ("records/a.toml", "x = 1\n"),
            ("tools/Main.lean", "import Demo.A\n"),
            ("dep/lakefile.toml", "name = \"dep\"\n"),
            ("dep/Dep/X.lean", "-- leaf\n"),
            ("docs/guide.md", "# Guide\n"),
        ];
        for (name, text) in files {
            write(root, name, text);
        }
        git(root, &["init", "-q"]);
        git(root, &["add", "-A"]);
        git(root, &["commit", "-qm", "base"]);
        dir
    }

    fn project(dir: &tempfile::TempDir) -> Project {
        let root = dir.path().canonicalize().unwrap();
        Project {
            record: root.join("build/lake-cache"),
            root,
            repository: "example/demo".into(),
            workspace: String::new(),
            lean: Default::default(),
        }
    }

    fn run(dir: &tempfile::TempDir, excludes: &[&str]) -> Vec<String> {
        let project = project(dir);
        let excludes: Vec<String> = excludes.iter().map(|e| (*e).to_owned()).collect();
        let targets: Vec<String> = ["Demo", "Self", "tool"].map(String::from).into();
        let (narrowed, _) = narrow(
            &project,
            &changed(&project.root, "HEAD", &excludes).unwrap(),
            &targets,
        )
        .unwrap();
        narrowed
    }

    const ALL: [&str; 3] = ["Demo", "Self", "tool"];

    #[test]
    fn wide_frontier_keeps_imports_includes_and_first_read_error_in_order() {
        let dir = workspace();
        let project = project(&dir);
        let root = &project.root;
        let mut header = String::from("import Node1099\n");
        for i in (0..1100).rev() {
            header.push_str(&format!("import Node{i}\n"));
            write(root, &format!("Node{i}.lean"), "import Demo.B\n");
        }
        write(root, "Parent.lean", &header);
        write(root, "Node0.lean", r#"def x := include_str "blob""#);
        let targets = ["+Parent", "+Node0", "+Node1", "+Parent"].map(String::from);
        let select = |file: &str| narrow(&project, &BTreeSet::from([root.join(file)]), &targets);
        assert_eq!(select("blob").unwrap().0, ["+Parent", "+Node0"]);
        assert_eq!(select("Demo/B.lean").unwrap().0, ["+Parent", "+Node1"]);

        // The first queued error wins even if the smaller file finishes first.
        let first = root.join("Node1099.lean");
        fs::write(&first, vec![0xff; 100_000]).unwrap();
        fs::write(root.join("Node1098.lean"), [0xff]).unwrap();
        let Error::Io { operation, source } = select("blob").unwrap_err() else {
            panic!("expected an invalid source error");
        };
        assert_eq!(operation, format!("read {}", first.display()));
        assert_eq!(source.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn a_module_reaches_its_importers_and_no_further() {
        let dir = workspace();
        write(dir.path(), "Demo/Leaf.lean", "import Demo.B\n-- edit\n");
        assert_eq!(run(&dir, &[]), ["+Demo.Leaf"]);
        write(dir.path(), "Demo/Gone.lean", "-- edit\n");
        assert_eq!(run(&dir, &[]), ["+Demo", "+Demo.Leaf", "+Self", "tool"]);
    }

    #[test]
    fn a_path_dependency_reaches_the_root_package() {
        let dir = workspace();
        write(dir.path(), "dep/Dep/X.lean", "-- edit\n");
        assert_eq!(run(&dir, &[]), ["+Demo", "tool"]);
    }

    #[test]
    fn a_deleted_module_reaches_its_importers() {
        let dir = workspace();
        fs::remove_file(dir.path().join("Demo/Gone.lean")).unwrap();
        assert_eq!(run(&dir, &[]), ["+Demo", "+Demo.Leaf", "+Self", "tool"]);
    }

    #[test]
    fn a_deleted_seed_reaches_module_roots_through_a_cycle() {
        let dir = workspace();
        let project = project(&dir);
        write(
            &project.root,
            "Demo/B.lean",
            "import Demo.A\nimport Demo.Gone\n",
        );
        let gone = project.root.join("Demo/Gone.lean");
        fs::remove_file(&gone).unwrap();
        let targets = ["+Demo.Gone", "tool", "Demo.A", "+Demo.Data", "+Demo.B"].map(String::from);
        let (selected, reason) = narrow(&project, &BTreeSet::from([gone]), &targets).unwrap();
        assert_eq!(reason, None);
        assert_eq!(selected, ["tool", "Demo.A", "+Demo.B"]);
    }

    #[test]
    fn absent_imports_keep_their_callers_but_are_not_targets() {
        let dir = workspace();
        let project = project(&dir);
        let root = &project.root;
        write(root, "Demo/A.lean", "import «Shared»\nimport Shared\n");
        write(root, "Demo/B.lean", "import Shared\n");
        let targets = ["+Demo.B", "+Shared", "+Demo.A", "+Demo.B"].map(String::from);
        let changed = BTreeSet::from([root.join("self/Shared.lean")]);
        let select = || narrow(&project, &changed, &targets).unwrap().0;
        assert_eq!(select(), ["+Demo.B", "+Demo.A"]);

        // A fresh graph must find a new source even under a later root.
        write(root, "self/Shared.lean", "");
        assert_eq!(select(), ["+Demo.B", "+Shared", "+Demo.A"]);
    }

    #[test]
    fn overlapping_libraries_reduce_and_sort_their_roots_independently() {
        let dir = workspace();
        let project = project(&dir);
        let root = &project.root;
        write(
            root,
            "lakefile.toml",
            r#"name = "demo"
[[lean_lib]]
name = "Wide"
roots = ["Z", "Leaf", "A", "Z"]
[[lean_lib]]
name = "Narrow"
roots = ["Leaf", "Leaf"]
"#,
        );
        // Leaf is already a target, but the missing Shared is discovered
        // through several imports in the same batch.
        write(root, "Z.lean", "import «Leaf»\nimport Shared\n");
        write(root, "A.lean", "import Leaf\nimport Shared\n");
        write(root, "Leaf.lean", "import Shared\n");
        let changed = BTreeSet::from([root.join("Shared.lean")]);
        let targets = ["Wide", "Narrow"].map(String::from);
        let (selected, reason) = narrow(&project, &changed, &targets).unwrap();
        assert_eq!(reason, None);
        assert_eq!(selected, ["+A", "+Z", "+Leaf"]);
    }

    #[test]
    fn only_a_direct_importer_in_the_same_library_implies_a_target() {
        let dir = workspace();
        let project = project(&dir);
        let root = &project.root;
        write(root, "Bridge.lean", "import Demo.B\n");
        write(root, "Demo/A.lean", "import Bridge\n");
        write(root, "Demo/Leaf.lean", "");
        // The first target discovers B. Demo reaches it again through
        // Bridge, but neither Bridge nor Self belongs to Demo.
        let changed = BTreeSet::from([root.join("Demo/B.lean")]);
        let targets = ["Self", "Demo", "+Bridge", "Demo"].map(String::from);
        let select = || narrow(&project, &changed, &targets).unwrap().0;
        assert_eq!(select(), ["+Self", "+Demo", "+Demo.B", "+Bridge"]);

        write(root, "Demo/Leaf.lean", "import Demo.B\nimport Demo.B\n");
        assert_eq!(select(), ["+Self", "+Demo", "+Demo.Leaf", "+Bridge"]);
    }

    #[test]
    fn only_definite_misses_survive_another_add() {
        let dir = workspace();
        let project = project(&dir);
        let root = &project.root;
        let sources = Sources::new(&project, &project.packages().unwrap()).unwrap();
        let mut graph = Graph::new(&sources);
        std::os::unix::fs::symlink("Loop.lean", root.join("Loop.lean")).unwrap();
        fs::create_dir(root.join("Folder.lean")).unwrap();
        let names = ["Loop", "Absent", "Folder"].map(|name| graph.intern(name));
        graph
            .add(&names, |_, _, _| panic!("unexpected file"))
            .unwrap();
        let resolution = |name: &str| &graph.nodes[graph.ids[name]].resolution;
        assert_eq!(resolution("Absent"), &Resolution::Absent);
        assert_eq!(resolution("Loop"), &Resolution::Unresolved);
        assert_eq!(resolution("Folder"), &Resolution::Unresolved);

        // Retry after a metadata error. A non-file must not hide a later match.
        fs::remove_file(root.join("Loop.lean")).unwrap();
        write(root, "Absent.lean", "cached miss");
        write(root, "Loop.lean", "first");
        write(root, "self/Loop.lean", "shadowed");
        write(root, "self/Folder.lean", "later");
        let mut reads = Vec::new();
        graph
            .add(&names, |_, path, _| reads.push(path.to_owned()))
            .unwrap();
        assert_eq!(
            reads,
            [root.join("Loop.lean"), root.join("self/Folder.lean")]
        );
    }

    #[test]
    fn an_included_file_reaches_its_reader() {
        let dir = workspace();
        write(dir.path(), "data/table.txt", "4\n");
        assert_eq!(run(&dir, &[]), ["+Demo"]);
    }

    #[test]
    fn only_an_original_reader_can_attribute_an_include() {
        let dir = workspace();
        let project = project(&dir);
        let root = &project.root;
        let reader = r#"def x := include_bytes "../docs/guide.md""#;
        write(root, "self/Self.lean", reader);
        let mut changed = BTreeSet::from([root.join("docs/guide.md")]);
        let (targets, _) = narrow(&project, &changed, &ALL.map(String::from)).unwrap();
        assert_eq!(targets, ["+Self"]);

        // Self now enters only through needs. The guide must still cause full scope.
        changed.insert(root.join("records/a.toml"));
        let (targets, reason) = narrow(&project, &changed, &["Demo".into()]).unwrap();
        assert_eq!(targets, ["Demo"]);
        assert!(reason.unwrap().contains("guide.md is no module"));
    }

    #[test]
    fn includes_use_normalized_paths_and_report_errors_in_module_order() {
        let dir = workspace();
        let project = project(&dir);
        let root = &project.root;
        let config = "name = \"demo\"\nsrcDir = \"link/../src\"\n";
        write(root, "lakefile.toml", config);
        fs::create_dir_all(root.join("deep/inner")).unwrap();
        std::os::unix::fs::symlink("deep/inner", root.join("link")).unwrap();
        let reader = r#"def x := include_str "../data/table.txt""#;
        write(root, "deep/src/A.lean", "");
        write(root, "deep/src/Z.lean", reader);
        write(root, "src/A.lean", reader);
        write(root, "src/Z.lean", "");
        let changed = BTreeSet::from([root.join("data/table.txt")]);
        let select = || narrow(&project, &changed, &["+Z".into(), "+A".into()]);
        assert_eq!(select().unwrap().0, ["+A"]);

        fs::remove_dir_all(root.join("src")).unwrap();
        let Error::Io { operation, source } = select().unwrap_err() else {
            panic!("expected a normalized source read error");
        };
        let first = root.join("src/A.lean");
        assert_eq!(operation, format!("read {}", first.display()));
        assert_eq!(source.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn a_needs_input_reaches_its_library() {
        let dir = workspace();
        write(dir.path(), "records/b.toml", "y = 2\n");
        assert_eq!(run(&dir, &[]), ["+Self"]);
    }

    #[test]
    fn configuration_and_unknown_files_select_every_target() {
        for (name, text) in [
            ("lakefile.toml", "name = \"demo\"\n"),
            ("lake-manifest.json", "{}"),
            ("lean-toolchain", "leanprover/lean4:v4.1.0\n"),
            ("dep/lakefile.toml", "name = \"dep\"\n# edit\n"),
            ("docs/guide.md", "# Guide, edited\n"),
        ] {
            let dir = workspace();
            write(dir.path(), name, text);
            assert_eq!(run(&dir, &[]), ALL, "{name}");
        }
    }

    #[test]
    fn excluded_files_select_nothing() {
        let dir = workspace();
        write(dir.path(), "docs/guide.md", "# Guide, edited\n");
        write(dir.path(), "docs/new.md", "# New\n");
        assert!(run(&dir, &["docs/**"]).is_empty());
    }

    #[test]
    fn options_are_rejected() {
        let dir = workspace();
        let project = project(&dir);
        assert!(scope(&project, "HEAD", &[], &["--wfail".into()]).is_err());
        assert!(scope(&project, "HEAD", &[], &[]).is_err());
    }

    #[test]
    fn include_terms_name_their_paths() {
        assert_eq!(
            includes("include_bad include_bytes\n \"a\" include_str \"b\" include_strX \"c\""),
            ["a", "b"]
        );
        assert_eq!(
            includes("def a := include_str \"x.txt\"\ndef b := include_bytes  \"../y.bin\""),
            ["x.txt", "../y.bin"]
        );
    }
}
