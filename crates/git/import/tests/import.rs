use std::{fs, path::Path, process::Command, sync::Arc};

use covalence_cas_memory::MemoryCas;
use covalence_cas_prolly::Map;
use covalence_cas_trait::{Cas, GetExt, Put};
use covalence_git_import::{Error, Importer, Index, LfsPointer};
use covalence_git_object::{
    Absence, Error as ObjectError, Kind, Lookup, MemoryObjects, Object, ObjectFormat, Objects, Oid,
    testing::{fixture, git, git_text, init, load, load_pack, oracle},
    to_hex,
};
use covalence_git_pack::{CachedPack, Idx, Pack};
use covalence_lib_cid::{Blake3, Sha256};
use covalence_lib_dasl::Value;

fn compare_pack(path: &Path, expected: &MemoryObjects) -> Index {
    let format = expected.format();
    let cached = CachedPack::open(path, format).unwrap();
    let pack = Pack::open(fs::read(path).unwrap(), format).unwrap();
    let idx = Idx::open(fs::read(path.with_extension("idx")).unwrap(), format).unwrap();
    let external = MemoryObjects::new(format);
    let from_pack =
        |rows: &mut dyn Iterator<Item = Result<(Oid, Object), covalence_git_pack::Error>>| {
            let cas = MemoryCas::default().into_dyn();
            let mut importer = Importer::new(cas.clone(), format);
            for row in rows {
                let (id, object) = row.unwrap();
                assert_eq!(expected.get(&id).unwrap().found().as_ref(), Some(&object));
                importer.insert(id, object).unwrap();
            }
            let local = importer.finish().unwrap();
            let reopened = Index::open(cas, format, local.root());
            for (id, object) in expected.iter() {
                let record = local.native(id).unwrap().unwrap();
                assert_eq!(
                    (record.kind, record.len, record.cid),
                    (
                        object.kind,
                        object.content.len() as u64,
                        Blake3::of(&object.content)
                    )
                );
                assert_eq!(reopened.get(id).unwrap().found().as_ref(), Some(object));
            }
            reopened
        };
    let local = from_pack(&mut cached.objects());
    let remote = from_pack(&mut pack.objects(&idx, &external).unwrap());
    assert_eq!(local.root(), remote.root());
    local
}

#[test]
fn pinned_packs_agree_with_stock_git() {
    for (name, count) in [
        ("oracle-trees.pack", oracle::TREES_PACK_OBJECTS),
        ("oracle-full.pack", oracle::FULL_PACK_OBJECTS),
    ] {
        let path = fixture(name);
        let expected = load_pack(&path, ObjectFormat::Sha1);
        assert_eq!(expected.len(), count);
        compare_pack(&path, &expected);
    }
}

#[test]
fn stock_git_verifies_exported_signatures_in_both_formats() {
    let tmp = tempfile::tempdir().unwrap();
    let key = tmp.path().join("signing-key");
    assert!(
        Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-f"])
            .arg(&key)
            .status()
            .unwrap()
            .success()
    );
    let allowed = tmp.path().join("signers");
    fs::write(
        &allowed,
        format!(
            "a@example.com {}",
            fs::read_to_string(key.with_extension("pub")).unwrap()
        ),
    )
    .unwrap();
    for format in [ObjectFormat::Sha1, ObjectFormat::Sha256] {
        let source = tempfile::tempdir().unwrap();
        let repo = source.path();
        init(repo, format);
        git(repo, &["config", "gpg.format", "ssh"], b"");
        git(
            repo,
            &["config", "user.signingkey", key.to_str().unwrap()],
            b"",
        );
        let blob = git_text(repo, &["hash-object", "-w", "--stdin"], b"\0data\xff");
        let foreign = "ab".repeat(format.id_len());
        let mut entries = format!(
            "100755 blob {blob}\texec\0\
            120000 blob {blob}\tlink\0\
            160000 commit {foreign}\tmodule\0\
            100644 blob {blob}\t"
        )
        .into_bytes();
        entries.extend(b"\xff\nname\0");
        let tree = git_text(repo, &["mktree", "--missing", "-z"], &entries);
        let commit = git_text(
            repo,
            &["commit-tree", "-S", "-m", "signed commit", &tree],
            b"",
        );
        git(
            repo,
            &["tag", "-a", "plain", &commit, "-m", "annotated tag"],
            b"",
        );
        git(
            repo,
            &["tag", "-s", "release", "plain", "-m", "signed outer tag"],
            b"",
        );
        let tag = git_text(repo, &["rev-parse", "refs/tags/release"], b"");
        let hash = git_text(
            repo,
            &["pack-objects", "--revs", "pack"],
            b"refs/tags/release\n",
        );
        let expected = load(repo, format);
        let view = compare_pack(&repo.join(format!("pack-{hash}.pack")), &expected);
        assert_eq!(
            view.get(&format.from_hex(&foreign).unwrap()).unwrap(),
            Lookup::Absent(Absence::Missing)
        );
        let restored = tempfile::tempdir().unwrap();
        let dest = restored.path();
        init(dest, format);
        for id in expected.ids() {
            let object = view.get(id).unwrap().found().unwrap();
            assert_eq!(
                git_text(
                    dest,
                    &["hash-object", "-w", "-t", object.kind.as_str(), "--stdin"],
                    &object.content
                ),
                to_hex(id)
            );
        }
        git(
            dest,
            &[
                "config",
                "gpg.ssh.allowedSignersFile",
                allowed.to_str().unwrap(),
            ],
            b"",
        );
        git(dest, &["verify-tag", &tag], b"");
        git(dest, &["verify-commit", &commit], b"");
    }
}

#[test]
fn wrong_format_kind_and_bytes_never_enter_the_index() {
    let cas = Arc::new(MemoryCas::default());
    let format = ObjectFormat::Sha256;
    let mut importer = Importer::new(cas.clone(), format);
    let object = Object::new(Kind::Blob, b"exact\r\n".as_slice());
    let id = object.id(format);
    assert!(matches!(
        importer.insert(object.id(ObjectFormat::Sha1), object.clone()),
        Err(Error::Object {
            source: ObjectError::Format { .. }
        })
    ));
    for wrong in [
        Object::new(Kind::Tag, object.content.clone()),
        Object::new(Kind::Blob, b"exact\n".as_slice()),
    ] {
        assert!(matches!(
            importer.insert(id, wrong),
            Err(Error::Object {
                source: ObjectError::Corrupt { .. }
            })
        ));
    }
    assert!(cas.is_empty());
    let empty = importer.finish().unwrap();
    assert_eq!(empty.get(&id).unwrap(), Lookup::Absent(Absence::Missing));
}

#[test]
fn neither_pack_reader_can_publish_a_swapped_index_id() {
    let format = ObjectFormat::Sha1;
    let repo = tempfile::tempdir().unwrap();
    let path = repo.path();
    init(path, format);
    let id = git_text(path, &["hash-object", "-w", "--stdin"], b"one blob");
    let hash = git_text(
        path,
        &["pack-objects", "pack"],
        format!("{id}\n").as_bytes(),
    );
    let idx_path = path.join(format!("pack-{hash}.idx"));
    let mut bytes = fs::read(&idx_path).unwrap();
    let last_digest_byte = 8 + 256 * 4 + format.id_len() - 1;
    bytes[last_digest_byte] ^= 1;
    fs::remove_file(&idx_path).unwrap();
    fs::write(&idx_path, &bytes).unwrap();
    let pack = Pack::open(fs::read(idx_path.with_extension("pack")).unwrap(), format).unwrap();
    let idx = Idx::open(bytes, format).unwrap();
    let external = MemoryObjects::new(format);
    let cached = CachedPack::open(idx_path, format).unwrap();
    for row in [
        cached.objects().next().unwrap(),
        pack.objects(&idx, &external).unwrap().next().unwrap(),
    ] {
        let (claim, object) = row.unwrap();
        assert_ne!(to_hex(&claim), id);
        let cas = Arc::new(MemoryCas::default());
        let mut importer = Importer::new(cas.clone(), format);
        assert!(
            matches!(importer.insert(claim, object), Err(Error::Object { source: ObjectError::Corrupt { id } }) if id == claim)
        );
        assert!(cas.is_empty());
    }
}

#[test]
fn a_valid_prolly_root_does_not_authorize_a_forged_git_binding() {
    let cas = MemoryCas::default().into_dyn();
    let format = ObjectFormat::Sha1;
    let object = Object::new(Kind::Blob, b"real".as_slice());
    let id = object.id(format);
    let body = cas.put(object.content).unwrap().cast().unwrap();
    for (kind, len, cid) in [
        ("tree", 4, body),
        ("blob", 3, body),
        ("blob", 4, Blake3::of(b"absent").into()),
    ] {
        let row = Value::List(vec![
            Value::String(kind.into()),
            Value::Integer(len),
            Value::Link(cid),
        ]);
        let map = Map::build(cas.clone(), [(id.to_bytes().into(), row)]).unwrap();
        let view = Index::open(cas.clone(), format, map.root());
        assert_eq!(view.native(&id).unwrap(), None);
        assert!(view.get(&id).is_err());
    }
}

#[test]
fn lfs_pointer_and_raw_payload_have_independent_identities() {
    let format = ObjectFormat::Sha256;
    let cas = MemoryCas::default().into_dyn();
    let bytes = b"payload";
    let sha = Sha256::of(bytes);
    let text = format!(
        "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize 7\n",
        hex::encode(sha.digest())
    );
    let blob = Object::new(Kind::Blob, text.clone());
    let id = blob.id(format);
    let pointer = LfsPointer::parse(&blob).unwrap();
    assert_eq!((pointer.oid, pointer.size), (sha, 7));
    assert!(LfsPointer::parse(&Object::new(Kind::Tag, text.clone())).is_none());
    for malformed in [
        text.replace("size 7", "size 07"),
        text.replace('\n', "\r\n"),
        text.replace("size", "ext-0-test ignored\nsize"),
        format!("{text}extra\n"),
    ] {
        assert!(LfsPointer::parse(&Object::new(Kind::Blob, malformed)).is_none());
    }
    let mut importer = Importer::new(cas.clone(), format);
    importer.insert(id, blob.clone()).unwrap();
    let view = importer.finish().unwrap();
    let payload_cid = Blake3::of(bytes);
    for wrong in [b"payload!".as_slice(), b"corrupt"] {
        assert!(matches!(
            pointer.store_payload(&*cas, wrong.into()),
            Err(Error::Payload)
        ));
    }
    assert!(cas.get_fact(&payload_cid.into()).unwrap().is_none());
    assert_eq!(
        pointer
            .store_payload(&*cas, bytes.as_slice().into())
            .unwrap(),
        payload_cid
    );
    assert_ne!(view.native(&id).unwrap().unwrap().cid, payload_cid);
    assert_eq!(view.get(&id).unwrap(), Lookup::Found(blob));
    assert_eq!(
        view.get(&format.hash_object(Kind::Blob, bytes)).unwrap(),
        Lookup::Absent(Absence::Missing)
    );
}
