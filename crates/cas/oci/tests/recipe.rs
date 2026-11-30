//! Recipe changes the Lean model leaves out: xattrs, sub-second and negative
//! times, long paths, hardlink groups and refused names.

use std::{collections::BTreeMap, sync::Arc};

use covalence_cas_memory::MemoryCas;
use covalence_cas_oci::{Change, Error, Metadata, Projection};
use covalence_cas_trait::Cas;
use covalence_cas_vfs::Path;
use covalence_lib_data::Bytes;
use covalence_oci_spec::{Digest, media_type};

fn metadata(mode: u16) -> Metadata {
    Metadata {
        uid: 1000,
        gid: 3_000_000,
        mode,
        mtime_seconds: 1_700_000_000,
        mtime_nanos: 123_456_789,
        xattrs: BTreeMap::new(),
        hardlink: None,
    }
}

fn replay(cas: &Arc<dyn Cas>, layers: &[Vec<u8>]) -> Projection {
    let mut projection = Projection::new(cas.clone());
    for layer in layers {
        projection
            .apply(
                media_type::OCI_LAYER,
                layer,
                &Digest::sha256(layer),
                1 << 24,
            )
            .unwrap();
    }
    projection
}

#[test]
fn recorded_layers_carry_what_headers_cannot() {
    let cas = MemoryCas::default().into_dyn();
    let long = ["d".repeat(60), "e".repeat(60), "f".repeat(60)].join("/");
    let mut tagged = metadata(0o644);
    tagged.xattrs.insert(
        Bytes::from_static(b"user.origin"),
        Bytes::from_static(b"\x00binary"),
    );
    let mut old = metadata(0o600);
    old.mtime_seconds = -2;
    old.mtime_nanos = 250_000_000;
    let changes = [
        Change::File {
            path: Path::parse(&long).unwrap(),
            bytes: Bytes::from_static(b"long"),
            metadata: tagged.clone(),
        },
        Change::Symlink {
            path: Path::parse("link").unwrap(),
            target: Bytes::from(vec![b't'; 200]),
            metadata: metadata(0o600),
        },
        Change::Directory {
            path: Path::parse("dir").unwrap(),
            metadata: tagged,
        },
        Change::File {
            path: Path::parse("old").unwrap(),
            bytes: Bytes::from_static(b"1969"),
            metadata: old.clone(),
        },
    ];
    let mut recorder = Projection::new(cas.clone());
    let layers = recorder.record_changes(&changes).unwrap();
    assert_eq!(layers.len(), 1);
    let direct = recorder.finish().unwrap();
    let replayed = replay(&cas, &layers).finish().unwrap();
    assert_eq!(replayed.root(), direct.root());
    let read = replayed
        .metadata(&Path::parse("old").unwrap())
        .unwrap()
        .unwrap();
    assert_eq!((read.mtime_seconds, read.mtime_nanos), (-2, 250_000_000));
    let link = replayed
        .metadata(&Path::parse("link").unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(link.mode, 0o777);
    let dir = replayed
        .metadata(&Path::parse("dir").unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(dir.xattrs.len(), 1);
}

#[test]
fn metadata_changes_leave_hardlink_groups() {
    let cas = MemoryCas::default().into_dyn();
    let mut tar = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(tar::EntryType::Regular);
    header.set_size(4);
    header.set_mode(0o644);
    header.set_uid(0);
    header.set_gid(0);
    header.set_mtime(5);
    tar.append_data(&mut header, "a", &b"data"[..]).unwrap();
    let mut link = header.clone();
    link.set_entry_type(tar::EntryType::Link);
    link.set_size(0);
    tar.append_link(&mut link, "b", "a").unwrap();
    let base = tar.into_inner().unwrap();

    let change = [Change::Metadata {
        path: Path::parse("b").unwrap(),
        metadata: metadata(0o600),
    }];
    let mut direct = replay(&cas, std::slice::from_ref(&base));
    let layers = direct.record_changes(&change).unwrap();
    let direct = direct.finish().unwrap();
    let mut layers_after = vec![base];
    layers_after.extend(layers);
    let replayed = replay(&cas, &layers_after).finish().unwrap();
    assert_eq!(replayed.root(), direct.root());
    for (name, mode) in [("a", 0o644), ("b", 0o600)] {
        let attrs = direct
            .metadata(&Path::parse(name).unwrap())
            .unwrap()
            .unwrap();
        assert_eq!((attrs.mode, attrs.hardlink), (mode, None), "{name}");
    }
}

#[test]
fn refuses_what_a_layer_cannot_say() {
    let refused = |change: Change| {
        let mut projection = Projection::new(MemoryCas::default().into_dyn());
        let error = projection.apply_changes(&[change]).unwrap_err();
        assert!(matches!(projection.finish(), Err(Error::Incomplete)));
        error
    };
    for change in [
        Change::Remove { path: Path::root() },
        Change::Directory {
            path: Path::root(),
            metadata: metadata(0o755),
        },
        Change::File {
            path: Path::parse("a/.wh.b").unwrap(),
            bytes: Bytes::new(),
            metadata: metadata(0o644),
        },
        Change::Clear {
            path: Path::parse(".wh..wh..opq").unwrap(),
        },
        Change::File {
            path: Path::parse(["x"; 129].join("/")).unwrap(),
            bytes: Bytes::new(),
            metadata: metadata(0o644),
        },
    ] {
        assert!(matches!(refused(change), Error::Archive { .. }));
    }
    let mut system = metadata(0o644);
    system
        .xattrs
        .insert(Bytes::from_static(b"security.capability"), Bytes::new());
    assert!(matches!(
        refused(Change::File {
            path: Path::parse("ping").unwrap(),
            bytes: Bytes::new(),
            metadata: system,
        }),
        Error::Unsupported { .. }
    ));
    assert!(matches!(
        refused(Change::Metadata {
            path: Path::parse("missing").unwrap(),
            metadata: metadata(0o644),
        }),
        Error::Absent { .. }
    ));
}

/// PAX records end at a newline and split at the first `=`, so recipes
/// refuse xattrs, long paths and long link targets that could not be read
/// back, on both the direct and the recording path.
#[test]
fn refuses_bytes_a_pax_record_cannot_hold() {
    let mut newline_value = metadata(0o644);
    newline_value.xattrs.insert(
        Bytes::from_static(b"user.note"),
        Bytes::from_static(b"first\nsecond"),
    );
    let mut equals_key = metadata(0o644);
    equals_key
        .xattrs
        .insert(Bytes::from_static(b"user.a=b"), Bytes::from_static(b"x"));
    let long_newline = format!("{}\n", "n".repeat(120));
    let changes = [
        Change::File {
            path: Path::parse("a").unwrap(),
            bytes: Bytes::new(),
            metadata: newline_value,
        },
        Change::Directory {
            path: Path::parse("d").unwrap(),
            metadata: equals_key,
        },
        Change::File {
            path: Path::parse(&long_newline).unwrap(),
            bytes: Bytes::new(),
            metadata: metadata(0o644),
        },
        Change::Remove {
            path: Path::parse(&long_newline).unwrap(),
        },
        Change::Symlink {
            path: Path::parse("l").unwrap(),
            target: Bytes::from(long_newline.clone().into_bytes()),
            metadata: metadata(0o644),
        },
    ];
    for change in changes {
        for record in [false, true] {
            let mut projection = Projection::new(MemoryCas::default().into_dyn());
            let result = if record {
                projection
                    .record_changes(std::slice::from_ref(&change))
                    .map(drop)
            } else {
                projection.apply_changes(std::slice::from_ref(&change))
            };
            assert!(
                matches!(result, Err(Error::Unsupported { .. })),
                "{change:?} record={record}: {result:?}"
            );
        }
    }

    // The same bytes in short names and link targets need no PAX record.
    let mut fine = metadata(0o644);
    fine.xattrs.insert(
        Bytes::from_static(b"user.note"),
        Bytes::from_static(b"one line, a=b"),
    );
    let cas = MemoryCas::default().into_dyn();
    let changes = [
        Change::File {
            path: Path::parse("short\nname").unwrap(),
            bytes: Bytes::from_static(b"x"),
            metadata: fine,
        },
        Change::Symlink {
            path: Path::parse("l").unwrap(),
            target: Bytes::from_static(b"two\nlines"),
            metadata: metadata(0o644),
        },
    ];
    let mut recorder = Projection::new(cas.clone());
    let layers = recorder.record_changes(&changes).unwrap();
    assert_eq!(
        replay(&cas, &layers).finish().unwrap().root(),
        recorder.finish().unwrap().root()
    );
}
