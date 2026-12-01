use std::{collections::HashMap, mem::size_of};

use covalence_lib_cid::{Bdasl, Cid};
use covalence_lib_data::Bytes;

use crate::{Child, Error};

const RESTART: usize = 16;
const WIDE: u32 = u32::MAX;

/// A four-byte index local to a CID dictionary.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[repr(transparent)]
pub struct SlotId(
    /// The dictionary index.
    pub u32,
);

const _: () = assert!(size_of::<SlotId>() == 4);

struct Slot {
    cid: Cid<Bdasl>,
    refs: usize,
}

/// A dictionary that shares CID slots across branches.
///
/// A freed index can be reused once its last reference is released.
#[derive(Default)]
pub struct CidDict {
    index: HashMap<Cid<Bdasl>, SlotId>,
    slots: Vec<Option<Slot>>,
    free: Vec<SlotId>,
}

impl CidDict {
    /// Return the number of live CIDs.
    pub fn len(&self) -> usize {
        self.index.len()
    }

    /// Return whether the dictionary has any live CIDs.
    pub fn is_empty(&self) -> bool {
        self.index.is_empty()
    }

    /// Find the live slot for a CID.
    pub fn find(&self, cid: Cid<Bdasl>) -> Option<SlotId> {
        self.index.get(&cid).copied()
    }

    /// Resolve a live slot.
    pub fn get(&self, slot: SlotId) -> Option<Cid<Bdasl>> {
        Some(self.slots.get(slot.0 as usize)?.as_ref()?.cid)
    }

    pub(crate) fn retain(&mut self, cid: Cid<Bdasl>) -> Result<SlotId, Error> {
        if let Some(slot) = self.find(cid) {
            let entry = self.slots[slot.0 as usize].as_mut().unwrap();
            entry.refs = entry.refs.checked_add(1).ok_or(Error::CompactLimit)?;
            return Ok(slot);
        }
        let entry = Slot { cid, refs: 1 };
        let slot = if let Some(slot) = self.free.pop() {
            self.slots[slot.0 as usize] = Some(entry);
            slot
        } else {
            let index = narrow(self.slots.len())?;
            self.slots.push(Some(entry));
            SlotId(index)
        };
        self.index.insert(cid, slot);
        Ok(slot)
    }

    fn release(&mut self, slot: SlotId) {
        let entry = &mut self.slots[slot.0 as usize];
        let live = entry.as_mut().expect("retained slot");
        live.refs -= 1;
        if live.refs == 0 {
            self.index.remove(&live.cid);
            *entry = None;
            self.free.push(slot);
        }
    }
}

struct Entry {
    slot: SlotId,
    count: u32,
}

const HEX: &[u8; 16] = b"0123456789abcdef";

#[derive(Clone, Copy, Default)]
struct Fragment<'a> {
    bytes: &'a [u8],
    len: usize,
    hex: bool,
}

impl Fragment<'_> {
    fn bytes(self) -> impl Iterator<Item = u8> {
        (0..self.len).map(move |i| {
            if self.hex {
                let byte = self.bytes[i / 2];
                let nibble = if i % 2 == 0 { byte >> 4 } else { byte & 15 };
                HEX[nibble as usize]
            } else {
                self.bytes[i]
            }
        })
    }
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

/// A decoded branch with dictionary slots and front-coded boundary keys.
///
/// Keys share a branch prefix. Every 16th key starts a restart group.
/// Other keys store a prefix length shared with the preceding key and a suffix.
/// Hexadecimal suffixes can store two lowercase digits per byte.
pub struct CompactBranch {
    entries: Vec<Entry>,
    wide_counts: Vec<(u32, u64)>,
    keys: Vec<u8>,
    restarts: Vec<u32>,
    prefix: u32,
    total: u64,
}

impl CompactBranch {
    /// Compact an ordered, nonempty branch and retain its dictionary slots.
    ///
    /// Counts must be positive and their sum must fit in a u64.
    /// Use the same dictionary for slot lookup and reclamation.
    pub fn from_children<K: AsRef<[u8]>>(
        children: &[Child<K>],
        dict: &mut CidDict,
    ) -> Result<Self, Error> {
        narrow(children.len())?;
        let (first, last) = children
            .first()
            .zip(children.last())
            .ok_or(Error::InvalidCompact)?;
        let first = first.key.as_ref();
        let prefix = common(first, last.key.as_ref());
        let mut branch = Self {
            entries: Vec::with_capacity(children.len()),
            wide_counts: Vec::new(),
            keys: first[..prefix].to_vec(),
            restarts: Vec::with_capacity(children.len().div_ceil(RESTART)),
            prefix: narrow(prefix)?,
            total: 0,
        };
        if let Err(error) = branch.fill(children, dict) {
            branch.release(dict);
            return Err(error);
        }
        branch.keys.shrink_to_fit();
        branch.wide_counts.shrink_to_fit();
        Ok(branch)
    }

    fn fill<K: AsRef<[u8]>>(
        &mut self,
        children: &[Child<K>],
        dict: &mut CidDict,
    ) -> Result<(), Error> {
        let mut previous: Option<&[u8]> = None;
        let prefix = self.prefix as usize;
        for (i, child) in children.iter().enumerate() {
            let key = child.key.as_ref();
            if child.count == 0
                || previous.is_some_and(|prev| prev >= key)
                || !key.starts_with(&self.keys[..prefix])
            {
                return Err(Error::InvalidCompact);
            }
            self.total = self
                .total
                .checked_add(child.count)
                .ok_or(Error::InvalidCompact)?;
            let key = &key[prefix..];
            let shared = if i % RESTART == 0 {
                self.restarts.push(narrow(self.keys.len())?);
                0
            } else {
                common(&previous.unwrap()[prefix..], key)
            };
            write_var(u64::from(narrow(shared)?), &mut self.keys);
            let suffix = &key[shared..];
            let hex = suffix.len() >= 8 && suffix.iter().all(|&byte| hex_nibble(byte).is_some());
            let tagged_len = u64::from(narrow(suffix.len())?) * 2 + u64::from(hex);
            write_var(tagged_len, &mut self.keys);
            if hex {
                for pair in suffix.chunks(2) {
                    let high = hex_nibble(pair[0]).unwrap();
                    let low = pair.get(1).and_then(|&byte| hex_nibble(byte)).unwrap_or(0);
                    self.keys.push(high << 4 | low);
                }
            } else {
                self.keys.extend_from_slice(suffix);
            }
            let count = u32::try_from(child.count).unwrap_or(WIDE);
            if count == WIDE {
                self.wide_counts.push((narrow(i)?, child.count));
            }
            self.entries.push(Entry {
                slot: dict.retain(child.cid)?,
                count,
            });
            previous = Some(child.key.as_ref());
        }
        Ok(())
    }

    /// Return the number of children.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Return whether there are no children.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Return the slot at the given index, or panic if it is out of bounds.
    pub fn slot(&self, i: usize) -> SlotId {
        self.entries[i].slot
    }

    /// Return the count at the given index, or panic if it is out of bounds.
    pub fn count(&self, i: usize) -> u64 {
        match self.entries[i].count {
            WIDE => {
                let pos = self
                    .wide_counts
                    .binary_search_by_key(&(i as u32), |&(index, _)| index)
                    .unwrap();
                self.wide_counts[pos].1
            }
            count => u64::from(count),
        }
    }

    /// Return the sum of all child counts.
    pub fn total_count(&self) -> u64 {
        self.total
    }

    // Each record contributes at most one fragment. Truncation of a previous
    // key can shorten or remove its fragments without copying their bytes.
    fn fragments(&self, i: usize) -> [Fragment<'_>; RESTART + 1] {
        assert!(i < self.len());
        let mut fragments = [Fragment::default(); RESTART + 1];
        let prefix = self.prefix as usize;
        fragments[0] = Fragment {
            bytes: &self.keys[..prefix],
            len: prefix,
            hex: false,
        };
        let mut used = 1;
        let mut input = &self.keys[self.restarts[i / RESTART] as usize..];
        for _ in 0..=i % RESTART {
            let mut shared = read_var(&mut input).unwrap() as usize;
            let tag = read_var(&mut input).unwrap();
            let len = (tag >> 1) as usize;
            let hex = tag & 1 != 0;
            let mut keep = 1;
            while keep < used && shared > 0 {
                let fragment = &mut fragments[keep];
                let take = shared.min(fragment.len);
                fragment.len = take;
                shared -= take;
                keep += 1;
            }
            let (bytes, rest) = input.split_at(if hex { len.div_ceil(2) } else { len });
            fragments[keep] = Fragment { bytes, len, hex };
            input = rest;
            fragments[keep + 1..used.max(keep + 1)].fill(Fragment::default());
            used = keep + 1;
        }
        fragments
    }

    /// Replace the output buffer with the indexed key, or panic if out of bounds.
    pub fn key_into(&self, i: usize, out: &mut Vec<u8>) {
        out.clear();
        for fragment in self.fragments(i) {
            if fragment.hex {
                out.extend(fragment.bytes());
            } else {
                out.extend_from_slice(&fragment.bytes[..fragment.len]);
            }
        }
    }

    /// Find the rightmost child whose key is at or before the search key.
    ///
    /// Returns None before the first key. This search allocates nothing.
    pub fn child_for(&self, key: &[u8]) -> Option<usize> {
        let (mut low, mut high) = (0, self.len());
        while low < high {
            let mid = low + (high - low) / 2;
            if self
                .fragments(mid)
                .into_iter()
                .flat_map(Fragment::bytes)
                .le(key.iter().copied())
            {
                low = mid + 1;
            } else {
                high = mid;
            }
        }
        low.checked_sub(1)
    }

    /// Reconstruct the children using the dictionary that supplied their slots.
    ///
    /// Fails if a slot is absent.
    pub fn to_children(&self, dict: &CidDict) -> Result<Vec<Child>, Error> {
        let mut key = Vec::new();
        (0..self.len())
            .map(|i| {
                self.key_into(i, &mut key);
                Ok(Child {
                    key: Bytes::copy_from_slice(&key),
                    count: self.count(i),
                    cid: dict.get(self.slot(i)).ok_or(Error::InvalidCompact)?,
                })
            })
            .collect()
    }

    /// Consume the branch and release its references in its original dictionary.
    ///
    /// Panics if a referenced slot is absent. Supply the same dictionary
    /// passed to the constructor.
    pub fn release(self, dict: &mut CidDict) {
        self.release_slots(dict);
    }

    pub(crate) fn release_slots(&self, dict: &mut CidDict) {
        for entry in &self.entries {
            dict.release(entry.slot);
        }
    }

    /// Return branch storage in bytes, including allocated buffer capacity.
    ///
    /// The dictionary is shared and accounted for separately.
    pub fn memory_bytes(&self) -> usize {
        size_of::<Self>()
            + self.entries.capacity() * size_of::<Entry>()
            + self.wide_counts.capacity() * size_of::<(u32, u64)>()
            + self.keys.capacity()
            + self.restarts.capacity() * size_of::<u32>()
    }

    /// Return occupied bytes in the branch buffers, excluding spare capacity.
    pub fn payload_bytes(&self) -> usize {
        self.entries.len() * size_of::<Entry>()
            + self.wide_counts.len() * size_of::<(u32, u64)>()
            + self.keys.len()
            + self.restarts.len() * size_of::<u32>()
    }
}

/// Estimate storage for a tightly sized decoded branch with independently owned keys.
///
/// Includes the vector, child records and occupied key bytes. Allocator overhead
/// and any spare capacity or sharing in the keys are excluded.
pub fn baseline_branch_memory_bytes(children: &[Child]) -> usize {
    size_of::<Vec<Child>>()
        + size_of_val(children)
        + children.iter().map(|child| child.key.len()).sum::<usize>()
}

pub(crate) fn common(a: &[u8], b: &[u8]) -> usize {
    a.iter().zip(b).take_while(|(a, b)| a == b).count()
}

pub(crate) fn narrow(value: usize) -> Result<u32, Error> {
    u32::try_from(value).map_err(|_| Error::CompactLimit)
}

pub(crate) fn write_var(mut value: u64, out: &mut Vec<u8>) {
    while value >= 128 {
        out.push(value as u8 | 128);
        value >>= 7;
    }
    out.push(value as u8);
}

pub(crate) fn read_var(input: &mut &[u8]) -> Option<u64> {
    let mut value = 0;
    for shift in (0..64).step_by(7) {
        let (byte, rest) = input.split_first()?;
        *input = rest;
        let bits = byte & 127;
        if shift == 63 && bits > 1 {
            return None;
        }
        value |= u64::from(bits) << shift;
        if byte & 128 == 0 {
            return (shift == 0 || bits != 0).then_some(value);
        }
    }
    None
}
