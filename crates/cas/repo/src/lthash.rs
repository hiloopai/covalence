use std::fmt;

use covalence_lib_error::snafu::Snafu;
use covalence_lib_serde::{
    Deserialize, Serialize,
    serde::{Deserializer, Serializer, de::Error as _},
};
use sha2::{Digest, Sha256};

const LANES: usize = LtHash::STATE_BYTES / 2;

/// A digest of a set that can add or remove one element without the others.
///
/// This is the set hash of AT Protocol permissioned data (`LtHash` in
/// `@atproto/space`), and has the same states and digests:
///
/// - The state is 1024 little-endian 16-bit lanes. An element's UTF-8 text
///   becomes 2048 bytes of [BLAKE3](https://github.com/BLAKE3-team/BLAKE3-specs)
///   extended output, which are added to or subtracted from the lanes.
/// - The digest is the SHA-256 of the state.
/// - The order of changes does not matter. Adding an element twice differs from
///   adding it once, and removing one that was never added is not detected, so
///   the caller must know what the set holds.
///
/// ```
/// use covalence_cas_repo::LtHash;
/// let mut set = LtHash::default();
/// set.add("one");
/// set.add("two");
/// set.remove("one");
/// let mut two = LtHash::default();
/// two.add("two");
/// assert_eq!(set.digest(), two.digest());
/// assert_eq!(LtHash::from_state(&set.state())?, two);
/// # Ok::<(), covalence_cas_repo::InvalidState>(())
/// ```
#[derive(Clone, PartialEq, Eq)]
pub struct LtHash(Box<[u16; LANES]>);

/// The bytes are not the 2048 of an [`LtHash`] state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[snafu(display("an LtHash state has {} bytes, not {len}", LtHash::STATE_BYTES))]
pub struct InvalidState {
    /// How many bytes there were.
    pub len: usize,
}

impl LtHash {
    /// The length of a state in bytes.
    pub const STATE_BYTES: usize = 2048;

    /// Resume from a stored state.
    pub fn from_state(state: &[u8]) -> Result<Self, InvalidState> {
        if state.len() != Self::STATE_BYTES {
            return Err(InvalidState { len: state.len() });
        }
        let mut hash = Self::default();
        hash.each(state, |_, lane| lane);
        Ok(hash)
    }

    /// The state to store, from which [`LtHash::from_state`] resumes.
    pub fn state(&self) -> [u8; Self::STATE_BYTES] {
        let mut state = [0; Self::STATE_BYTES];
        for (bytes, lane) in state.as_chunks_mut().0.iter_mut().zip(self.0.iter()) {
            *bytes = lane.to_le_bytes();
        }
        state
    }

    /// Add an element.
    pub fn add(&mut self, element: &str) {
        self.each(&expand(element), u16::wrapping_add);
    }

    /// Remove an element that was added.
    pub fn remove(&mut self, element: &str) {
        self.each(&expand(element), u16::wrapping_sub);
    }

    /// The SHA-256 of the state: the `data` of an AT Protocol space commit.
    pub fn digest(&self) -> [u8; 32] {
        Sha256::digest(self.state()).into()
    }

    fn each(&mut self, bytes: &[u8], step: impl Fn(u16, u16) -> u16) {
        for (lane, bytes) in self.0.iter_mut().zip(bytes.as_chunks().0) {
            *lane = step(*lane, u16::from_le_bytes(*bytes));
        }
    }
}

fn expand(element: &str) -> [u8; LtHash::STATE_BYTES] {
    let mut bytes = [0; LtHash::STATE_BYTES];
    blake3::Hasher::new()
        .update(element.as_bytes())
        .finalize_xof()
        .fill(&mut bytes);
    bytes
}

impl Default for LtHash {
    /// The hash of the empty set.
    fn default() -> Self {
        Self(Box::new([0; LANES]))
    }
}

impl fmt::Debug for LtHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("LtHash(")?;
        for byte in self.digest() {
            write!(f, "{byte:02x}")?;
        }
        f.write_str(")")
    }
}

impl Serialize for LtHash {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_bytes(&self.state())
    }
}

impl<'de> Deserialize<'de> for LtHash {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Self::from_state(&serde_bytes::ByteBuf::deserialize(d)?).map_err(D::Error::custom)
    }
}
