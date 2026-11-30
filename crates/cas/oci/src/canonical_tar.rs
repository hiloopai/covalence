use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, Write as _},
    sync::Arc,
};

use covalence_cas_trait::Cas;
use covalence_cas_vfs::{Entry, Path, file};
use covalence_lib_data::Bytes;
use tar::{EntryType, Header};

use crate::{
    Error, Metadata, Projection, Rootfs,
    layer::{Node, archive, path, symlink, timestamp},
    recipe::{file_node, pax_time},
    rootfs::PORTABLE,
};

const BLOCK: usize = 512;
const NAME: usize = 100;
const OWNER_MAX: u32 = 0o7777777;
const SIZE_MAX: u64 = 0o77777777777;

/// Encode one x1 filesystem as a canonical POSIX PAX tar.
///
/// Member paths are ordered by their raw slash-separated bytes. A hardlink
/// points to the first member of its group in that order. Times later than
/// the epoch ceiling are clamped to the ceiling. The x1 root is implicit.
pub fn encode_canonical_tar(rootfs: &Rootfs, source_date_epoch: u64) -> Result<Vec<u8>, Error> {
    let mut bytes = Vec::new();
    write_canonical_tar(rootfs, source_date_epoch, &mut bytes)?;
    Ok(bytes)
}

/// Write the canonical tar to a sink, reading file content a chunk at a time.
pub fn write_canonical_tar(
    rootfs: &Rootfs,
    source_date_epoch: u64,
    mut sink: impl io::Write,
) -> Result<(), Error> {
    if rootfs.metadata(&Path::root())? != Some(Metadata::implicit(0o755)) {
        return Err(Error::Record);
    }
    let mut entries = rootfs
        .tree()
        .walk()?
        .map(|item| {
            let (path, entry) = item?;
            Ok((path.to_slash(), path, entry))
        })
        .collect::<Result<Vec<_>, Error>>()?;
    entries.sort_unstable_by(|(a, ..), (b, ..)| a.cmp(b));
    let mut groups = BTreeMap::new();
    for (name, path, entry) in entries {
        let mut attrs = rootfs.metadata(&path)?.ok_or(Error::Record)?;
        if let Ok(ceiling) = i64::try_from(source_date_epoch)
            && (attrs.mtime_seconds, attrs.mtime_nanos) > (ceiling, 0)
        {
            (attrs.mtime_seconds, attrs.mtime_nanos) = (ceiling, 0);
        }
        let (kind, link, content) = match entry {
            Entry::Directory { .. } if attrs.hardlink.is_none() => {
                (EntryType::Directory, None, None)
            }
            Entry::Symlink { target } if attrs.hardlink.is_none() => {
                (EntryType::Symlink, Some(target.to_vec()), None)
            }
            Entry::File { content, .. } => {
                let first = attrs.hardlink.as_ref().and_then(|group| {
                    use std::collections::btree_map::Entry;
                    match groups.entry(group.clone()) {
                        Entry::Vacant(slot) => {
                            slot.insert(name.clone());
                            None
                        }
                        Entry::Occupied(slot) => Some(slot.get().clone()),
                    }
                });
                if let Some(first) = first {
                    (EntryType::Link, Some(first), None)
                } else {
                    (EntryType::Regular, None, Some(content))
                }
            }
            _ => return Err(Error::Record),
        };
        let size = content.map_or(0, |content| content.size);
        write_headers(&mut sink, &name, kind, &attrs, link.as_deref(), size)?;
        if let Some(content) = content {
            let mut offset = 0;
            while offset < size {
                let bytes = file::read(
                    &**rootfs.tree().cas(),
                    PORTABLE,
                    content,
                    offset,
                    PORTABLE.chunk_size(),
                )?;
                if bytes.is_empty() {
                    return Err(Error::Record);
                }
                sink.write_all(&bytes)?;
                offset += bytes.len() as u64;
            }
        }
        padding(&mut sink, size)?;
    }
    sink.write_all(&[0; 2 * BLOCK])?;
    Ok(())
}

fn padding(sink: &mut impl io::Write, size: u64) -> io::Result<()> {
    let rest = (size % BLOCK as u64) as usize;
    sink.write_all(&[0; BLOCK][..(BLOCK - rest) % BLOCK])
}

fn header(kind: EntryType) -> Result<Header, Error> {
    let mut header = Header::new_ustar();
    header.set_entry_type(kind);
    header.set_device_major(0)?;
    header.set_device_minor(0)?;
    Ok(header)
}

fn write_headers(
    sink: &mut impl io::Write,
    path: &[u8],
    kind: EntryType,
    attrs: &Metadata,
    link: Option<&[u8]>,
    size: u64,
) -> Result<(), Error> {
    let mut member = header(kind)?;
    let mut pax = BTreeMap::<Vec<u8>, Vec<u8>>::new();
    let mut binary = false;
    let mut name_field = |key: &[u8], field: &mut [u8], value: &[u8], fallback: &[u8]| {
        let is_binary = std::str::from_utf8(value).is_err();
        binary |= is_binary;
        let name = if value.len() > NAME || is_binary {
            pax.insert(key.to_vec(), value.to_vec());
            fallback
        } else {
            value
        };
        field[..name.len()].copy_from_slice(name);
    };
    name_field(b"path", &mut member.as_old_mut().name, path, b"PaxEntry");
    if let Some(link) = link {
        name_field(
            b"linkpath",
            &mut member.as_old_mut().linkname,
            link,
            b"PaxLink",
        );
    }
    if binary {
        pax.insert(b"hdrcharset".to_vec(), b"BINARY".to_vec());
    }
    for (key, value) in [(b"uid", attrs.uid), (b"gid", attrs.gid)] {
        if value > OWNER_MAX {
            pax.insert(key.to_vec(), value.to_string().into_bytes());
        }
    }
    member.set_uid(if attrs.uid <= OWNER_MAX {
        attrs.uid.into()
    } else {
        0
    });
    member.set_gid(if attrs.gid <= OWNER_MAX {
        attrs.gid.into()
    } else {
        0
    });
    let mtime = u64::try_from(attrs.mtime_seconds)
        .ok()
        .filter(|&secs| secs <= SIZE_MAX);
    if mtime.is_none() || attrs.mtime_nanos != 0 {
        pax.insert(b"mtime".to_vec(), pax_time(attrs).into_bytes());
    }
    member.set_mtime(mtime.unwrap_or(0));
    member.set_mode(attrs.mode.into());
    if size > SIZE_MAX {
        pax.insert(b"size".to_vec(), size.to_string().into_bytes());
    }
    member.set_size(if size <= SIZE_MAX { size } else { 0 });
    for (key, value) in &attrs.xattrs {
        if key.contains(&b'=') || key.contains(&b'\n') || std::str::from_utf8(key).is_err() {
            return Err(archive("xattr name cannot be written as a PAX key"));
        }
        pax.insert([&b"SCHILY.xattr."[..], key].concat(), value.to_vec());
    }
    if !pax.is_empty() {
        let mut extension = header(EntryType::XHeader)?;
        let name = b"PaxHeaders/entry";
        extension.as_old_mut().name[..name.len()].copy_from_slice(name);
        extension.set_mode(0o644);
        extension.set_uid(0);
        extension.set_gid(0);
        extension.set_mtime(0);
        let mut records = Vec::new();
        for (key, value) in pax {
            let body = 3 + key.len() + value.len();
            let mut len = body + 1;
            while body + len.ilog10() as usize + 1 != len {
                len = body + len.ilog10() as usize + 1;
            }
            write!(records, "{len} ")?;
            records.extend_from_slice(&key);
            records.push(b'=');
            records.extend_from_slice(&value);
            records.push(b'\n');
        }
        extension.set_size(records.len() as u64);
        extension.set_cksum();
        sink.write_all(extension.as_bytes())?;
        sink.write_all(&records)?;
        padding(sink, records.len() as u64)?;
    }
    member.set_cksum();
    sink.write_all(member.as_bytes())?;
    Ok(())
}

/// Parse an x1 canonical tar and store its normalized filesystem.
///
/// Checks the exact encoding, including order, metadata, hardlinks and the
/// two-block trailer. An invalid archive can leave unreferenced CAS blocks.
pub fn parse_canonical_tar(
    cas: Arc<dyn Cas>,
    bytes: &[u8],
    source_date_epoch: u64,
) -> Result<Rootfs, Error> {
    let mut projection = Projection::new(cas.clone());
    let mut input = bytes;
    let mut pax: Pax<'_> = BTreeMap::new();
    let mut paths = BTreeSet::new();
    loop {
        if input.len() == 2 * BLOCK && input.iter().all(|&byte| byte == 0) {
            if !pax.is_empty() {
                return Err(archive("PAX header has no member"));
            }
            break;
        }
        let (raw, rest) = input
            .split_at_checked(BLOCK)
            .ok_or_else(|| archive("missing canonical tar trailer"))?;
        let header = Header::from_byte_slice(raw);
        if header.as_ustar().is_none() {
            return Err(archive("canonical tar requires USTAR headers"));
        }
        let kind = header.entry_type();
        let size = match pax.get(b"size".as_slice()) {
            Some(value) => number(value)?,
            None => header.entry_size()?,
        };
        let size = usize::try_from(size).map_err(|_| archive("canonical tar member too large"))?;
        let (data, _) = rest
            .split_at_checked(size)
            .ok_or_else(|| archive("truncated canonical tar member"))?;
        let padded = size
            .checked_next_multiple_of(BLOCK)
            .ok_or_else(|| archive("canonical tar member too large"))?;
        input = rest
            .get(padded..)
            .ok_or_else(|| archive("truncated canonical tar padding"))?;
        if kind.is_pax_local_extensions() {
            if !pax.is_empty() {
                return Err(archive("consecutive PAX headers"));
            }
            pax = pax_records(data)?;
            continue;
        }
        let name = header.path_bytes();
        let name = path(pax.get(b"path".as_slice()).copied().unwrap_or(&name))?;
        if name.is_root() || !paths.insert(name.clone()) {
            return Err(archive("invalid or duplicated canonical tar path"));
        }
        let mut attrs = attributes(header, &pax)?;
        let link = header.link_name_bytes();
        let link = pax.get(b"linkpath".as_slice()).copied().or(link.as_deref());
        if !kind.is_file() && !data.is_empty() {
            return Err(archive("canonical tar non-file member carries data"));
        }
        let node = if kind.is_file() {
            file_node(&*cas, data, attrs)?
        } else if kind.is_dir() {
            Node::Directory(attrs)
        } else if kind.is_symlink() {
            attrs = crate::layer::symlink_metadata(attrs);
            symlink(
                link.ok_or_else(|| archive("missing symlink target"))?,
                attrs,
            )?
        } else if kind.is_hard_link() {
            let target = path(link.ok_or_else(|| archive("missing hardlink target"))?)?;
            projection.hardlink(&name, &target, attrs)?
        } else {
            return Err(archive("unsupported canonical tar member type"));
        };
        projection.ensure_parents(&name)?;
        projection.put(name, node);
        pax.clear();
    }
    let root = projection.finish()?;
    // Byte comparison enforces the one representation, including checksums,
    // PAX key order, padding and the spelling of numeric fields.
    let mut expected = bytes;
    write_canonical_tar(&root, source_date_epoch, MatchBytes(&mut expected))?;
    if !expected.is_empty() {
        return Err(archive("tar bytes are not canonical"));
    }
    Ok(root)
}

struct MatchBytes<'a, 'b>(&'a mut &'b [u8]);

impl io::Write for MatchBytes<'_, '_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        *self.0 = self.0.strip_prefix(bytes).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "tar bytes are not canonical")
        })?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

type Pax<'a> = BTreeMap<&'a [u8], &'a [u8]>;

fn pax_records(mut data: &[u8]) -> Result<Pax<'_>, Error> {
    let mut records = BTreeMap::new();
    let invalid = || archive("invalid canonical PAX record");
    while !data.is_empty() {
        let start = data
            .iter()
            .position(|&byte| byte == b' ')
            .ok_or_else(invalid)?;
        let len: usize = number(&data[..start])?;
        let (record, remaining) = data.split_at_checked(len).ok_or_else(invalid)?;
        let record = record
            .get(start + 1..)
            .and_then(|body| body.strip_suffix(b"\n"))
            .ok_or_else(invalid)?;
        let split = record
            .iter()
            .position(|&byte| byte == b'=')
            .ok_or_else(invalid)?;
        if records
            .insert(&record[..split], &record[split + 1..])
            .is_some()
        {
            return Err(invalid());
        }
        data = remaining;
    }
    Ok(records)
}

fn number<T: std::str::FromStr>(bytes: &[u8]) -> Result<T, Error> {
    std::str::from_utf8(bytes)
        .ok()
        .and_then(|value| value.parse().ok())
        .ok_or_else(|| archive("invalid canonical tar number"))
}

fn attributes(header: &Header, pax: &Pax<'_>) -> Result<Metadata, Error> {
    let owner = |key: &[u8], value: u64| {
        let value = match pax.get(key) {
            Some(value) => number(value)?,
            None => {
                u32::try_from(value).map_err(|_| archive("canonical tar owner ID out of range"))?
            }
        };
        if value == u32::MAX {
            return Err(archive("reserved owner ID"));
        }
        Ok(value)
    };
    let mut attrs = Metadata::implicit((header.mode()? & 0o7777) as u16);
    attrs.uid = owner(b"uid", header.uid()?)?;
    attrs.gid = owner(b"gid", header.gid()?)?;
    (attrs.mtime_seconds, attrs.mtime_nanos) = match pax.get(b"mtime".as_slice()) {
        Some(value) => timestamp(value)?,
        None => (
            i64::try_from(header.mtime()?)
                .map_err(|_| archive("canonical tar mtime out of range"))?,
            0,
        ),
    };
    for (&key, &value) in pax {
        if let Some(name) = key.strip_prefix(b"SCHILY.xattr.") {
            if !name.starts_with(b"user.")
                || !(6..=255).contains(&name.len())
                || name.contains(&0)
                || value.len() > 65536
            {
                return Err(archive("invalid x1 PAX xattr"));
            }
            attrs
                .xattrs
                .insert(Bytes::copy_from_slice(name), Bytes::copy_from_slice(value));
        } else if !matches!(
            key,
            b"path" | b"linkpath" | b"uid" | b"gid" | b"mtime" | b"size" | b"hdrcharset"
        ) {
            return Err(archive("unknown canonical PAX key"));
        }
    }
    Ok(attrs)
}
