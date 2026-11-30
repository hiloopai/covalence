//! The golden fixtures in `tests/golden`: the acceptance scenario and the
//! file layout cases must encode to exactly the checked-in bytes and CIDs.
//!
//! `tests/golden/reproduce.py` reproduces the same files without this crate.
//! Run with `COVALENCE_FS_BLESS=1` to write the files after a deliberate
//! change to the format.

use std::{fs, path::PathBuf, sync::Arc};

use covalence_cas_memory::MemoryCas;
use covalence_cas_prolly::Map;
use covalence_cas_trait::{Cas, Get};
use covalence_cas_vfs::{
    Delta, Entry, Error, Path, Profile, Tree, apply, compose,
    fixture::{Built, Scenario, layout},
};
use covalence_lib_dasl::Value;
use serde_json::Value as Json;

fn golden(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden")
        .join(name)
}

/// Compare `report` with the golden file `name`, or write the file when
/// blessing.
fn check(name: &str, report: &Json) {
    let path = golden(name);
    if std::env::var_os("COVALENCE_FS_BLESS").is_some() {
        let mut text = serde_json::to_string_pretty(report).unwrap();
        text.push('\n');
        fs::write(&path, text).unwrap();
        return;
    }
    let text = fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("{}: {error}; bless to create it", path.display()));
    let expected: Json = serde_json::from_str(&text).unwrap();
    if &expected != report {
        let differ = |key: &str| expected.get(key) != report.get(key);
        let keys: Vec<_> = ["profile", "trees", "deltas", "cases", "blocks"]
            .into_iter()
            .filter(|key| differ(key))
            .collect();
        panic!("{name} differs from this encoder in {keys:?}; see tests/golden/README.md");
    }
}

fn built() -> (Arc<dyn Cas>, Built) {
    let cas = MemoryCas::default().into_dyn();
    let built = Scenario::acceptance().build(cas.clone()).unwrap();
    (cas, built)
}

/// The scenario encodes to the golden bytes and CIDs.
#[test]
fn acceptance_report() {
    let (_, built) = built();
    check("acceptance.golden.json", &built.report().unwrap());
}

/// The layout cases encode to the golden bytes and CIDs.
#[test]
fn layout_report() {
    let cas = MemoryCas::default();
    check("layout.golden.json", &layout(&cas).unwrap());
}

/// Maps of several levels have the golden roots and shapes, so that the
/// map rule in `SPEC.md` is pinned beyond what the scenario's directories
/// exercise: the cut by hash at each level, and the cut at 1024 items.
#[test]
fn prolly_report() {
    let spec: Json = serde_json::from_str(include_str!("golden/prolly.json")).unwrap();
    let mut cases = Vec::new();
    for maps in spec["maps"].as_array().unwrap() {
        let (keys, template) = (
            maps["keys"].as_str().unwrap(),
            maps["key_template"].as_str().unwrap(),
        );
        let (prefix, digits) = match template.split_once("{i:0") {
            Some((prefix, rest)) => (prefix, rest.trim_end_matches('}').parse().unwrap()),
            None => panic!("no index in {template}"),
        };
        let key = |i: i64| format!("{prefix}{i:0digits$}");
        // Whether a key ends a leaf by its hash.
        let ends_leaf = |key: &str| {
            let hash = blake3::hash(&[&[0u8][..], key.as_bytes()].concat());
            let head: [u8; 4] = hash.as_bytes()[..4].try_into().unwrap();
            u32::from_be_bytes(head) < 0x0400_0000
        };
        let wanted = |key: &String| match keys {
            "all" => true,
            "no-leaf-boundaries" => !ends_leaf(key),
            other => panic!("unknown keys {other}"),
        };
        for count in maps["counts"].as_array().unwrap() {
            let count = count.as_u64().unwrap() as usize;
            let entries = (0..).map(|i| (key(i), i)).filter(|(key, _)| wanted(key));
            let entries: Vec<_> = entries.take(count).collect();
            let cas = MemoryCas::default().into_dyn();
            let map = Map::build(
                cas.clone(),
                entries
                    .iter()
                    .map(|(key, i)| (key.clone().into(), Value::Integer(*i))),
            );
            let map = map.unwrap();
            map.verify().unwrap();
            // Count the nodes level by level, from the root down.
            let (mut level, mut nodes) = (vec![map.root()], Vec::new());
            while !level.is_empty() {
                nodes.push(level.len());
                let children = level.iter().flat_map(|cid| {
                    let bytes = cas.get(&(*cid).into()).unwrap().unwrap();
                    let Value::Map(node) = Value::decode(&bytes).unwrap() else {
                        panic!("not a record");
                    };
                    let branch = node["$type"] == Value::String("vc.cov.prolly.branch".into());
                    let links = Value::Map(node).links().collect::<Vec<_>>();
                    if branch { links } else { Vec::new() }
                });
                level = children.collect();
            }
            nodes.reverse();
            cases.push(serde_json::json!({
                "keys": keys,
                "count": count,
                "root": map.root().to_string(),
                "height": nodes.len() - 1,
                "nodes": nodes,
            }));
        }
    }
    let case = |keys: &str, count: u64| {
        let found = cases
            .iter()
            .find(|case| case["keys"] == keys && case["count"] == count);
        found.unwrap().clone()
    };
    // The root that `covalence-cas-prolly` pins in its own tests.
    assert_eq!(
        case("all", 2000)["root"],
        "bafyr4idaucrnpulmucff2ca3xvtw6uj74fh24sp3fjzhlhyrgblcanwfku"
    );
    // The largest map has branches above branches.
    assert!(case("all", 20000)["height"].as_u64().unwrap() >= 2);
    // Without a key that ends a leaf, a leaf ends at 1024 entries and not
    // before: one leaf up to 1024, and a second from the 1025th.
    let shape = |count| case("no-leaf-boundaries", count)["nodes"].clone();
    assert_eq!(shape(1023), serde_json::json!([1]));
    assert_eq!(shape(1024), serde_json::json!([1]));
    assert_eq!(shape(1025), serde_json::json!([2, 1]));
    assert_eq!(shape(1100), serde_json::json!([2, 1]));
    check("prolly.golden.json", &serde_json::json!({"cases": cases}));
}

/// The CIDs that the filesystem and hosted lanes target, pinned here too so
/// that a change shows up in review even when the golden file is blessed.
#[test]
fn pinned_cids() {
    let (_, built) = built();
    let tree = |name: &str| built.tree(name).root().to_string();
    let delta = |name: &str| built.delta(name).0.to_string();
    assert_eq!(built.profile, Profile::CANDIDATE);
    assert_eq!(
        tree("origin"),
        "bafyr4idp7622xgaqfbgub5z5kd44xokzhrn355fw6qq6tp45nwugzibgbe"
    );
    assert_eq!(
        tree("snapshot1"),
        "bafyr4ifb36tdmkvdyukvwzhmzutsq5d5l4ifznlako2tutnbboeaxuar6a"
    );
    assert_eq!(tree("snapshot2"), tree("origin"));
    assert_eq!(
        delta("origin_to_snapshot1"),
        "bafyr4ihyj4t3k5mkn5okbfsa2td2xbkjb3rvgaursptr4btjdtzr25n7hm"
    );
    assert_eq!(delta("previous_to_snapshot1"), delta("origin_to_snapshot1"));
    assert_eq!(
        delta("origin_to_snapshot2"),
        "bafyr4ig54or7jstok25chs5u3tvvuwbaiu6r74xcpvaoyrqixpsnl223em"
    );
    assert_eq!(
        delta("previous_to_snapshot2"),
        "bafyr4ihertr6jes7ey3mkqtirn3k7xddb4k36kp2yyxaou7e2op5ivuexu"
    );
}

/// What the scenario's `expect` section states holds of what was built.
#[test]
fn scenario_expectations() {
    let (cas, built) = built();
    let scenario = Scenario::acceptance();
    let expect = &scenario.json()["expect"];
    let name = |value: &Json| value.as_str().unwrap().to_owned();
    for pair in expect["same_tree"].as_array().unwrap() {
        assert_eq!(
            built.tree(&name(&pair[0])).root(),
            built.tree(&name(&pair[1])).root()
        );
    }
    for pair in expect["same_delta"].as_array().unwrap() {
        assert_eq!(built.delta(&name(&pair[0])), built.delta(&name(&pair[1])));
    }
    for delta in expect["empty_changes"].as_array().unwrap() {
        let (_, delta) = built.delta(&name(delta));
        assert!(delta.is_empty());
        assert_eq!(delta.changes, Map::empty(cas.clone()).unwrap().root());
        assert_eq!(delta.edits(cas.clone()).unwrap().count(), 0);
        assert_eq!(delta.basis, delta.result);
    }
    for triple in expect["compose"].as_array().unwrap() {
        let [first, second, whole] = [0, 1, 2].map(|i| *built.delta(&name(&triple[i])));
        let composed = compose(cas.clone(), &first.1, &second.1).unwrap();
        assert_eq!(composed, whole);
    }
}

/// The revert: the same tree as the origin, nothing to do from the origin,
/// and a previous-relative delta that undoes the first snapshot edit by edit.
#[test]
fn revert_undoes_snapshot_one() {
    let (cas, built) = built();
    let (origin, snapshot1) = (built.tree("origin"), built.tree("snapshot1"));
    let (_, forward) = *built.delta("origin_to_snapshot1");
    let (_, undo) = *built.delta("previous_to_snapshot2");
    assert_eq!((undo.basis, undo.result), (snapshot1.root(), origin.root()));
    assert_eq!(apply(snapshot1, &undo).unwrap().root(), origin.root());

    // The undo edits exactly the paths the first snapshot edited, and gives
    // each the entry the origin has there.
    let paths = |delta: &Delta| -> Vec<Path> {
        let edits = delta.edits(cas.clone()).unwrap();
        edits.map(|edit| edit.unwrap().0).collect()
    };
    assert_eq!(paths(&forward), paths(&undo));
    for edit in undo.edits(cas.clone()).unwrap() {
        let (path, edit) = edit.unwrap();
        assert_eq!(edit.into_entry(), origin.lookup(&path).unwrap(), "{path}");
    }
}

/// The fixture has what the acceptance run asks for, read back through the
/// tree.
#[test]
fn acceptance_tree_contents() {
    let (cas, built) = built();
    let (origin, snapshot1) = (built.tree("origin"), built.tree("snapshot1"));
    let path = |text: &str| Path::parse(text).unwrap();
    let chunk = Profile::CANDIDATE.chunk_size();

    // A nested empty directory, kept.
    let nested = origin.lookup(&path("empty/nested")).unwrap().unwrap();
    assert_eq!(nested, Entry::directory(Map::empty(cas).unwrap().root()));
    assert!(
        origin
            .list(&path("empty/nested"), None, 10)
            .unwrap()
            .is_empty()
    );
    // An executable and symbolic links, one to a name that is not UTF-8.
    let run = origin.lookup(&path("bin/run.sh")).unwrap().unwrap();
    assert!(matches!(
        run,
        Entry::File {
            executable: true,
            ..
        }
    ));
    assert_eq!(
        origin.lookup(&path("bin/latest")).unwrap(),
        Some(Entry::symlink("run.sh"))
    );
    let binary = Path::parse(b"caf\xe9-\xff.txt").unwrap();
    assert!(std::str::from_utf8(binary.key()).is_err());
    assert_eq!(origin.read(&binary).unwrap(), "a name that is not UTF-8\n");
    assert_eq!(
        origin.lookup(&path("link-to-binary-name")).unwrap(),
        Some(Entry::symlink(&b"caf\xe9-\xff.txt"[..]))
    );
    // A change of the executable bit alone, with the content shared.
    let readme = origin.content(&path("README.md")).unwrap();
    assert_eq!(
        (
            origin.lookup(&path("README.md")).unwrap(),
            snapshot1.lookup(&path("README.md")).unwrap()
        ),
        (Some(Entry::file(readme)), Some(Entry::executable(readme)))
    );
    // A file of several chunks, edited near its start and near its end.
    let big = origin.content(&path("data/big.bin")).unwrap();
    let edited = snapshot1.content(&path("data/big.bin")).unwrap();
    assert_eq!((big.size, edited.size), (3_158_073, 3_158_073));
    assert!(big.size > 3 * chunk && big.size < 4 * chunk);
    let read = |tree: &Tree, offset, len| tree.read_at(&path("data/big.bin"), offset, len).unwrap();
    assert_eq!(read(snapshot1, 100, 15), "EDIT-NEAR-START");
    assert_eq!(read(snapshot1, big.size - 100, 13), "EDIT-NEAR-END");
    assert_ne!(read(origin, 100, 15), read(snapshot1, 100, 15));
    // The two middle chunks are untouched.
    assert_eq!(
        read(origin, chunk, 2 * chunk),
        read(snapshot1, chunk, 2 * chunk)
    );
    // A directory rename, a removal that leaves its parent, and a file
    // attached by the origin's content link.
    assert_eq!(snapshot1.lookup(&path("docs")).unwrap(), None);
    assert_eq!(
        snapshot1.lookup(&path("manual")).unwrap(),
        origin.lookup(&path("docs")).unwrap()
    );
    assert_eq!(snapshot1.lookup(&path("obsolete/old.txt")).unwrap(), None);
    assert!(
        snapshot1
            .list(&path("obsolete"), None, 10)
            .unwrap()
            .is_empty()
    );
    assert_eq!(snapshot1.content(&path("data/big.orig.bin")).unwrap(), big);
    // The wide directory spans several map nodes.
    let wide = origin.subtree(&path("wide")).unwrap();
    assert_eq!(wide.walk().unwrap().count(), 200);
    let report = built.report().unwrap();
    let root = &report["blocks"][wide.root().to_string()];
    assert!(root["links"].as_array().unwrap().len() >= 2, "{root}");
    snapshot1.verify().unwrap();
}

/// Every block of the scenario, read on its own: its typed links are the
/// links of its value, and each names a block of the kind it is typed as.
#[test]
fn every_block_has_the_shape_its_parents_expect() {
    use covalence_cas_vfs::closure::{self, Kind};
    let (cas, built) = built();
    let roots = built.trees.values().map(Tree::root);
    let roots = roots.chain(built.deltas.values().map(|(cid, _)| *cid));
    let (mut blocks, mut kinds) = (0, std::collections::BTreeMap::new());
    for block in closure::walk(&*cas, roots, |_| false) {
        let (cid, bytes) = block.unwrap();
        let (kind, edges) = closure::shape(built.profile, cid, &bytes).unwrap();
        let links: Vec<_> = edges.iter().map(|edge| edge.cid).collect();
        assert_eq!(links, closure::links(cid, &bytes).unwrap(), "{cid}");
        for edge in edges {
            let target = cas.get(&edge.cid.into()).unwrap().unwrap();
            let (found, _) = closure::shape(built.profile, edge.cid, &target).unwrap();
            assert_eq!(found, edge.kind, "{cid} links to {}", edge.cid);
        }
        *kinds.entry(kind).or_insert(0) += 1;
        blocks += 1;
    }
    // Every kind of block occurs: chunks and small files, map nodes, the
    // index nodes of the large file, and the delta records.
    assert_eq!(kinds.values().sum::<i32>(), blocks);
    assert_eq!(kinds.len(), 4, "{kinds:?}");
    assert!(
        kinds[&Kind::Index] >= 2 && kinds[&Kind::Delta] >= 5,
        "{kinds:?}"
    );
    // A delta record of another profile is refused under this one.
    let (cid, delta) = built.delta("origin_to_snapshot1");
    let other = Profile::new(16, 10).unwrap();
    assert!(matches!(
        closure::shape(other, *cid, &delta.encode()),
        Err(Error::ProfileMismatch { .. })
    ));
}

/// Every result, rebuilt on stores that start empty: each full tree, and
/// each delta replayed on a store that has only its basis and what the delta
/// adds.
#[test]
fn rebuilt_on_empty_stores() {
    let (_, built) = built();
    let rebuilt = built.rebuild(&|| MemoryCas::default().into_dyn()).unwrap();
    assert_eq!(rebuilt.len(), built.trees.len() + built.deltas.len());
    for result in rebuilt {
        assert_eq!(result.root, result.expected, "{}", result.what);
    }
}

/// A replica without the basis cannot replay a delta, and says which block
/// it needs first: the basis root.
#[test]
fn replay_without_basis_names_the_missing_block() {
    let (cas, built) = built();
    let (delta_cid, delta) = *built.delta("origin_to_snapshot1");
    let replica = MemoryCas::default().into_dyn();
    covalence_cas_vfs::closure::delta_transfer(&*cas, &*replica, delta_cid).unwrap();
    let basis = Tree::open(replica.clone(), delta.profile, delta.basis);
    let error = apply(&basis, &Delta::load(&*replica, delta_cid).unwrap()).unwrap_err();
    assert_eq!(error.missing_block(), Some(delta.basis), "{error}");
    assert!(!replica.has(&delta.basis.into()).unwrap());
    // With the wrong tree as the basis, nothing is read at all.
    let wrong = built.tree("snapshot1");
    assert!(matches!(
        apply(wrong, &delta),
        Err(Error::BasisMismatch { expected, found })
            if expected == wrong.root() && found == delta.basis
    ));
}
