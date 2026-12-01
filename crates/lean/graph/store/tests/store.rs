//! The store end to end, from facts files: homonyms are kept apart and edges
//! resolve to the declaration their module sees; incremental updates keep
//! declaration ids; the fixture loads.

use covalence_lean_graph_store::{
    Db,
    cache::DirBlobs,
    pipeline,
    source::{FACTS_SCHEMA, FactsFile, JsonSource, PackagedFacts},
};
use lean_graph_model::view::{Adj, ConeMode, cone};
use olean::{ConstKind, DeclFacts, ModuleFacts, facts::ImportFacts};
use std::path::{Path, PathBuf};

/// A module whose declarations `(name, kind, value uses)` use names by text.
fn module(name: &str, imports: &[&str], decls: &[(&str, ConstKind, &[&str])]) -> ModuleFacts {
    let mut names: Vec<String> = Vec::new();
    let mut id = |n: &str| -> u32 {
        match names.iter().position(|x| x == n) {
            Some(i) => i as u32,
            None => {
                names.push(n.to_owned());
                (names.len() - 1) as u32
            }
        }
    };
    let decls = decls
        .iter()
        .map(|(n, kind, uses)| DeclFacts {
            name: id(n),
            kind: *kind,
            flags: 0,
            level_params: 0,
            type_refs: Vec::new(),
            value_refs: uses.iter().map(|u| id(u)).collect(),
            type_hash: [0; 32],
            type_head: None,
            value_hash: None,
            type_size: 1,
            value_size: uses.len() as u32,
            type_tree: 1,
            value_tree: uses.len() as u64,
            type_depth: 1,
            value_depth: 1,
            related: Vec::new(),
            hints: None,
        })
        .collect();
    ModuleFacts {
        module: name.into(),
        lean_version: "4.35.0-rc4".into(),
        is_module: false,
        imports: imports
            .iter()
            .map(|m| ImportFacts {
                module: (*m).into(),
                import_all: false,
                is_exported: false,
                is_meta: false,
            })
            .collect(),
        names,
        decls,
        extra_const_names: Vec::new(),
        ext_entries: Vec::new(),
        parents: Vec::new(),
        extra_mod_uses: Vec::new(),
        ranges: Vec::new(),
        expr_nodes: 0,
        bytes: 0,
    }
}

fn write(path: &Path, modules: Vec<ModuleFacts>) {
    let f = FactsFile {
        schema: FACTS_SCHEMA.into(),
        modules: modules
            .into_iter()
            .map(|facts| PackagedFacts {
                package: "test".into(),
                facts,
            })
            .collect(),
    };
    std::fs::write(path, serde_json::to_string(&f).unwrap()).unwrap();
}

fn extract(db: &Path, facts: &Path, cache: &Path) -> pipeline::ExtractStats {
    let mut dbh = Db::open(db).unwrap();
    let blobs = DirBlobs::new(cache).unwrap();
    let mut src = JsonSource::open(facts).unwrap();
    pipeline::extract(&mut dbh, &blobs, &mut src, &[], false).unwrap()
}

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("lean-graph-test-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn homonyms_are_kept_apart() {
    use ConstKind::*;
    let d = tmp("homonyms");
    let facts = d.join("f.json");
    // `f.eq_1` is generated in both C and D, which do not import each other.
    let mods = vec![
        module("A", &[], &[("f", Definition, &[])]),
        module(
            "C",
            &["A"],
            &[
                ("f.eq_1", Theorem, &["f", "c"]),
                ("c", Definition, &[]),
                ("c1", Theorem, &["f.eq_1"]),
            ],
        ),
        module(
            "D",
            &["A"],
            &[("f.eq_1", Theorem, &["f"]), ("d1", Theorem, &["f.eq_1"])],
        ),
        module("E", &["D"], &[("e1", Theorem, &["f.eq_1", "d1"])]),
    ];
    write(&facts, mods.clone());
    let st = extract(&d.join("g.sqlite"), &facts, &d.join("cache"));
    assert_eq!(st.update.homonyms, 1);
    let db = Db::open(&d.join("g.sqlite")).unwrap();
    let (g, ids) = db.load().unwrap();
    let named = g.decls_named("f.eq_1");
    assert_eq!(named.len(), 2);
    let (c, dd) = (g.decl("f.eq_1@C").unwrap(), g.decl("f.eq_1@D").unwrap());
    assert_ne!(c, dd);
    assert_eq!(g.key(c), "f.eq_1@C");
    let target = |src: &str| -> Vec<String> {
        let s = g.decl(src).unwrap();
        g.edges
            .iter()
            .filter(|e| e.src == s)
            .map(|e| g.key(e.dst).into_owned())
            .collect()
    };
    assert_eq!(target("c1"), vec!["f.eq_1@C"]);
    assert_eq!(target("d1"), vec!["f.eq_1@D"]);
    // E sees D's through its import.
    assert!(target("e1").contains(&"f.eq_1@D".to_owned()));
    // The cone of d1 does not leak into C.
    let out = Adj::new(&g, false);
    let m = cone(&g, &out, &[g.decl("d1").unwrap()], ConeMode::Proof);
    assert!(!m[g.decl("c").unwrap() as usize]);

    // Changing C keeps the ids of what it still defines.
    let before = ids.decls[c as usize];
    let mut mods = mods;
    mods[1] = module(
        "C",
        &["A"],
        &[("f.eq_1", Theorem, &["f"]), ("c1", Theorem, &["f.eq_1"])],
    );
    write(&facts, mods);
    let st = extract(&d.join("g.sqlite"), &facts, &d.join("cache"));
    assert_eq!((st.unchanged, st.update.modules_written), (3, 1));
    let (g2, ids2) = Db::open(&d.join("g.sqlite")).unwrap().load().unwrap();
    let c2 = g2.decl("f.eq_1@C").unwrap();
    assert_eq!(ids2.decls[c2 as usize], before);
    assert!(
        g2.decl("c")
            .is_none_or(|x| g2.decls[x as usize].module.is_none())
    );
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn fixture_loads_and_reloads_from_the_cache() {
    let d = tmp("fixture");
    let facts = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/elgot.facts.json");
    let st = extract(&d.join("g.sqlite"), &facts, &d.join("cache"));
    assert_eq!((st.modules, st.extracted, st.cache_hits), (11, 11, 0));
    // A new database over the same cache decodes nothing.
    let st = extract(&d.join("g2.sqlite"), &facts, &d.join("cache"));
    assert_eq!((st.extracted, st.cache_hits), (0, 11));
    assert_eq!(st.cache_hit_rate, 1.0);
    let (g, _) = Db::open(&d.join("g2.sqlite")).unwrap().load().unwrap();
    assert!(g.decls.iter().filter(|x| x.module.is_some()).count() >= 398);
    assert!(
        g.decls
            .iter()
            .any(|x| x.sizes.value_tree > x.value_size as u64)
    );
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn cas_facts_use_a_separate_derivation_index() {
    use covalence_lean_graph_store::cache::{Blobs, CasBlobs};
    let cas = std::sync::Arc::new(covalence_cas_memory::MemoryCas::default());
    let index = std::sync::Arc::new(covalence_kv_memory::MemoryKv::default());
    let blobs = CasBlobs { cas, index };
    let key = covalence_lean_graph_store::keys::raw(b"input identity");
    assert_eq!(blobs.get(&key).unwrap(), None);
    blobs.put(&key, b"derived facts").unwrap();
    assert_eq!(blobs.get(&key).unwrap(), Some(b"derived facts".to_vec()));
}
