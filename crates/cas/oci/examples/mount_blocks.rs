//! Write the portable block closure of a two-layer OCI fixture for a mount smoke.

use std::{fs, io, path::PathBuf, sync::Arc};

use covalence_cas_memory::MemoryCas;
use covalence_cas_oci::Projection;
use covalence_cas_vfs::{Path, closure};
use covalence_lib_error::BoxError;
use covalence_oci_spec::{Digest, media_type};
use serde_json::json;
use tar::{Builder, EntryType, Header};

const UID: u32 = 1234;
const GID: u32 = 2345;
const MODE: u16 = 0o701;
const MTIME: u64 = 123_456_789;

fn header(kind: EntryType, mode: u16, size: usize) -> Header {
    let mut header = Header::new_ustar();
    header.set_entry_type(kind);
    header.set_mode(mode.into());
    header.set_uid(UID.into());
    header.set_gid(GID.into());
    header.set_mtime(MTIME);
    header.set_size(size as u64);
    header
}

fn append(
    layer: &mut Builder<Vec<u8>>,
    path: &str,
    kind: EntryType,
    mode: u16,
    bytes: &[u8],
) -> io::Result<()> {
    layer.append_data(&mut header(kind, mode, bytes.len()), path, bytes)
}

fn layers() -> io::Result<[Vec<u8>; 2]> {
    let mut base = Builder::new(Vec::new());
    append(&mut base, "etc", EntryType::Directory, 0o755, b"")?;
    append(
        &mut base,
        "etc/config",
        EntryType::Regular,
        0o644,
        b"base\n",
    )?;
    append(
        &mut base,
        "etc/removed",
        EntryType::Regular,
        0o644,
        b"old\n",
    )?;

    let mut top = Builder::new(Vec::new());
    append(&mut top, "etc/config", EntryType::Regular, 0o644, b"top\n")?;
    append(&mut top, "etc/.wh.removed", EntryType::Regular, 0, b"")?;
    append(&mut top, "bin", EntryType::Directory, 0o755, b"")?;
    append(
        &mut top,
        "bin/run",
        EntryType::Regular,
        MODE,
        b"#!/bin/sh\nexit 0\n",
    )?;
    top.append_link(
        &mut header(EntryType::Link, MODE, 0),
        "bin/alias",
        "bin/run",
    )?;
    top.append_link(&mut header(EntryType::Symlink, 0o777, 0), "run", "bin/run")?;
    Ok([base.into_inner()?, top.into_inner()?])
}

fn main() -> Result<(), BoxError> {
    let output = std::env::args_os()
        .nth(1)
        .map(PathBuf::from)
        .ok_or("usage: mount_blocks OUTPUT_DIRECTORY")?;
    let mut projection = Projection::new(Arc::new(MemoryCas::default()));
    let layers = layers()?;
    let diff_ids = layers.each_ref().map(|layer| Digest::sha256(layer));
    for (layer, diff_id) in layers.iter().zip(&diff_ids) {
        projection.apply(media_type::OCI_LAYER, layer, diff_id, layer.len() as u64)?;
    }
    let rootfs = projection.finish()?;
    let run = rootfs
        .metadata(&Path::parse("bin/run")?)?
        .ok_or("no run metadata")?;
    let alias = rootfs
        .metadata(&Path::parse("bin/alias")?)?
        .ok_or("no alias metadata")?;
    assert_eq!((run.uid, run.gid, run.mode), (UID, GID, MODE));
    assert_eq!(run.mtime_seconds, MTIME as i64);
    assert!(run.hardlink.is_some() && run.hardlink == alias.hardlink);

    let tree = rootfs.tree();
    let blocks = output.join("blocks");
    fs::create_dir(&blocks)?;
    let mut block_count = 0;
    for block in closure::walk(&**tree.cas(), [tree.root()], |_| false) {
        let (cid, bytes) = block?;
        fs::write(blocks.join(cid.to_string()), bytes)?;
        block_count += 1;
    }
    println!(
        "{}",
        json!({
            "extended_root": rootfs.root().to_string(),
            "portable_root": tree.root().to_string(),
            "diff_ids": diff_ids.each_ref().map(Digest::as_str),
            "blocks": block_count,
            "extended_run": {"uid": run.uid, "gid": run.gid, "mode": run.mode,
                             "mtime": run.mtime_seconds, "hardlink_group": true},
        })
    );
    Ok(())
}
