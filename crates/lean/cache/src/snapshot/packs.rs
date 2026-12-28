//! A derived representation, never another manifest. The validated v1 table
//! supplies the order, boundaries and hashes, even for an untrusted pack.

use std::{
    borrow::Borrow,
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::Read,
    path::Path,
};

use covalence_cas_fs::materialize::Folder;
use covalence_kv_trait::Kv;
use covalence_lib_cid::{Blake3, Sha256};
use covalence_lib_serde::Serialize;

use super::{Artifact, BuildSnapshot, Placement, Selection};
use crate::{
    demand,
    error::{Error, IoResult, Result, encode, invalid},
    lake_hash, storage,
};

// Keep even incompressible frames inside one bucket read. Bound the work for
// arbitrarily many tiny (including empty) files independently of byte size.
const MAX_BYTES: u64 = 1024 * 1024;
const MAX_FILES: usize = 512;

#[derive(Default)]
struct Pack<'a, S> {
    files: Vec<(&'a str, &'a Artifact<S>)>,
    bytes: u64,
}

#[derive(Default)]
pub(super) struct Size {
    files: usize,
    pub(super) bytes: u64,
}

impl Size {
    pub(super) fn eligible(bytes: u64) -> bool {
        bytes <= MAX_BYTES
    }

    // Called only for eligible members, including those outside a selection.
    pub(super) fn push(&mut self, next: u64) -> bool {
        let split = self.files == MAX_FILES || self.bytes + next > MAX_BYTES;
        if split {
            *self = Self::default();
        }
        self.files += 1;
        self.bytes += next;
        split
    }

    pub(super) fn worthwhile(&self, total: u64) -> bool {
        self.files >= 2 && self.bytes * 2 >= total
    }
}

fn plan<S: Borrow<str> + Default>(artifacts: &[(S, Artifact<S>)]) -> Vec<Pack<'_, S>> {
    let mut packs = Vec::new();
    let mut pack = Pack::default();
    let mut size = Size::default();
    for (name, artifact) in artifacts {
        if !Size::eligible(artifact.bytes) {
            continue;
        }
        if size.push(artifact.bytes) {
            packs.push(std::mem::take(&mut pack));
        }
        pack.files.push((name.borrow(), artifact));
        pack.bytes = size.bytes;
    }
    packs.push(pack);
    packs.retain(|pack| pack.files.len() > 1);
    packs
}

fn store_error(source: covalence_kv_trait::Error) -> Error {
    Error::Store {
        operation: "publish snapshot pack".into(),
        source,
    }
}

impl<'a, S: Borrow<str> + Serialize> Pack<'a, S> {
    fn key(&self, scope: &str) -> Result<String> {
        let id = Blake3::of(&encode(&self.files)?);
        Ok(format!("lake/{scope}/packs/v1/{id}.zst"))
    }

    fn slices<'b>(
        &self,
        mut raw: &'b [u8],
    ) -> impl Iterator<Item = (&'a str, &'a Artifact<S>, &'b [u8])> {
        self.files.iter().map(move |&(name, artifact)| {
            let (file, rest) = raw.split_at(artifact.bytes as usize);
            raw = rest;
            (name, artifact, file)
        })
    }

    fn verify(&self, raw: &[u8]) -> Result<()> {
        if raw.len() as u64 != self.bytes {
            return Err(invalid("wrong-length snapshot pack"));
        }
        for (name, artifact, bytes) in self.slices(raw) {
            if Sha256::of(bytes) != artifact.id()? {
                return Err(invalid("snapshot pack member does not match CID"));
            }
            lake_hash::check(name, bytes)?;
        }
        Ok(())
    }

    fn publish(&self, kv: &dyn Kv, scope: &str, dir: &Path) -> Result<()> {
        let key = self.key(scope)?;
        if kv.exists(key.as_bytes()).map_err(store_error)? {
            return Ok(());
        }
        let mut raw = vec![0; self.bytes as usize];
        let mut rest = raw.as_mut_slice();
        for &(name, artifact) in &self.files {
            let (file, tail) = rest.split_at_mut(artifact.bytes as usize);
            File::open(dir.join(name))
                .and_then(|mut f| f.read_exact(file))
                .operation("read snapshot pack member")?;
            rest = tail;
        }
        // The shared cache may have changed since publication of the blobs.
        self.verify(&raw)?;
        let frame =
            zstd::bulk::compress(&raw, super::ZSTD_LEVEL).operation("compress snapshot pack")?;
        kv.put_new(key.as_bytes(), frame.into())
            .map_err(store_error)?;
        Ok(())
    }

    fn fetch(&self, kv: &dyn Kv, key: &str) -> Option<Vec<u8>> {
        // A fixed writer bounds even the directory backend (its default
        // get_range reads the entire object). Reject trailing frames too.
        let mut frame = vec![0; zstd::zstd_safe::compress_bound(self.bytes as usize)];
        let len = kv
            .get_to(key.as_bytes(), &mut frame.as_mut_slice())
            .ok()??;
        let frame = frame.get(..usize::try_from(len).ok()?)?;
        if zstd::zstd_safe::find_frame_compressed_size(frame).ok()? != frame.len() {
            return None;
        }
        let raw = zstd::bulk::decompress(frame, self.bytes as usize).ok()?;
        self.verify(&raw).ok()?;
        Some(raw)
    }

    fn worthwhile(&self, missing: &BTreeSet<&str>) -> bool {
        let mut size = Size::default();
        for &(name, artifact) in &self.files {
            if missing.contains(name) {
                size.push(artifact.bytes);
            }
        }
        size.worthwhile(self.bytes)
    }
}

pub(super) fn publish(snapshot: &BuildSnapshot, kv: &dyn Kv, dir: &Path) -> Result<()> {
    storage::parallel(&plan(snapshot.artifacts.entries()), |_, pack| {
        pack.publish(kv, &snapshot.scope, dir)
    })?;
    Ok(())
}

pub(super) fn restore<'a, S: Borrow<str> + Serialize + Default + Sync>(
    snapshot: &'a Selection<S>,
    kv: &dyn Kv,
    dir: &Path,
    selected: &[&str],
) -> Result<BTreeMap<&'a str, Placement>> {
    let missing = selected
        .iter()
        .filter(|name| !dir.join(name).exists())
        .copied()
        .collect::<BTreeSet<_>>();
    if missing.len() < 2 {
        return Ok(BTreeMap::new());
    }
    let mut packs = snapshot
        .pack_ranges
        .iter()
        .flat_map(|range| plan(&snapshot.artifacts.entries()[range.clone()]))
        .collect::<Vec<_>>();
    packs.retain(|pack| pack.worthwhile(&missing));
    if packs.is_empty() {
        return Ok(BTreeMap::new());
    }
    let folder = Folder::open(dir).operation("open snapshot artifacts")?;
    let placed = storage::parallel(&packs, |_, pack| {
        let key = pack.key(&snapshot.scope)?;
        let mut placed = Vec::new();
        demand::body(|| -> Result<_> {
            // Only a pack failure is a miss. Local errors must propagate.
            let Some(raw) = pack.fetch(kv, &key) else {
                return Ok(None);
            };
            for (name, _, bytes) in pack.slices(&raw) {
                if !missing.contains(name) {
                    continue;
                }
                let Some(mut file) = folder
                    .stage_missing(name)
                    .operation("stage snapshot pack member")?
                else {
                    continue;
                };
                file.writer()
                    .write_all(bytes)
                    .operation("write snapshot pack member")?;
                if file.commit().operation("place snapshot pack member")? {
                    placed.push((name, Placement::Downloaded));
                }
            }
            Ok(Some(pack.bytes))
        })?;
        Ok(placed)
    })?;
    Ok(placed.into_iter().flatten().collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use covalence_kv_memory::MemoryKv;
    use std::fs;

    fn artifact(bytes: &[u8]) -> (String, Artifact) {
        let name = format!("{:016x}.art", lake_hash::of(bytes));
        (
            name,
            Artifact {
                cid: Sha256::of(bytes).to_string(),
                bytes: bytes.len() as u64,
            },
        )
    }

    #[test]
    fn planning_bounds_files_and_bytes_and_skips_large_files_and_singletons() {
        let mut artifacts = Vec::new();
        let sizes = [MAX_BYTES, MAX_BYTES + 1, MAX_BYTES - 1, 1]
            .into_iter()
            .chain(std::iter::repeat_n(1, MAX_FILES + 1));
        for (i, bytes) in sizes.enumerate() {
            artifacts.push((
                format!("{i:016x}"),
                Artifact {
                    cid: String::new(),
                    bytes,
                },
            ));
        }
        let packs = plan(&artifacts);
        assert_eq!(packs.len(), 2);
        assert_eq!((packs[0].files.len(), packs[0].bytes), (2, MAX_BYTES));
        assert_eq!(packs[1].files.len(), MAX_FILES);
        let names = packs[1].files.iter().map(|pair| pair.0).collect::<Vec<_>>();
        assert!(!packs[1].worthwhile(&names[..2].iter().copied().collect()));
        assert!(packs[1].worthwhile(&names[..MAX_FILES / 2].iter().copied().collect()));
        assert!(!packs[0].worthwhile(&BTreeSet::from([packs[0].files[0].0])));
    }

    #[test]
    fn verify_the_complete_frame_before_placing_any_file() {
        let kv = MemoryKv::default();
        let (a, first) = artifact(b"one");
        let (b, last) = artifact(b"two");
        let mut pack = Pack {
            files: vec![(&a, &first), (&b, &last)],
            bytes: 6,
        };
        let key = pack.key("a/b").unwrap();
        let frame = |bytes: &[u8]| zstd::bulk::compress(bytes, 1).unwrap();
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(&a), b"one").unwrap();
        fs::write(dir.path().join(&b), b"bad").unwrap();
        assert!(pack.publish(&kv, "a/b", dir.path()).is_err());
        assert!(!kv.exists(key.as_bytes()).unwrap());
        fs::write(dir.path().join(&b), b"two").unwrap();
        pack.publish(&kv, "a/b", dir.path()).unwrap();
        assert_eq!(pack.fetch(&kv, &key).unwrap(), b"onetwo");
        for bad in [
            frame(b"onetw"),
            frame(b"onetwox"),
            frame(b"onebad"),
            [frame(b"onetwo"), frame(b"")].concat(),
            frame(b"onetwo")[..5].to_vec(),
            vec![0; 1024],
        ] {
            kv.put(key.as_bytes(), bad.into()).unwrap();
            assert!(pack.fetch(&kv, &key).is_none());
        }
        pack.files.swap(0, 1);
        assert_ne!(pack.key("a/b").unwrap(), key);
        // The CIDs alone are not enough if a name claims a different Lake hash.
        pack.files = vec![(&b, &first), (&a, &last)];
        assert!(pack.verify(b"onetwo").is_err());
    }
}
