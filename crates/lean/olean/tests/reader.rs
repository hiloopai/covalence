use covalence_cas_memory::MemoryCas;
use covalence_cas_trait::{Get, Put};
use covalence_lean_olean::{Error, Header, Layout, Object, Olean, Reference};
use covalence_lib_cid::{Blake3, Cid};
use covalence_lib_data::Bytes;

fn envelope(version: u8, layout: Layout) -> Vec<u8> {
    let mut bytes = match version {
        0 => b"oleanfile!!!!!!!".to_vec(),
        1 => {
            let mut b = vec![0; 48];
            b[..6].copy_from_slice(b"olean\x01");
            b[6..9].copy_from_slice(b"abc");
            b
        }
        2 => {
            let mut b = vec![0; 80];
            b[..7].copy_from_slice(b"olean\x02\x01");
            b[7..14].copy_from_slice(b"4.19.0\0");
            b[40..43].copy_from_slice(b"abc");
            b
        }
        _ => unreachable!(),
    };
    let word: &[u8] = match layout {
        Layout::Little64 => &0x10000_u64.to_le_bytes(),
        Layout::Big64 => &0x10000_u64.to_be_bytes(),
        Layout::Little32 => &0x10000_u32.to_le_bytes(),
        Layout::Big32 => &0x10000_u32.to_be_bytes(),
    };
    bytes.extend_from_slice(word);
    bytes
}

fn file() -> Bytes {
    let mut bytes = envelope(2, Layout::Little64);
    // Root constructor with three pointers: a string, an array, and an immediate.
    bytes.extend_from_slice(&(0x10000_u64 + 96).to_le_bytes());
    bytes.extend_from_slice(&[0, 0, 0, 0, 0, 0, 3, 0]);
    bytes.extend_from_slice(&(0x10000_u64 + 128).to_le_bytes());
    bytes.extend_from_slice(&(0x10000_u64 + 168).to_le_bytes());
    bytes.extend_from_slice(&85_u64.to_le_bytes());
    bytes.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 249]);
    bytes.extend_from_slice(&6_u64.to_le_bytes());
    bytes.extend_from_slice(&6_u64.to_le_bytes());
    bytes.extend_from_slice(&5_u64.to_le_bytes());
    bytes.extend_from_slice(b"hello\0\0\0");
    bytes.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 246]);
    bytes.extend_from_slice(&1_u64.to_le_bytes());
    bytes.extend_from_slice(&1_u64.to_le_bytes());
    bytes.extend_from_slice(&1_u64.to_le_bytes());
    bytes.into()
}

#[test]
fn envelopes_and_all_truncated_prefixes() {
    for version in 0..=2 {
        for layout in [
            Layout::Little64,
            Layout::Big64,
            Layout::Little32,
            Layout::Big32,
        ] {
            let bytes = envelope(version, layout);
            let header = Header::parse(&bytes, layout).unwrap();
            assert_eq!(header.version, version);
            assert_eq!(header.base_address, 0x10000);
            assert_eq!(header.size, bytes.len());
            assert_eq!(header.same_build(&header), version != 0);
            for end in 0..bytes.len() {
                assert!(
                    Header::parse(&bytes[..end], layout).is_err(),
                    "version {version}, prefix {end}"
                );
            }
            assert!(Olean::parse(bytes.into(), layout).is_err());
        }
    }
    for version in [3, 4, 255] {
        assert!(
            matches!(Header::parse(&[b'o', b'l', b'e', b'a', b'n', version], Layout::Little64), Err(Error::Version { version: found }) if found == version)
        );
    }
    let mut bytes = envelope(2, Layout::Little64);
    bytes[7] = 255;
    assert!(Header::parse(&bytes, Layout::Little64).is_err());
}

#[test]
fn safe_object_views_and_external_references() {
    let artifact = Olean::parse(file(), Layout::Little64).unwrap();
    let root = artifact.object(artifact.root().unwrap()).unwrap();
    let references = root.references().collect::<Vec<_>>();
    assert_eq!(references.len(), 3);
    assert!(matches!(
        artifact.object(references[0]).unwrap(),
        Object::String("hello")
    ));
    let array = artifact.object(references[1]).unwrap();
    assert_eq!(
        array.references().collect::<Vec<_>>(),
        [Reference::Scalar(0)]
    );
    assert!(matches!(
        artifact.object(references[2]).unwrap(),
        Object::Scalar(42)
    ));
    for address in [0, 0x10000, 0x10000 + 88, 0x10000 + 97, u64::MAX - 1] {
        assert!(artifact.object(Reference::Address(address)).is_err());
    }
    let mut bytes = file().to_vec();
    bytes[176..184].copy_from_slice(&u64::MAX.to_le_bytes());
    let artifact = Olean::parse(bytes.into(), Layout::Little64).unwrap();
    assert!(artifact.object(references[1]).is_err());
}

#[test]
fn arbitrary_and_truncated_object_bytes_do_not_panic() {
    let bytes = file();
    for end in 96..bytes.len() {
        let artifact = Olean::parse(bytes.slice(..end), Layout::Little64).unwrap();
        for address in (96..end + 16).step_by(8) {
            let _ = artifact.object(Reference::Address(0x10000 + address as u64));
        }
    }
    for index in 0..bytes.len() {
        for value in [0, 1, 127, 249, 255] {
            let mut modified = bytes.to_vec();
            modified[index] = value;
            if let Ok(artifact) = Olean::parse(modified.into(), Layout::Little64) {
                let _ = artifact
                    .root()
                    .and_then(|reference| artifact.object(reference));
            }
        }
    }
}

#[test]
fn bounded_disk_stream_and_blob_round_trip() {
    let bytes = file();
    let artifact = Olean::read(bytes.as_ref(), Layout::Little64, bytes.len() as u64).unwrap();
    assert!(matches!(
        Olean::read(bytes.as_ref(), Layout::Little64, 10),
        Err(Error::Limit { .. })
    ));
    assert!(matches!(
        Olean::read_blob(&bytes, Layout::Little64, 10),
        Err(Error::Limit { .. })
    ));
    assert_eq!(
        Olean::read_blob(&bytes, Layout::Little64, 1000)
            .unwrap()
            .bytes(),
        &bytes
    );
    let mut output = tempfile::NamedTempFile::new().unwrap();
    artifact.write_to(&mut output).unwrap();
    assert_eq!(
        Olean::read_path(output.path(), Layout::Little64, 1000)
            .unwrap()
            .bytes(),
        &bytes
    );
    assert_eq!(artifact.payload(), bytes.slice(88..));
}

struct Corrupt;
impl Get for Corrupt {
    fn get_unchecked(&self, _: &Cid) -> Result<Option<Bytes>, covalence_cas_trait::Error> {
        Ok(Some(file()))
    }
}

#[test]
fn cas_missing_corrupt_malformed_and_round_trip() {
    let store = MemoryCas::default();
    let missing = Cid::from(Blake3::of(b"missing"));
    assert!(
        Olean::from_cas(&store, &missing, Layout::Little64, 1000)
            .unwrap()
            .is_none()
    );
    assert!(matches!(
        Olean::from_cas(&Corrupt, &missing, Layout::Little64, 1000),
        Err(Error::Cas { .. })
    ));
    let malformed = store.put(Bytes::from_static(b"not an olean")).unwrap();
    assert!(matches!(
        Olean::from_cas(&store, &malformed, Layout::Little64, 1000),
        Err(Error::Invalid { .. })
    ));
    let artifact = Olean::parse(file(), Layout::Little64).unwrap();
    let cid = artifact.put(&store).unwrap();
    assert_eq!(
        Olean::from_cas(&store, &cid, Layout::Little64, 1000)
            .unwrap()
            .unwrap()
            .bytes(),
        artifact.bytes()
    );
    assert!(matches!(
        Olean::from_cas(&store, &cid, Layout::Little64, 10),
        Err(Error::Limit { .. })
    ));
    pollster::block_on(async {
        assert_eq!(artifact.aput(&store).await.unwrap(), cid);
        assert_eq!(
            Olean::afrom_cas(&store, &cid, Layout::Little64, 1000)
                .await
                .unwrap()
                .unwrap()
                .bytes(),
            artifact.bytes()
        );
        assert!(
            Olean::afrom_cas(&store, &missing, Layout::Little64, 1000)
                .await
                .unwrap()
                .is_none()
        );
    });
}

/// Opt in with `cargo test -p covalence-lean-olean -- --ignored` and Lean on PATH.
#[test]
#[ignore = "requires an installed Lean compiler; no compiler downloads during CI"]
fn real_lean_compiler_output() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("Example.lean"),
        "prelude\naxiom answer : Sort 1\n",
    )
    .unwrap();
    let status = std::process::Command::new("lean")
        .current_dir(dir.path())
        .args(["-o", "Example.olean", "Example.lean"])
        .status()
        .unwrap();
    assert!(status.success());
    let artifact =
        Olean::read_path(dir.path().join("Example.olean"), Layout::Little64, 1 << 20).unwrap();
    assert_eq!(artifact.header().version, 2);
    let root = artifact.object(artifact.root().unwrap()).unwrap();
    assert!(matches!(root, Object::Constructor { tag: 0, .. }));
    let fields = root.references().collect::<Vec<_>>();
    assert_eq!(fields.len(), 5);
    // ModuleData.constNames is its second pointer field in both sampled schemas.
    let names = artifact.object(fields[1]).unwrap();
    assert!(matches!(names, Object::Array(_)));
    assert_eq!(names.references().len(), 1);
    let name = artifact.object(names.references().next().unwrap()).unwrap();
    assert!(matches!(name, Object::Constructor { tag: 1, .. }));
    let mut found = false;
    for reference in name.references() {
        if matches!(
            artifact.object(reference).unwrap(),
            Object::String("answer")
        ) {
            found = true;
        }
    }
    assert!(found);
}

struct WrongFact;
impl Get for WrongFact {
    fn get_unchecked(&self, _: &Cid) -> Result<Option<Bytes>, covalence_cas_trait::Error> {
        unreachable!("the override supplies a fact")
    }
    fn get_fact_unchecked(
        &self,
        _: &Cid,
    ) -> Result<Option<covalence_lib_cid::Fact>, covalence_cas_trait::Error> {
        Ok(Some(
            covalence_lib_cid::Fact::new(Blake3::of(&file()), file())
                .unwrap()
                .widen(),
        ))
    }
}
impl covalence_cas_trait::AsyncGet for WrongFact {
    fn aget_unchecked<'a>(
        &'a self,
        _: &'a Cid,
    ) -> covalence_cas_trait::CasFuture<'a, Option<Bytes>> {
        unreachable!("the override supplies a fact")
    }
    fn aget_fact_unchecked<'a>(
        &'a self,
        cid: &'a Cid,
    ) -> covalence_cas_trait::CasFuture<'a, Option<covalence_lib_cid::Fact>> {
        covalence_cas_trait::ready(self.get_fact_unchecked(cid))
    }
}

#[test]
fn store_cannot_substitute_a_fact_for_another_key() {
    let requested = Cid::from(Blake3::of(b"another artifact"));
    assert!(matches!(
        Olean::from_cas(&WrongFact, &requested, Layout::Little64, 1000),
        Err(Error::Cas { .. })
    ));
    assert!(matches!(
        pollster::block_on(Olean::afrom_cas(
            &WrongFact,
            &requested,
            Layout::Little64,
            1000
        )),
        Err(Error::Cas { .. })
    ));
}

struct WrongRange;
impl covalence_blob_trait::Blob for WrongRange {
    fn size(&self) -> Result<u64, covalence_blob_trait::Error> {
        Ok(200)
    }
    fn read_range(&self, _: u64, _: u64) -> Result<Bytes, covalence_blob_trait::Error> {
        Ok(Bytes::new())
    }
}

#[test]
fn blob_reply_must_match_reported_size() {
    assert!(matches!(
        Olean::read_blob(&WrongRange, Layout::Little64, 1000),
        Err(Error::Invalid { .. })
    ));
}

#[test]
fn semantic_heaps_reject_empty_and_overflowing_parts() {
    use covalence_lean_olean::format::{Header, Heap, Part};
    assert!(Heap::from_parts(vec![]).is_err());
    let part = Part {
        path: "overflow.olean".into(),
        header: Header {
            format_version: 2,
            flags: 0,
            lean_version: "4.35.0-rc4".into(),
            githash: "0".repeat(40),
            base_addr: u64::MAX - 7,
        },
        bytes: vec![0; 96],
    };
    assert!(Heap::from_parts(vec![part]).is_err());
}

#[test]
fn semantic_reader_rejects_cyclic_lists_and_overflowing_lengths() {
    use covalence_lean_olean::{
        format::{Heap, Part},
        schema::object::Val,
    };
    use std::path::PathBuf;

    let address = 0x10000_u64 + 96;
    let heap = |tag: u8, fields: u8, words: &[u64]| {
        let mut bytes = envelope(2, Layout::Little64);
        bytes[7..17].copy_from_slice(b"4.35.0-rc4");
        bytes.extend_from_slice(&address.to_le_bytes());
        bytes.extend_from_slice(&[0, 0, 0, 0, 0, 0, fields, tag]);
        for word in words {
            bytes.extend_from_slice(&word.to_le_bytes());
        }
        Heap::from_parts(vec![
            Part::from_bytes(PathBuf::from("test.olean"), bytes).unwrap(),
        ])
        .unwrap()
    };
    let list = heap(1, 2, &[1, address]);
    assert!(list.list(Val(address)).is_err());
    let array = heap(246, 0, &[u64::MAX, 0]);
    assert!(array.array(Val(address)).is_err());
    assert!(array.obj(Val(address)).unwrap().u64_at(usize::MAX).is_err());
}
