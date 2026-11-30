//! The acceptance fixture: one scenario of trees and deltas, and reports of
//! the bytes and CIDs it must produce. Needs the `fixture` feature.
//!
//! The scenario is `tests/golden/scenario.json`, embedded in the crate: an
//! origin tree, lists of edits, the trees those edits make and the deltas
//! between them. [`Scenario::build`] carries it out with this crate's public
//! API, and [`Built::report`] writes down every root, delta and block. The
//! same reports are checked into `tests/golden`, where an independent
//! implementation reproduces them; see the README there for their format.
//!
//! Other crates build the same trees to test against the same CIDs:
//!
//! ```
//! use covalence_cas_vfs::fixture::Scenario;
//! use covalence_cas_memory::MemoryCas;
//! use covalence_cas_trait::Cas;
//!
//! let built = Scenario::acceptance().build(MemoryCas::default().into_dyn())?;
//! // Reverting every edit gives the origin again, and no changes from it.
//! assert_eq!(built.tree("snapshot2").root(), built.tree("origin").root());
//! assert!(built.delta("origin_to_snapshot2").1.is_empty());
//! # Ok::<(), covalence_cas_vfs::Error>(())
//! ```
//!
//! # Panics
//!
//! Functions here panic on a scenario that is not well formed. The embedded
//! ones are.

use std::{collections::BTreeMap, sync::Arc};

use covalence_cas_trait::Cas;
use covalence_lib_cid::{Bdasl, Cid, Format};
use covalence_lib_data::Bytes;
use serde_json::{Map, Value as Json, json};

use crate::{
    Delta, Edit, Entry, Error, Path, Profile, Tree, apply,
    closure::{self, Copied},
    diff, file,
};

/// Raw blocks up to this length are written out in reports.
const INLINE: usize = 256;

/// The first `size` bytes of the 32-bit big-endian encodings of 0, 1, 2, and
/// so on, laid end to end: the content of the fixture's large files.
///
/// ```
/// use covalence_cas_vfs::fixture::counter32be;
///
/// assert_eq!(counter32be(10), [0, 0, 0, 0, 0, 0, 0, 1, 0, 0]);
/// ```
pub fn counter32be(size: usize) -> Vec<u8> {
    let counters = (0u32..).flat_map(u32::to_be_bytes);
    counters.take(size).collect()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn unhex(text: &str) -> Vec<u8> {
    let digits = text.as_bytes().chunks(2);
    let bytes = digits.map(|pair| u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok());
    bytes.collect::<Option<_>>().expect("hex digits")
}

fn text<'a>(item: &'a Json, field: &str) -> &'a str {
    item[field]
        .as_str()
        .unwrap_or_else(|| panic!("`{field}` is not a string in {item}"))
}

fn number(item: &Json, field: &str) -> u64 {
    item[field]
        .as_u64()
        .unwrap_or_else(|| panic!("`{field}` is not a number in {item}"))
}

/// The bytes that `field` or `field_hex` of `item` gives.
fn bytes(item: &Json, field: &str) -> Option<Vec<u8>> {
    match (item.get(field), item.get(format!("{field}_hex"))) {
        (Some(text), None) => Some(text.as_str()?.as_bytes().to_vec()),
        (None, Some(hex)) => Some(unhex(hex.as_str()?)),
        _ => None,
    }
}

fn path(item: &Json, field: &str) -> Path {
    let bytes = bytes(item, field).unwrap_or_else(|| panic!("no `{field}` in {item}"));
    Path::parse(bytes).unwrap_or_else(|error| panic!("{error} in {item}"))
}

/// The content that `item` gives: `text`, `hex`, or a generator.
fn content(item: &Json) -> Vec<u8> {
    match (item.get("text"), item.get("hex"), item.get("generator")) {
        (Some(_), None, None) => text(item, "text").as_bytes().to_vec(),
        (None, Some(_), None) => unhex(text(item, "hex")),
        (None, None, Some(Json::String(name))) if name == "counter32be" => {
            counter32be(number(item, "size") as usize)
        }
        _ => panic!("no content in {item}"),
    }
}

/// The items that `item` stands for: itself, or one per index of a template.
fn expand(item: &Json) -> Vec<Json> {
    let Some(count) = item.get("count").and_then(Json::as_u64) else {
        return vec![item.clone()];
    };
    let fill = |field| move |i: u64| text(item, field).replace("{i:03}", &format!("{i:03}"));
    let (path, content) = (fill("path_template"), fill("text_template"));
    (0..count)
        .map(|i| json!({"path": path(i), "kind": item["kind"], "text": content(i)}))
        .collect()
}

/// A scenario: an origin tree, edits, and the trees and deltas to name.
pub struct Scenario(Json);

/// The trees and deltas of a [`Scenario`], built on a store.
pub struct Built {
    cas: Arc<dyn Cas>,
    /// The profile of every tree.
    pub profile: Profile,
    /// The trees, by name.
    pub trees: BTreeMap<String, Tree>,
    /// The deltas, by name, each with the CID of its record.
    pub deltas: BTreeMap<String, (Cid<Bdasl>, Delta)>,
}

/// A result rebuilt on a store that started empty; see [`Built::rebuild`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rebuilt {
    /// What was rebuilt, and how.
    pub what: String,
    /// The root the scenario gives the result.
    pub expected: Cid<Bdasl>,
    /// The root that was rebuilt.
    pub root: Cid<Bdasl>,
    /// The blocks that had to be copied to the empty store.
    pub copied: Copied,
}

impl Scenario {
    /// The acceptance scenario: a nested empty directory, an executable,
    /// symbolic links, a name that is not UTF-8, a file of several chunks and
    /// a wide directory; a first snapshot that edits a small file and both
    /// ends of the large one, makes a file executable, renames a directory,
    /// removes a file and attaches a file by its existing content link; and a
    /// second snapshot that reverts all of it.
    pub fn acceptance() -> Self {
        let json = serde_json::from_str(include_str!("../tests/golden/scenario.json"));
        Scenario(json.expect("the embedded scenario is JSON"))
    }

    /// The scenario as JSON.
    pub fn json(&self) -> &Json {
        &self.0
    }

    /// The scenario's profile.
    pub fn profile(&self) -> Profile {
        let profile = text(&self.0, "profile").parse();
        profile.expect("the scenario names a profile of this crate")
    }

    /// Build every tree and delta of the scenario on `cas`.
    pub fn build(&self, cas: Arc<dyn Cas>) -> Result<Built, Error> {
        let mut built = Built {
            cas,
            profile: self.profile(),
            trees: BTreeMap::new(),
            deltas: BTreeMap::new(),
        };
        let names = self.0["trees"].as_object().expect("`trees` is an object");
        for name in names.keys() {
            self.tree(&mut built, name)?;
        }
        let deltas = self.0["deltas"].as_object().expect("`deltas` is an object");
        for (name, pair) in deltas {
            let tree = |i: usize| &built.trees[pair[i].as_str().expect("a tree name")];
            let delta = diff(tree(0), tree(1))?;
            built.deltas.insert(name.clone(), delta);
        }
        Ok(built)
    }

    /// Build the tree `name`, after the tree it starts from.
    fn tree(&self, built: &mut Built, name: &str) -> Result<(), Error> {
        if built.trees.contains_key(name) {
            return Ok(());
        }
        let spec = &self.0["trees"][name];
        let mut tree = match spec["from"].as_str() {
            Some(from) => {
                self.tree(built, from)?;
                built.trees[from].clone()
            }
            None => self.origin(built)?,
        };
        for step in spec["steps"].as_array().expect("`steps` is a list") {
            let ops = &self.0["steps"][step.as_str().expect("a step name")];
            for op in ops.as_array().expect("a step is a list of operations") {
                tree = run(built, &tree, op)?;
            }
        }
        built.trees.insert(name.to_owned(), tree);
        Ok(())
    }

    /// Build the origin from its entries, in one pass.
    fn origin(&self, built: &Built) -> Result<Tree, Error> {
        let items = self.0["origin"].as_array().expect("`origin` is a list");
        let entries = items.iter().flat_map(expand).map(|item| {
            let entry = entry(built, &item)?;
            Ok((path(&item, "path"), entry))
        });
        let entries = entries.collect::<Result<Vec<_>, Error>>()?;
        Tree::build(built.cas.clone(), built.profile, entries)
    }
}

/// The entry that `item` describes, with its content stored.
fn entry(built: &Built, item: &Json) -> Result<Entry, Error> {
    let store = || file::store(&*built.cas, built.profile, &content(item));
    Ok(match text(item, "kind") {
        "file" => Entry::file(store()?),
        "executable" => Entry::executable(store()?),
        "symlink" => Entry::symlink(bytes(item, "target").expect("a symlink has a target")),
        "directory" => Entry::directory(Tree::empty(built.cas.clone(), built.profile)?.root()),
        kind => panic!("unknown kind {kind}"),
    })
}

/// `tree` after the operation `op`.
fn run(built: &Built, tree: &Tree, op: &Json) -> Result<Tree, Error> {
    match text(op, "op") {
        "put" => tree.insert(&path(op, "path"), entry(built, op)?),
        "patch" => {
            let path = path(op, "path");
            let Some(Entry::File {
                executable,
                content: old,
            }) = tree.lookup(&path)?
            else {
                panic!("{path} is not a file to patch");
            };
            let (offset, data) = (number(op, "offset"), content(op));
            let content = file::overwrite(&*built.cas, built.profile, old, offset, &data)?;
            tree.insert(
                &path,
                Entry::File {
                    executable,
                    content,
                },
            )
        }
        "rename" => tree.rename(&path(op, "from"), &path(op, "to")),
        "remove" => tree.remove(&path(op, "path")),
        "attach" => {
            let source = &op["content_of"];
            let link = built.trees[text(source, "tree")]
                .content(&path(source, "path"))?
                .link;
            tree.attach(&path(op, "path"), link, text(op, "kind") == "executable")
        }
        other => panic!("unknown operation {other}"),
    }
}

fn entry_json(entry: &Entry) -> Json {
    match entry {
        Entry::File {
            executable,
            content,
        } => json!({
            "kind": if *executable { "executable" } else { "file" },
            "link": content.link.to_string(),
            "size": content.size,
        }),
        Entry::Symlink { target } => json!({"kind": "symlink", "target_hex": hex(target)}),
        Entry::Directory { root } => json!({"kind": "directory", "link": root.to_string()}),
    }
}

/// Every block reachable from `roots` on `cas`, as a report: for each CID
/// its kind, length and links, and its bytes in hex if it is a record or a
/// short raw block.
pub fn blocks(
    cas: &dyn Cas,
    roots: impl IntoIterator<Item = Cid<Bdasl>>,
) -> Result<Map<String, Json>, Error> {
    let mut blocks = Map::new();
    for item in closure::walk(cas, roots, |_| false) {
        let (cid, bytes) = item?;
        let record = cid.format() == Format::DRISL_BLAKE3;
        let links = closure::links(cid, &bytes)?;
        let links: Vec<_> = links.iter().map(Cid::to_string).collect();
        let mut block = json!({
            "kind": if record { "record" } else { "raw" },
            "length": bytes.len(),
            "links": links,
        });
        if record || bytes.len() <= INLINE {
            block["hex"] = hex(&bytes).into();
        }
        blocks.insert(cid.to_string(), block);
    }
    Ok(blocks)
}

impl Built {
    /// The store everything was built on.
    pub fn cas(&self) -> &Arc<dyn Cas> {
        &self.cas
    }

    /// The tree `name`. Panics if the scenario has none.
    pub fn tree(&self, name: &str) -> &Tree {
        &self.trees[name]
    }

    /// The delta `name` and the CID of its record. Panics if the scenario
    /// has none.
    pub fn delta(&self, name: &str) -> &(Cid<Bdasl>, Delta) {
        &self.deltas[name]
    }

    /// The report of this scenario: the root of every tree, every delta with
    /// its edits, and every block reachable from them.
    pub fn report(&self) -> Result<Json, Error> {
        let trees: Map<_, _> = self
            .trees
            .iter()
            .map(|(name, tree)| (name.clone(), tree.root().to_string().into()))
            .collect();
        let mut deltas = Map::new();
        for (name, (cid, delta)) in &self.deltas {
            let mut edits = Vec::new();
            for edit in delta.edits(self.cas.clone())? {
                let (path, edit) = edit?;
                let edit = match &edit {
                    Edit::Remove => Json::Null,
                    Edit::Set(entry) => entry_json(entry),
                    Edit::SetTimed(..)
                    | Edit::SetDirectoryTimes(_)
                    | Edit::SetWorker(..)
                    | Edit::SetDirectoryWorker(..) => {
                        unreachable!("the fixture uses the source profile")
                    }
                };
                edits.push(
                    json!({"key_hex": hex(path.key()), "path": path.to_string(), "edit": edit}),
                );
            }
            let delta = json!({
                "cid": cid.to_string(),
                "basisTree": delta.basis.to_string(),
                "resultTree": delta.result.to_string(),
                "changes": delta.changes.to_string(),
                "edits": edits,
            });
            deltas.insert(name.clone(), delta);
        }
        let trees_roots = self.trees.values().map(Tree::root);
        let roots = trees_roots.chain(self.deltas.values().map(|(cid, _)| *cid));
        let blocks = blocks(&*self.cas, roots)?;
        Ok(json!({
            "profile": self.profile.to_string(),
            "trees": trees,
            "deltas": deltas,
            "blocks": blocks,
        }))
    }

    /// Rebuild every result on stores that start empty, as a second host
    /// would, and return what each attempt built:
    ///
    /// - each tree, by copying its closure, checking all of it, and building
    ///   its directories again from the paths it holds;
    /// - each delta's result, by copying the basis, then only what the delta
    ///   adds, and replaying the delta.
    ///
    /// `fresh` makes an empty store. Every [`Rebuilt::root`] should be its
    /// [`Rebuilt::expected`].
    pub fn rebuild(&self, fresh: &dyn Fn() -> Arc<dyn Cas>) -> Result<Vec<Rebuilt>, Error> {
        let mut rebuilt = Vec::new();
        for (name, tree) in &self.trees {
            let cas = fresh();
            let copied = closure::copy(&*self.cas, &*cas, [tree.root()])?;
            let mounted = Tree::open(cas, self.profile, tree.root());
            mounted.verify()?;
            // Build the directories again from the files, links and empty
            // directories found by walking the copy.
            let mut entries = Vec::new();
            for item in mounted.walk()? {
                let (path, entry) = item?;
                let implied = entry
                    .as_directory()
                    .is_some_and(|root| !mounted.at(root).is_empty());
                if !implied {
                    entries.push((path, entry));
                }
            }
            rebuilt.push(Rebuilt {
                what: format!(
                    "full tree `{name}`: copied, verified and built again from its paths"
                ),
                expected: tree.root(),
                root: Tree::build(fresh(), self.profile, entries)?.root(),
                copied,
            });
        }
        for (name, (cid, delta)) in &self.deltas {
            let cas = fresh();
            closure::copy(&*self.cas, &*cas, [delta.basis])?;
            let copied = closure::delta_transfer(&*self.cas, &*cas, *cid)?;
            let basis = Tree::open(cas.clone(), self.profile, delta.basis);
            let result = apply(&basis, &Delta::load(&*cas, *cid)?)?;
            result.verify()?;
            rebuilt.push(Rebuilt {
                what: format!("delta `{name}`: replayed on its basis"),
                expected: delta.result,
                root: result.root(),
                copied,
            });
        }
        Ok(rebuilt)
    }
}

/// The report of the layout cases in `tests/golden/layout.json`: for each
/// profile and size, the content link of that many generated bytes and the
/// height of its index, with every block reachable from the links.
pub fn layout(cas: &dyn Cas) -> Result<Json, Error> {
    let spec: Json = serde_json::from_str(include_str!("../tests/golden/layout.json"))
        .expect("the embedded layout cases are JSON");
    let (mut cases, mut links) = (Vec::new(), Vec::new());
    for case in spec["cases"].as_array().expect("`cases` is a list") {
        let profile: Profile = text(case, "profile").parse()?;
        for size in case["sizes"].as_array().expect("`sizes` is a list") {
            let size = size.as_u64().expect("a size");
            let content = file::store(cas, profile, &counter32be(size as usize))?;
            let read = file::read_all(cas, profile, content)?;
            assert_eq!(read, Bytes::from(counter32be(size as usize)));
            cases.push(json!({
                "profile": profile.to_string(),
                "size": size,
                "link": content.link.to_string(),
                "height": profile.height(size),
            }));
            links.push(content.link.cid());
        }
    }
    Ok(json!({"cases": cases, "blocks": blocks(cas, links)?}))
}
