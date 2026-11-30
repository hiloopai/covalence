use std::sync::Arc;

use covalence_cas_memory::MemoryCas;
use covalence_cas_oci::{Error, Projection, Rootfs};
use covalence_cas_prolly::Map;
use covalence_cas_trait::GetExt;
use covalence_cas_vfs::{Entry, Path};
use covalence_lib_cid::{Bdasl, Cid};
use covalence_lib_dasl::Value;
use covalence_oci_spec::{Algorithm, Digest, media_type};

fn empty() -> (Arc<MemoryCas>, Projection) {
    let cas = Arc::new(MemoryCas::default());
    (cas.clone(), Projection::new(cas))
}

fn header(kind: tar::EntryType, mode: u32, len: usize) -> tar::Header {
    let mut header = tar::Header::new_ustar();
    header.set_entry_type(kind);
    header.set_size(len as u64);
    header.set_mode(mode);
    header.set_uid(123);
    header.set_gid(456);
    header.set_mtime(1_700_000_000);
    header
}

fn file(tar: &mut tar::Builder<Vec<u8>>, path: &str, mode: u32, bytes: &[u8]) {
    tar.append_data(
        &mut header(tar::EntryType::Regular, mode, bytes.len()),
        path,
        bytes,
    )
    .unwrap();
}

fn apply(projection: &mut Projection, bytes: &[u8]) {
    projection
        .apply(
            media_type::OCI_LAYER,
            bytes,
            &Digest::sha256(bytes),
            bytes.len() as u64,
        )
        .unwrap();
}

#[test]
fn a_one_file_change_has_a_one_path_overlay_and_replays() {
    let (cas, mut previous) = empty();
    let mut next = Projection::new(cas.clone());
    let mut base = tar::Builder::new(Vec::new());
    for number in 0..1000 {
        file(
            &mut base,
            &format!("bin/file-{number:04}"),
            0o644,
            b"previous payload",
        );
    }
    let base = base.into_inner().unwrap();
    let mut changed = tar::Builder::new(Vec::new());
    file(&mut changed, "bin/file-0423", 0o600, b"new payload");
    apply(&mut previous, &base);
    apply(&mut next, &base);
    apply(&mut next, &changed.into_inner().unwrap());
    let previous = previous.finish().unwrap();
    let next = next.finish().unwrap();
    let overlay = previous.diff(&next).unwrap();
    let native: Cid = overlay.into();
    let record = cas.get_fact(&native).unwrap().unwrap();
    let Value::List(parts) = Value::decode(record.bytes()).unwrap() else {
        panic!("overlay record")
    };
    let [_, _, _, Value::Link(delta), Value::Link(attrs)] = parts.as_slice() else {
        panic!("overlay links")
    };
    let delta_cid = *delta;
    let delta = covalence_cas_vfs::Delta::load(&*cas, delta_cid).unwrap();
    let edits = delta
        .edits(cas.clone())
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(edits.len(), 1);
    assert_eq!(Map::open(cas.clone(), *attrs).len().unwrap(), 1);
    let structure_bytes: usize = [overlay, delta_cid, delta.changes, *attrs]
        .iter()
        .map(|cid| {
            let native: Cid = (*cid).into();
            cas.get_fact(&native).unwrap().unwrap().bytes().len()
        })
        .sum();
    assert!(structure_bytes < 1024);
    eprintln!(
        "overlay: 1 portable edit, 1 metadata edit, {structure_bytes} structure bytes (payload excluded)"
    );
    let path = Path::parse("bin/file-0423").unwrap();
    let restored = Rootfs::open(cas, previous.root())
        .unwrap()
        .apply(overlay)
        .unwrap();
    assert_eq!(restored.root(), next.root());
    assert_eq!(restored.tree().read(&path).unwrap(), b"new payload"[..]);
    assert_eq!(restored.metadata(&path).unwrap().unwrap().mode, 0o600);
    assert!(matches!(next.apply(overlay), Err(Error::Overlay)));
}

#[test]
fn layer_verification_checks_gzip_members_and_zstd_frames() {
    use std::io::Write;

    let mut tar = tar::Builder::new(Vec::new());
    file(&mut tar, "member", 0o644, b"payload");
    let bytes = tar.into_inner().unwrap();
    let midpoint = bytes.len() / 2;
    let gzip = |part: &[u8]| {
        let mut writer = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        writer.write_all(part).unwrap();
        writer.finish().unwrap()
    };
    let zstd = |part: &[u8]| zstd::stream::encode_all(part, 0).unwrap();
    let (cas, mut plain) = empty();
    apply(&mut plain, &bytes);
    let expected = plain.finish().unwrap().root();
    for (media, compress) in [
        (media_type::OCI_LAYER_GZIP, gzip as fn(&[u8]) -> Vec<u8>),
        (media_type::OCI_LAYER_ZSTD, zstd),
    ] {
        let compressed = [compress(&bytes[..midpoint]), compress(&bytes[midpoint..])].concat();
        let diff_id = Digest::of(Algorithm::Sha512, &bytes);
        let mut projection = Projection::new(cas.clone());
        projection
            .apply(media, &compressed, &diff_id, bytes.len() as u64)
            .unwrap();
        assert_eq!(projection.finish().unwrap().root(), expected);

        let mut projection = Projection::new(cas.clone());
        assert!(matches!(
            projection.apply(media, &compressed, &diff_id, (bytes.len() - 1) as u64),
            Err(Error::LayerSize { .. })
        ));
        assert!(matches!(projection.finish(), Err(Error::Incomplete)));

        let mut projection = Projection::new(cas.clone());
        assert!(
            projection
                .apply(
                    media,
                    &compressed[..compressed.len() - 1],
                    &diff_id,
                    bytes.len() as u64
                )
                .is_err()
        );
    }
    let mut projection = Projection::new(cas);
    assert!(matches!(
        projection.apply(
            media_type::OCI_LAYER,
            &bytes,
            &Digest::sha256(b"wrong"),
            bytes.len() as u64
        ),
        Err(Error::DiffId)
    ));
}

#[test]
fn rejects_traversal_and_does_not_follow_symlinks() {
    for name in [b"../escape".as_slice(), b"/absolute", b"safe/../escape"] {
        let mut tar = tar::Builder::new(Vec::new());
        tar.append_pax_extensions([("path", name)]).unwrap();
        file(&mut tar, "placeholder", 0o644, b"");
        let bytes = tar.into_inner().unwrap();
        let (_, mut projection) = empty();
        assert!(matches!(
            projection.apply(
                media_type::OCI_LAYER,
                &bytes,
                &Digest::sha256(&bytes),
                bytes.len() as u64
            ),
            Err(Error::Archive { .. })
        ));
    }
    let mut tar = tar::Builder::new(Vec::new());
    tar.append_link(
        &mut header(tar::EntryType::Symlink, 0o777, 0),
        "link",
        "../../etc",
    )
    .unwrap();
    file(
        &mut tar,
        "link/cov-p12-sentinel",
        0o644,
        b"never written to disk",
    );
    let bytes = tar.into_inner().unwrap();
    let (_, mut projection) = empty();
    assert!(matches!(
        projection.apply(
            media_type::OCI_LAYER,
            &bytes,
            &Digest::sha256(&bytes),
            bytes.len() as u64
        ),
        Err(Error::Archive { .. })
    ));
    assert!(matches!(projection.finish(), Err(Error::Incomplete)));
}

#[test]
fn separate_inode_identity_and_metadata_are_canonical() {
    fn project(entries: &[&str], link: bool) -> (Cid<Bdasl>, Cid<Bdasl>) {
        let (_, mut projection) = empty();
        let mut tar = tar::Builder::new(Vec::new());
        file(&mut tar, entries[0], 0o644, b"same content");
        if link {
            tar.append_link(
                &mut header(tar::EntryType::Link, 0o644, 0),
                entries[1],
                entries[0],
            )
            .unwrap();
        } else {
            file(&mut tar, entries[1], 0o644, b"same content");
        }
        apply(&mut projection, &tar.into_inner().unwrap());
        let rootfs = projection.finish().unwrap();
        let path = Path::parse("a").unwrap();
        let attrs = rootfs.metadata(&path).unwrap().unwrap();
        assert_eq!(attrs.hardlink, link.then_some(path.clone()));
        assert!(matches!(
            rootfs.tree().lookup(&path).unwrap(),
            Some(Entry::File { .. })
        ));
        (rootfs.root(), rootfs.tree().root())
    }
    let linked = project(&["a", "z"], true);
    assert_eq!(linked, project(&["z", "a"], true));
    let independent = project(&["a", "z"], false);
    assert_ne!(linked.0, independent.0);
    assert_eq!(linked.1, independent.1);
}
