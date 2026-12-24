use std::io::{self, Read};

use covalence_lib_data::{Buf, BufMut, Bytes, BytesMut};
use covalence_lib_error::snafu::{Snafu, ensure};

use crate::{Blake3, Cid, CidFormat, Error, Format, Hashed, MismatchSnafu, Multicodec};

/// A claim about bytes, such as a CID, that [`Fact::new`] checks.
pub trait Claim {
    /// Why the claim does not hold.
    type Error;

    /// Check that the claim holds of `bytes`.
    fn check(&self, bytes: &[u8]) -> Result<(), Self::Error>;
}

/// The bytes hash to the CID's digest. The codec is not checked.
///
/// - [`Error::Mismatch`] if they do not.
/// - [`Error::Hash`] if this crate cannot compute the digest.
impl<S: CidFormat> Claim for Cid<S> {
    type Error = Error;

    fn check(&self, bytes: &[u8]) -> Result<(), Error> {
        let (hash, digest) = (self.hash(), self.digest().as_ref());
        let len = digest.len();
        let actual = hash.digest(bytes).filter(|actual| actual.len() == len);
        ensure!(
            actual.ok_or(Error::Hash { hash, len })? == digest,
            MismatchSnafu
        );
        Ok(())
    }
}

/// Why a block could not be collected or verified.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
pub enum BlockError {
    /// The block exceeds the payload limit or cannot fit in a byte slice.
    #[snafu(display("block of {size} bytes exceeds the limit"))]
    TooLarge {
        /// The declared size or the total including the rejected chunk.
        size: u64,
    },
    /// The received size differs from the declared length.
    #[snafu(display("block length mismatch"))]
    Length,
    /// The bytes could not be verified against the requested CID.
    #[snafu(context(false), display("{source}"))]
    Check {
        /// The failed CID check.
        source: Error,
    },
}

/// Collect a bounded block and verify it against a CID at end of input.
pub struct BlockBuffer {
    bytes: BytesMut,
    limit: u64,
    length: Option<u64>,
}

impl BlockBuffer {
    /// Check the optional exact length against the payload limit without allocating.
    pub fn new(limit: u64, length: Option<u64>) -> Result<Self, BlockError> {
        if let Some(size) = length.filter(|size| *size > limit) {
            return Err(BlockError::TooLarge { size });
        }
        Ok(Self {
            bytes: BytesMut::new(),
            limit,
            length,
        })
    }

    /// The number of bytes collected so far.
    pub fn received(&self) -> u64 {
        self.bytes.len() as u64
    }

    /// Append a slice or owned bytes, rejecting excess input before buffering it.
    ///
    /// An error discards the block, so a rejected suffix cannot leave a verifiable prefix.
    pub fn push(mut self, chunk: impl Buf) -> Result<Self, BlockError> {
        let size = self.received().saturating_add(chunk.remaining() as u64);
        if size > self.limit || size > isize::MAX as u64 {
            return Err(BlockError::TooLarge { size });
        }
        if self.length.is_some_and(|n| size > n) {
            return Err(BlockError::Length);
        }
        self.bytes.put(chunk);
        Ok(self)
    }

    /// Check the final length and digest, keeping the requested CID and the buffered bytes.
    pub fn verify<S: CidFormat>(self, cid: Cid<S>) -> Result<Fact<Cid<S>>, BlockError> {
        if self.length.is_some_and(|n| self.received() != n) {
            return Err(BlockError::Length);
        }
        Ok(Fact::new(cid, self.bytes.freeze())?)
    }
}

/// Bytes and a claim that holds of them.
///
/// Only [`Fact::new`], which checks the claim, and [`Fact::of`], which hashes
/// the bytes, build a fact. Other methods relabel one without hashing again,
/// keeping its hash function, digest and bytes.
///
/// ```
/// use covalence_lib_cid::{Blake3, Cid32, Error, Fact, Multicodec};
/// use covalence_lib_data::Bytes;
///
/// let hello = Bytes::from_static(b"hello");
/// let fact = Fact::<Blake3>::of(hello.clone());
/// assert_eq!(Fact::new(Blake3::of(b"hello"), hello.clone())?, fact);
/// assert!(matches!(Fact::new(Blake3::of(b"other"), hello), Err(Error::Mismatch)));
///
/// let drisl = fact.widen::<covalence_lib_cid::Packed32>().with_codec(Multicodec::DAG_CBOR)?;
/// assert_eq!(drisl.claim().codec(), Multicodec::DAG_CBOR);
/// assert_eq!(drisl.bytes(), "hello");
/// # Ok::<(), Error>(())
/// ```
///
/// The fields are private:
///
/// ```compile_fail
/// use covalence_lib_cid::{Cid32, Fact};
/// let fact = Fact { claim: "bafkqaaa".parse::<Cid32>().unwrap(), bytes: "x".into() };
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fact<C: Claim = Cid> {
    claim: C,
    bytes: Bytes,
}

impl<C: Claim> Fact<C> {
    /// Check that `claim` holds of `bytes`.
    ///
    /// The fact keeps `bytes`, so they must not change afterwards: copy
    /// storage that may, such as a memory map, first.
    pub fn new(claim: C, bytes: Bytes) -> Result<Self, C::Error> {
        claim.check(&bytes)?;
        Ok(Fact { claim, bytes })
    }

    /// The claim.
    pub fn claim(&self) -> &C {
        &self.claim
    }

    /// The bytes.
    pub fn bytes(&self) -> &Bytes {
        &self.bytes
    }
}

impl<S: Hashed> Fact<Cid<S>> {
    /// `bytes` and their CID in the one format of `S`, hashing once.
    pub fn of(bytes: Bytes) -> Self {
        let digest = S::digest_of(&bytes);
        let claim = Cid::new(S::FORMAT, digest.as_ref()).expect("`S` holds its CIDs");
        Fact { claim, bytes }
    }
}

impl Fact<Blake3> {
    /// Read bytes and compute their BLAKE3 claim while observing the same chunks.
    ///
    /// The fact owns the bytes. Bound the reader with `Read::take` when the
    /// stream may be untrusted, and check its length against any expected size.
    pub fn read_from(mut reader: impl Read, mut observe: impl FnMut(&[u8])) -> io::Result<Self> {
        let mut hasher = blake3::Hasher::new();
        let mut bytes = Vec::new();
        let mut buffer = [0; 64 * 1024];
        loop {
            let read = match reader.read(&mut buffer) {
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                result => result?,
            };
            if read == 0 {
                break;
            }
            let chunk = &buffer[..read];
            hasher.update(chunk);
            observe(chunk);
            bytes.extend_from_slice(chunk);
        }
        let claim =
            Blake3::new(Format::BLAKE3, hasher.finalize().as_bytes()).expect("BLAKE3 digest");
        Ok(Self {
            claim,
            bytes: bytes.into(),
        })
    }
}

/// A fact about a CID depends only on its hash function and digest, so it
/// holds in any storage that holds the CID, and for any codec.
impl<S: CidFormat> Fact<Cid<S>> {
    /// Move the proof to an immutable copy, rejecting different bytes with [`Error::Mismatch`].
    pub fn with_bytes(self, bytes: Bytes) -> Result<Self, Error> {
        ensure!(self.bytes == bytes, MismatchSnafu);
        Ok(Self { bytes, ..self })
    }

    /// The same fact in storage `T`, or [`Error::Unsupported`] if `T` does
    /// not hold the CID.
    pub fn cast<T: CidFormat>(self) -> Result<Fact<Cid<T>>, Error> {
        let claim = self.claim.cast()?;
        Ok(Fact {
            claim,
            bytes: self.bytes,
        })
    }

    /// The same fact in storage `T`, which holds every CID of `S`.
    pub fn widen<T: CidFormat>(self) -> Fact<Cid<T>>
    where
        Cid<T>: From<Cid<S>>,
    {
        Fact {
            claim: self.claim.into(),
            bytes: self.bytes,
        }
    }

    /// The same bytes under the raw BLAKE3 CID, if the CID has a 32-byte
    /// BLAKE3 digest.
    pub fn raw_blake3(&self) -> Option<Fact<crate::Blake3>> {
        Some(Fact {
            claim: self.claim.raw_blake3()?,
            bytes: self.bytes.clone(),
        })
    }

    /// The same bytes as a fact for the CID with codec `codec`.
    ///
    /// - No rehashing: a fact proves only the hash function and digest.
    /// - The bytes are not checked against `codec`.
    /// - [`Error::Unsupported`] if `S` does not hold the new CID.
    pub fn with_codec(self, codec: Multicodec) -> Result<Self, Error> {
        let format = Format {
            codec,
            hash: self.claim.hash(),
        };
        let claim = Cid::new(format, self.claim.digest().as_ref())?;
        Ok(Fact {
            claim,
            bytes: self.bytes,
        })
    }
}
