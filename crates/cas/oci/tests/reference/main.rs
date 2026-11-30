use std::{
    collections::BTreeMap,
    env, fs, io,
    path::{Path as HostPath, PathBuf},
    sync::Arc,
};

use covalence_cas_memory::MemoryCas;
use covalence_cas_oci::{Error, Metadata, Projection, Rootfs};
use covalence_cas_vfs::{Entry, Path};
use covalence_lib_data::Bytes;
use covalence_lib_serde::Deserialize;
use covalence_oci_spec::{Digest, media_type::OCI_LAYER};
use tar::{Builder, EntryType, Header};

#[derive(Deserialize)]
#[serde(crate = "covalence_lib_serde::serde")]
struct Manifest {
    format: u32,
    fixtures: Vec<Fixture>,
}

#[derive(Deserialize)]
#[serde(crate = "covalence_lib_serde::serde")]
struct Fixture {
    name: String,
    layers: Vec<String>,
    expected: String,
}

#[derive(Deserialize)]
#[serde(crate = "covalence_lib_serde::serde")]
struct Snapshot {
    entries: Vec<Expected>,
}

#[derive(Deserialize)]
#[serde(crate = "covalence_lib_serde::serde")]
struct Expected {
    path: Option<String>,
    path_base64: Option<String>,
    kind: String,
    mode: u16,
    uid: u32,
    gid: u32,
    mtime_seconds: i64,
    mtime_nanos: u32,
    sha256: Option<String>,
    size: Option<u64>,
    target: Option<String>,
    target_base64: Option<String>,
    hardlink_group: Option<String>,
    hardlink_group_base64: Option<String>,
    #[serde(default)]
    xattrs: BTreeMap<String, String>,
    #[serde(default)]
    xattrs_base64: BTreeMap<String, String>,
}

fn fixture_bytes(directory: &HostPath, name: &str) -> Vec<u8> {
    let path = directory.join(name);
    fs::read(&path).unwrap_or_else(|error| panic!("read {}: {error}", path.display()))
}

fn apply(projection: &mut Projection, bytes: &[u8]) -> Result<(), Error> {
    projection.apply(OCI_LAYER, bytes, &Digest::sha256(bytes), bytes.len() as u64)
}

fn slash_path(path: &Path) -> Vec<u8> {
    path.key()
        .iter()
        .map(|&byte| if byte == 0 { b'/' } else { byte })
        .collect()
}

fn decode_base64(text: &str) -> Bytes {
    let mut decoded = Vec::new();
    let mut pending = 0_u16;
    let mut bits = 0;
    for symbol in text.trim_end_matches('=').bytes() {
        let value = match symbol {
            b'A'..=b'Z' => symbol - b'A',
            b'a'..=b'z' => symbol - b'a' + 26,
            b'0'..=b'9' => symbol - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => panic!("invalid base64 in reference fixture"),
        };
        pending = (pending << 6) | u16::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            decoded.push(u8::try_from(pending >> bits).unwrap());
            pending &= (1 << bits) - 1;
        }
    }
    assert!(bits < 6 && pending == 0, "invalid base64 tail");
    decoded.into()
}

fn either_bytes(text: Option<String>, encoded: Option<String>) -> Option<Bytes> {
    match (text, encoded) {
        (Some(text), None) => Some(text.into()),
        (None, Some(encoded)) => Some(decode_base64(&encoded)),
        (None, None) => None,
        (Some(_), Some(_)) => panic!("duplicate representations of fixture bytes"),
    }
}

fn assert_snapshot(fixture: &str, rootfs: &Rootfs, snapshot: Snapshot) {
    let rows: BTreeMap<_, _> = rootfs
        .tree()
        .walk()
        .unwrap()
        .map(|entry| {
            let (path, entry) = entry.unwrap();
            (slash_path(&path), (path, entry))
        })
        .collect();
    assert_eq!(rows.len(), snapshot.entries.len(), "{fixture}");
    for ((bytes, (path, entry)), expected) in rows.into_iter().zip(snapshot.entries) {
        let expected_path = either_bytes(expected.path, expected.path_base64).unwrap();
        assert_eq!(bytes, expected_path.as_ref(), "{fixture}: {path}");
        let attrs = rootfs.metadata(&path).unwrap().expect("entry metadata");
        let xattrs = expected
            .xattrs
            .into_iter()
            .map(|(name, value)| (name.into(), decode_base64(&value)))
            .chain(
                expected
                    .xattrs_base64
                    .into_iter()
                    .map(|(name, value)| (decode_base64(&name), decode_base64(&value))),
            )
            .collect();
        assert_eq!(
            attrs,
            Metadata {
                mode: expected.mode,
                uid: expected.uid,
                gid: expected.gid,
                mtime_seconds: expected.mtime_seconds,
                mtime_nanos: expected.mtime_nanos,
                xattrs,
                hardlink: either_bytes(expected.hardlink_group, expected.hardlink_group_base64)
                    .map(|bytes| Path::parse(bytes).unwrap()),
            },
            "{fixture}: {path}"
        );
        let kind = match entry {
            Entry::Directory { .. } => "directory",
            Entry::File {
                executable,
                content,
            } => {
                assert_eq!(executable, attrs.mode & 0o111 != 0, "{fixture}: {path}");
                let contents = rootfs.tree().read(&path).unwrap();
                assert_eq!(expected.size, Some(content.size), "{fixture}: {path}");
                let digest = Digest::sha256(&contents);
                assert_eq!(
                    expected.sha256.as_deref(),
                    Some(digest.encoded()),
                    "{fixture}: {path}"
                );
                "file"
            }
            Entry::Symlink { target } => {
                assert_eq!(
                    Some(target),
                    either_bytes(expected.target, expected.target_base64),
                    "{fixture}: {path}"
                );
                "symlink"
            }
        };
        assert_eq!(kind, expected.kind, "{fixture}: {path}");
    }
}

#[test]
#[ignore = "generate the pinned Linux reference fixtures first; see tests/reference/README.md"]
fn projection_matches_containerd() {
    let directory = PathBuf::from(
        env::var_os("COVALENCE_OCI_REFERENCE_FIXTURES").expect("fixture directory is required"),
    );
    let manifest: Manifest =
        serde_json::from_slice(&fixture_bytes(&directory, "manifest.json")).unwrap();
    assert_eq!(manifest.format, 1);
    assert!(!manifest.fixtures.is_empty());
    for fixture in manifest.fixtures {
        let mut projection = Projection::new(Arc::new(MemoryCas::default()));
        for layer in &fixture.layers {
            apply(&mut projection, &fixture_bytes(&directory, layer))
                .unwrap_or_else(|error| panic!("{layer}: {error}"));
        }
        let rootfs = projection.finish().unwrap();
        let expected =
            serde_json::from_slice(&fixture_bytes(&directory, &fixture.expected)).unwrap();
        assert_snapshot(&fixture.name, &rootfs, expected);
    }
}

fn header(kind: EntryType, size: u64) -> Header {
    let mut header = Header::new_gnu();
    header.set_entry_type(kind);
    header.set_size(size);
    header.set_mode(0o755);
    header.set_uid(0);
    header.set_gid(0);
    header.set_mtime(1700000000);
    header
}

#[test]
fn projection_refuses_mutation_below_symlink() {
    let mut base = Builder::new(Vec::new());
    base.append_data(&mut header(EntryType::Directory, 0), "real", io::empty())
        .unwrap();
    base.append_link(&mut header(EntryType::Symlink, 0), "alias", "real")
        .unwrap();
    let mut next = Builder::new(Vec::new());
    next.append_data(
        &mut header(EntryType::Regular, 3),
        "alias/child",
        &b"new"[..],
    )
    .unwrap();
    let mut projection = Projection::new(Arc::new(MemoryCas::default()));
    apply(&mut projection, &base.into_inner().unwrap()).unwrap();
    assert!(matches!(
        apply(&mut projection, &next.into_inner().unwrap()),
        Err(Error::Archive {
            reason: "entry lies below a non-directory"
        })
    ));
    assert!(matches!(projection.finish(), Err(Error::Incomplete)));
}
