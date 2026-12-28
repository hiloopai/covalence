use std::{collections::BTreeSet, iter};

use covalence_lib_serde::{
    Deserialize, Serialize,
    serde::{Deserializer, Serializer, de::Error as _},
};

/// The numbers of a segment's deleted documents.
///
/// A document's number is its place in the segment, from zero. The encoding is
/// a byte string of [LEB128](https://en.wikipedia.org/wiki/LEB128) integers: the
/// first number, then for each later number how many it skips.
///
/// ```
/// use covalence_cas_search::Deleted;
///
/// let deleted: Deleted = [3, 4, 300].into_iter().collect();
/// assert_eq!(deleted.encode(), [3, 0, 0xa7, 0x02]);
/// assert_eq!(Deleted::decode(&deleted.encode()), Some(deleted));
/// ```
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Deleted(BTreeSet<u32>);

impl Deleted {
    /// Whether nothing is deleted.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// How many documents are deleted.
    pub fn len(&self) -> u32 {
        self.0.len() as u32
    }

    /// Whether this document is deleted.
    pub fn contains(&self, number: u32) -> bool {
        self.0.contains(&number)
    }

    /// The deleted numbers, in order.
    pub fn iter(&self) -> impl Iterator<Item = u32> + '_ {
        self.0.iter().copied()
    }

    /// Whether everything deleted here is also deleted there.
    pub fn is_subset(&self, other: &Self) -> bool {
        self.0.is_subset(&other.0)
    }

    /// How many documents before this one are not deleted.
    pub(crate) fn rank(&self, number: u32) -> u32 {
        number - self.0.range(..number).count() as u32
    }

    pub(crate) fn last(&self) -> Option<u32> {
        self.0.last().copied()
    }

    /// The bytes that a manifest holds.
    pub fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(self.0.len());
        let mut next = 0;
        for number in self.iter() {
            let mut skip = number - next;
            while skip >= 0x80 {
                bytes.push(skip as u8 | 0x80);
                skip >>= 7;
            }
            bytes.push(skip as u8);
            next = number.saturating_add(1);
        }
        bytes
    }

    /// Read [`Deleted::encode`], or return `None` for any other bytes.
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let mut rest = bytes.iter();
        let mut next = 0u64;
        let numbers = iter::from_fn(|| {
            rest.as_slice().first()?;
            let mut skip = 0u64;
            for shift in (0..35).step_by(7) {
                let byte = rest.next()?;
                skip |= u64::from(byte & 0x7f) << shift;
                if byte & 0x80 == 0 {
                    break;
                }
            }
            let number = u32::try_from(next + skip).ok()?;
            next = u64::from(number) + 1;
            Some(number)
        });
        let deleted: Self = numbers.collect();
        (deleted.encode() == bytes).then_some(deleted)
    }
}

impl FromIterator<u32> for Deleted {
    fn from_iter<I: IntoIterator<Item = u32>>(numbers: I) -> Self {
        Self(numbers.into_iter().collect())
    }
}

impl Extend<u32> for Deleted {
    fn extend<I: IntoIterator<Item = u32>>(&mut self, numbers: I) {
        self.0.extend(numbers);
    }
}

impl Serialize for Deleted {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_bytes(&self.encode())
    }
}

impl<'de> Deserialize<'de> for Deleted {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let bytes = serde_bytes::ByteBuf::deserialize(deserializer)?;
        Self::decode(&bytes).ok_or_else(|| D::Error::custom("invalid deleted numbers"))
    }
}
