use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use covalence_cas_checked::concat::{Limits, Part, Recipe, Source, concat};
use covalence_cas_checked::file::{self, Association, Content, Limits as FileLimits, Profile};
use covalence_cas_checked::{Error, Legacy, Operation, Scope, View};
use covalence_cas_memory::MemoryCas;
use covalence_cas_sqlite::SqliteCas;
use covalence_cas_trait::{Cas, Put};
use covalence_cas_vfs::file as codec;
use covalence_lib_cid::{Blake3, Cid};
use covalence_lib_data::Bytes;

fn view(store: Arc<dyn Cas>) -> View {
    View::new(
        Scope::new(
            "caller".into(),
            "namespace".into(),
            "grant".into(),
            1,
            Instant::now() + Duration::from_secs(60),
        ),
        Arc::new(|_: &Scope, _: Operation, _: &Cid| Ok(())),
        Arc::new(Legacy::local(store)),
    )
}

const LIMITS: Limits = Limits {
    output_bytes: 64,
    read_bytes: 64,
    parts: 16,
    depth: 5,
};

#[test]
fn concat_matches_eager_bytes_and_hash_for_memory_and_sqlite() {
    for store in [
        Arc::new(MemoryCas::default()) as Arc<dyn Cas>,
        Arc::new(SqliteCas::open_in_memory().unwrap()),
    ] {
        let plain = b"abcdef";
        let view = view(store.clone());
        let source = Put::put(store.as_ref(), Bytes::from_static(plain)).unwrap();
        let part_sets = [
            vec![],
            vec![Part::Copy {
                key: source,
                range: 2..5,
            }],
            vec![
                Part::Copy {
                    key: source,
                    range: 0..6,
                },
                Part::Literal(Bytes::from_static(b"+tail")),
                Part::Copy {
                    key: source,
                    range: 6..6,
                },
            ],
        ];
        for (parts, eager) in part_sets.iter().zip([
            vec![],
            plain[2..5].to_vec(),
            [plain.as_slice(), b"+tail"].concat(),
        ]) {
            let result = concat(&view, parts, LIMITS).unwrap();
            assert_eq!(result.bytes().as_ref(), eager);
            assert_eq!(*result.claim(), Blake3::of(&eager));
        }
        assert!(matches!(
            concat(
                &view,
                &[Part::Copy {
                    key: source,
                    range: 0..7
                }],
                LIMITS
            ),
            Err(Error::Bounds)
        ));
        assert!(matches!(
            concat(
                &view,
                &[Part::Copy {
                    key: source,
                    range: 0..1
                }],
                Limits {
                    read_bytes: 5,
                    ..LIMITS
                }
            ),
            Err(Error::Budget)
        ));
    }
}

#[test]
fn concat_charges_both_reads_of_a_shared_leaf() {
    let store = Arc::new(MemoryCas::default());
    let key: Cid = store.put(Bytes::from_static(b"four")).unwrap();
    let reader = view(store);
    let parts = [
        Part::Copy { key, range: 2..4 },
        Part::Copy { key, range: 0..2 },
    ];
    let limits = Limits {
        parts: 2,
        depth: 1,
        read_bytes: 8,
        output_bytes: 4,
    };
    let fact = concat(&reader, &parts, limits).unwrap();
    assert_eq!(fact.bytes().as_ref(), b"urfo");
    assert_eq!(*fact.claim(), Blake3::of(b"urfo"));
    assert!(matches!(
        concat(
            &reader,
            &parts,
            Limits {
                read_bytes: 7,
                ..limits
            }
        ),
        Err(Error::Budget)
    ));
}

#[derive(Clone)]
enum Row {
    Inline(&'static [u8], &'static [u8]),
    Concat(Vec<Part>),
}

struct Recipes(HashMap<Cid, Row>);

impl Source for Recipes {
    fn load(&self, key: Cid, _: usize, _: usize) -> Result<Option<Recipe>, Error> {
        Ok(self.0.get(&key).cloned().map(|row| match row {
            Row::Inline(bytes, frontier) => Recipe::Inline {
                bytes: Bytes::from_static(bytes),
                frontier: Some(Bytes::from_static(frontier)),
            },
            Row::Concat(parts) => Recipe::Concat(parts),
        }))
    }
}

#[test]
fn recipes_bound_work_reject_cycles_and_recheck_inline_fallback() {
    let leaf = Blake3::of(b"abc").into();
    let parent = Blake3::of(b"bc+").into();
    let cycle = Blake3::of(b"cycle").into();
    let mut recipes = Recipes(HashMap::from([
        (leaf, Row::Inline(b"abc", b"corrupt frontier")),
        (
            parent,
            Row::Concat(vec![
                Part::Copy {
                    key: leaf,
                    range: 1..3,
                },
                Part::Literal(Bytes::from_static(b"+")),
            ]),
        ),
        (
            cycle,
            Row::Concat(vec![Part::Copy {
                key: cycle,
                range: 0..1,
            }]),
        ),
    ]));
    let parts = [Part::Copy {
        key: parent,
        range: 0..3,
    }];
    assert_eq!(concat(&recipes, &parts, LIMITS).unwrap().bytes(), "bc+");
    for limits in [
        Limits { depth: 1, ..LIMITS },
        Limits {
            output_bytes: 5,
            ..LIMITS
        },
        Limits {
            read_bytes: 4,
            ..LIMITS
        },
        Limits { parts: 2, ..LIMITS },
    ] {
        assert!(matches!(
            concat(&recipes, &parts, limits),
            Err(Error::Budget)
        ));
    }
    assert!(matches!(
        concat(
            &recipes,
            &[Part::Copy {
                key: cycle,
                range: 0..1
            }],
            LIMITS
        ),
        Err(Error::Cycle)
    ));
    recipes
        .0
        .insert(leaf, Row::Inline(b"abX", b"same corrupt frontier"));
    assert!(matches!(
        concat(&recipes, &parts, LIMITS),
        Err(Error::Corrupt)
    ));
}

const FILE_LIMITS: FileLimits = FileLimits {
    blocks: 128,
    backing_bytes: 4096,
    block_bytes: 512,
    file_bytes: 64,
};

#[test]
fn filesystem_profiles_change_manifests_not_flat_identity() {
    for store in [
        Arc::new(MemoryCas::default()) as Arc<dyn Cas>,
        Arc::new(SqliteCas::open_in_memory().unwrap()),
    ] {
        let view = view(store.clone());
        for size in [0, 7, 8, 9, 15, 16, 17, 33] {
            let data = (0..size)
                .map(|index| b'a' + index as u8)
                .collect::<Vec<_>>();
            let flat = Blake3::of(&data);
            let layouts =
                [Profile::new(3, 2).unwrap(), Profile::new(4, 2).unwrap()].map(|profile| {
                    let content = codec::store(store.as_ref(), profile, &data).unwrap();
                    let is_flat = size as u64 <= profile.chunk_size();
                    assert_eq!(content.link.as_flat(), is_flat.then_some(flat));
                    assert_eq!(
                        file::read(&view, profile, content, 0, 40, FILE_LIMITS)
                            .unwrap()
                            .as_ref(),
                        data
                    );
                    assert_eq!(
                        file::read(&view, profile, content, 5, 12, FILE_LIMITS)
                            .unwrap()
                            .as_ref(),
                        &data[5.min(size)..17.min(size)]
                    );
                    assert!(
                        file::read(&view, profile, content, u64::MAX, 1, FILE_LIMITS)
                            .unwrap()
                            .is_empty()
                    );
                    if let Some(manifest) = content.link.as_manifest() {
                        let checked =
                            Association::check(&view, profile, manifest, flat, FILE_LIMITS)
                                .unwrap();
                        assert_eq!(checked.flat(), flat);
                        assert_eq!(checked.manifest(), manifest);
                        assert_eq!(checked.profile(), profile);
                        assert_eq!(checked.len(), size as u64);
                        assert!(matches!(
                            Association::check(
                                &view,
                                profile,
                                manifest,
                                Blake3::of(b"wrong"),
                                FILE_LIMITS
                            ),
                            Err(Error::Corrupt)
                        ));
                        for limits in [
                            FileLimits {
                                file_bytes: size as u64 - 1,
                                ..FILE_LIMITS
                            },
                            FileLimits {
                                blocks: 1,
                                ..FILE_LIMITS
                            },
                            FileLimits {
                                backing_bytes: 1,
                                ..FILE_LIMITS
                            },
                        ] {
                            assert!(matches!(
                                Association::check(&view, profile, manifest, flat, limits),
                                Err(Error::Budget)
                            ));
                        }
                    }
                    content.link
                });
            assert_eq!(layouts[0] == layouts[1], size <= 8);
        }
    }
}

#[test]
fn filesystem_short_read_checks_extent_and_keeps_missing_and_denied_distinct() {
    let store = Arc::new(MemoryCas::default());
    let profile = Profile::new(3, 2).unwrap();
    for bytes in [b"small".as_slice(), b"many chunks in this file".as_slice()] {
        let content = codec::store(store.as_ref(), profile, bytes).unwrap();
        let spoofed = Content {
            size: content.size - 1,
            ..content
        };
        assert!(matches!(
            file::read(
                &view(store.clone()),
                profile,
                spoofed,
                spoofed.size,
                6,
                FILE_LIMITS
            ),
            Err(Error::Corrupt)
        ));
        let empty = view(Arc::new(MemoryCas::default()));
        assert!(matches!(
            file::read(&empty, profile, content, content.size, 6, FILE_LIMITS),
            Err(Error::Incomplete)
        ));
    }
    let content = codec::store(store.as_ref(), profile, b"one root, multiple chunks").unwrap();
    let root: Cid = content.link.cid().into();
    let root_only = View::new(
        Scope::new(
            "caller".into(),
            "namespace".into(),
            "root-only".into(),
            1,
            Instant::now() + Duration::from_secs(60),
        ),
        Arc::new(move |_: &Scope, _: Operation, key: &Cid| {
            if *key == root {
                Ok(())
            } else {
                Err(Error::Denied)
            }
        }),
        Arc::new(Legacy::local(store)),
    );
    assert!(matches!(
        file::read(&root_only, profile, content, 0, 2, FILE_LIMITS),
        Err(Error::Denied)
    ));
    assert!(matches!(
        Association::check(
            &root_only,
            profile,
            content.link.as_manifest().unwrap(),
            Blake3::of(b"one root, multiple chunks"),
            FILE_LIMITS
        ),
        Err(Error::Denied)
    ));
}
