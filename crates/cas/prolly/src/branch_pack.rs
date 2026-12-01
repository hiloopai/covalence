use covalence_lib_cid::{Bdasl, Cid, Format};
use covalence_lib_data::Bytes;

use crate::{
    Child, CidDict, Error, SlotId,
    compact::{common, read_var, write_var},
};

const VERSION: u8 = 1;
const DICT_MAGIC: &[u8; 4] = b"PCID";
const PACK_MAGIC: &[u8; 4] = b"PBRN";
const MAX_CIDS: usize = 1 << 20;
const MAX_BRANCHES: usize = 1 << 16;
const MAX_CHILDREN: usize = 1024;
const MAX_BYTES: usize = 128 << 20;

/// The dense CID table of a versioned branch pack.
///
/// Version 1 stores DRISL BLAKE3 CIDs as their 32-byte digests, in slot order.
pub struct PackHeader(CidDict);

impl PackHeader {
    /// Build a header, assigning slots in first occurrence order.
    ///
    /// Duplicate CIDs share a slot. The table holds at most 1,048,576 CIDs.
    pub fn new(cids: impl IntoIterator<Item = Cid<Bdasl>>) -> Result<Self, Error> {
        let mut table = Self(CidDict::default());
        for cid in cids {
            table.intern(cid)?;
        }
        Ok(table)
    }

    fn intern(&mut self, cid: Cid<Bdasl>) -> Result<SlotId, Error> {
        if cid.format() != Format::DRISL_BLAKE3 {
            return Err(Error::InvalidCompact);
        }
        if let Some(slot) = self.0.find(cid) {
            return Ok(slot);
        }
        limit(self.0.len() + 1, MAX_CIDS)?;
        self.0.retain(cid)
    }

    /// Borrow the dictionary for CID and slot lookups.
    pub fn dictionary(&self) -> &CidDict {
        &self.0
    }

    /// Encode the version 1 dictionary header.
    pub fn encode_header(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(9 + self.0.len() * 32);
        out.extend_from_slice(DICT_MAGIC);
        out.push(VERSION);
        put_u32(self.0.len(), &mut out);
        for index in 0..self.0.len() {
            out.extend_from_slice(self.0.get(SlotId(index as u32)).unwrap().digest());
        }
        out
    }

    /// Decode one dictionary header and return the unconsumed bytes.
    ///
    /// Rejects unknown formats, truncated tables, duplicate CIDs and oversized tables.
    pub fn decode_header(mut input: &[u8]) -> Result<(Self, &[u8]), Error> {
        version(&mut input, DICT_MAGIC)?;
        let count = get_u32(&mut input)?;
        limit(count, MAX_CIDS)?;
        let entries = take(&mut input, count * 32)?;
        let mut header = Self(CidDict::default());
        for digest in entries.as_chunks::<32>().0 {
            let cid = Cid::new(Format::DRISL_BLAKE3, digest).map_err(|_| Error::InvalidCompact)?;
            if header.0.find(cid).is_some() {
                return Err(Error::InvalidCompact);
            }
            header.0.retain(cid)?;
        }
        Ok((header, input))
    }
}

/// An input branch and its optional base in the same pack.
pub struct PackBranch<'a> {
    /// The children in strictly increasing key order.
    pub children: &'a [Child],
    /// The zero-based index of an earlier branch, when one is available.
    pub parent_or_base: Option<usize>,
}

/// Versioned transport encoding for ordered Prolly branch records.
///
/// Version 1 starts with the four bytes PBRN and a one-byte version, then
/// a dictionary header (PCID, one-byte version, u32 count and digests).
/// A u32 branch count precedes the records. Each record has a u32 base index
/// plus one (zero for no base) and a u32 child count, then operations:
///
/// - Tag 0 writes a prefix length relative to the preceding key (initially
///   empty), a suffix length and its bytes, a positive count and a u32 slot.
/// - Tag 1 copies a run of children from the base at a start index and length.
///
/// Fixed-width integers are little-endian. Operation lengths, child counts
/// in tag 0 and copy indices use unsigned LEB128.
/// Packs have at most 65,536 branches, each with at most 1,024 children.
/// Encoded bytes and expanded child storage each have a 128 MiB limit.
pub struct BranchPack;

impl BranchPack {
    /// Pack one or more branches in order, optionally sharing children with earlier branches.
    pub fn encode(branches: &[PackBranch<'_>]) -> Result<Vec<u8>, Error> {
        limit(branches.len(), MAX_BRANCHES)?;
        if branches.is_empty() {
            return Err(Error::InvalidCompact);
        }
        let mut storage = 0;
        let mut header = PackHeader::new([])?;
        for (i, branch) in branches.iter().enumerate() {
            if branch.parent_or_base.is_some_and(|base| base >= i) {
                return Err(Error::InvalidCompact);
            }
            check_branch(branch.children)?;
            for child in branch.children {
                charge(&mut storage, child.key.len())?;
                header.intern(child.cid)?;
            }
        }
        let mut out = PACK_MAGIC.to_vec();
        out.push(VERSION);
        out.extend_from_slice(&header.encode_header());
        put_u32(branches.len(), &mut out);
        for branch in branches {
            let base = branch.parent_or_base.map(|i| branches[i].children);
            put_u32(branch.parent_or_base.map_or(0, |i| i + 1), &mut out);
            put_u32(branch.children.len(), &mut out);
            encode_branch(branch.children, base.unwrap_or(&[]), &header.0, &mut out)?;
        }
        limit(out.len(), MAX_BYTES)?;
        Ok(out)
    }

    /// Unpack branches in record order and validate all references and lengths.
    ///
    /// For branches packed from Lexicon records, the returned children
    /// reconstruct the same records. As in compact branches, counts may span
    /// the full u64 range. Lexicon encoding accepts counts that fit in i64.
    pub fn decode(mut input: &[u8]) -> Result<Vec<Vec<Child>>, Error> {
        limit(input.len(), MAX_BYTES)?;
        version(&mut input, PACK_MAGIC)?;
        let (header, mut input) = PackHeader::decode_header(input)?;
        let count = get_u32(&mut input)?;
        limit(count, MAX_BRANCHES)?;
        if count == 0 || count > input.len() / 8 {
            return Err(Error::InvalidCompact);
        }
        let mut branches: Vec<Vec<Child>> = Vec::with_capacity(count);
        let mut storage = 0;
        for _ in 0..count {
            let base = match get_u32(&mut input)? {
                0 => &[][..],
                n => branches.get(n - 1).ok_or(Error::InvalidCompact)?.as_slice(),
            };
            let len = get_u32(&mut input)?;
            limit(len, MAX_CHILDREN)?;
            let branch = decode_branch(&mut input, base, &header.0, len, &mut storage)?;
            check_branch(&branch)?;
            branches.push(branch);
        }
        if !input.is_empty() {
            return Err(Error::InvalidCompact);
        }
        Ok(branches)
    }
}

fn encode_branch(
    children: &[Child],
    base: &[Child],
    dict: &CidDict,
    out: &mut Vec<u8>,
) -> Result<(), Error> {
    let mut i = 0;
    while i < children.len() {
        let child = &children[i];
        let copy = base
            .binary_search_by(|entry| entry.key.cmp(&child.key))
            .ok()
            .map(|start| {
                (
                    start,
                    children[i..]
                        .iter()
                        .zip(&base[start..])
                        .take_while(|(a, b)| a.key == b.key && a.cid == b.cid && a.count == b.count)
                        .count(),
                )
            })
            .filter(|&(_, len)| len > 0);
        if let Some((start, len)) = copy {
            out.push(1);
            write_var(start as u64, out);
            write_var(len as u64, out);
            i += len;
        } else {
            let shared = i
                .checked_sub(1)
                .map_or(0, |prev| common(&children[prev].key, &child.key));
            let suffix = &child.key[shared..];
            out.push(0);
            write_var(shared as u64, out);
            write_var(suffix.len() as u64, out);
            out.extend_from_slice(suffix);
            write_var(child.count, out);
            out.extend_from_slice(&dict.find(child.cid).unwrap().0.to_le_bytes());
            i += 1;
        }
        limit(out.len(), MAX_BYTES)?;
    }
    Ok(())
}

fn decode_branch(
    input: &mut &[u8],
    base: &[Child],
    dict: &CidDict,
    len: usize,
    storage: &mut usize,
) -> Result<Vec<Child>, Error> {
    let mut children: Vec<Child> = Vec::new();
    while children.len() < len {
        match take(input, 1)?[0] {
            0 => {
                let previous = children.last().map_or(&[][..], |child| child.key.as_ref());
                let shared = get_var_size(input)?;
                let prefix = previous.get(..shared).ok_or(Error::InvalidCompact)?;
                let suffix_len = get_var_size(input)?;
                let suffix = take(input, suffix_len)?;
                let count = read_var(input).ok_or(Error::InvalidCompact)?;
                let cid = dict
                    .get(SlotId(get_u32(input)? as u32))
                    .ok_or(Error::InvalidCompact)?;
                let key_len = shared.checked_add(suffix_len).ok_or(Error::CompactLimit)?;
                charge(storage, key_len)?;
                let mut key = Vec::with_capacity(key_len);
                key.extend_from_slice(prefix);
                key.extend_from_slice(suffix);
                children.push(Child {
                    key: key.into(),
                    count,
                    cid,
                });
            }
            1 => {
                let start = get_var_size(input)?;
                let count = get_var_size(input)?;
                if count == 0 || count > len - children.len() {
                    return Err(Error::InvalidCompact);
                }
                let run = base
                    .get(start..start.saturating_add(count))
                    .ok_or(Error::InvalidCompact)?;
                for child in run {
                    charge(storage, child.key.len())?;
                }
                children.extend_from_slice(run);
            }
            _ => return Err(Error::InvalidCompact),
        }
    }
    Ok(children)
}

fn check_branch(children: &[Child<Bytes>]) -> Result<(), Error> {
    limit(children.len(), MAX_CHILDREN)?;
    if children.is_empty() || !children.is_sorted_by(|a, b| a.key < b.key) {
        return Err(Error::InvalidCompact);
    }
    children.iter().try_fold(0u64, |total, child| {
        if child.count == 0 {
            return Err(Error::InvalidCompact);
        }
        total.checked_add(child.count).ok_or(Error::InvalidCompact)
    })?;
    Ok(())
}

fn charge(storage: &mut usize, key_len: usize) -> Result<(), Error> {
    *storage = storage
        .saturating_add(key_len)
        .saturating_add(size_of::<Child>());
    limit(*storage, MAX_BYTES)
}

fn limit(len: usize, max: usize) -> Result<(), Error> {
    if len > max {
        Err(Error::CompactLimit)
    } else {
        Ok(())
    }
}

fn version(input: &mut &[u8], magic: &[u8; 4]) -> Result<(), Error> {
    if take(input, 4)? != magic || take(input, 1)? != [VERSION] {
        return Err(Error::InvalidCompact);
    }
    Ok(())
}

fn take<'a>(input: &mut &'a [u8], n: usize) -> Result<&'a [u8], Error> {
    let (bytes, rest) = input.split_at_checked(n).ok_or(Error::InvalidCompact)?;
    *input = rest;
    Ok(bytes)
}

fn put_u32(n: usize, out: &mut Vec<u8>) {
    out.extend_from_slice(&(n as u32).to_le_bytes());
}

fn get_u32(input: &mut &[u8]) -> Result<usize, Error> {
    Ok(u32::from_le_bytes(take(input, 4)?.try_into().unwrap()) as usize)
}

fn get_var_size(input: &mut &[u8]) -> Result<usize, Error> {
    usize::try_from(read_var(input).ok_or(Error::InvalidCompact)?).map_err(|_| Error::CompactLimit)
}
