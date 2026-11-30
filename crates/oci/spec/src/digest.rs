use std::{fmt, str::FromStr};

use covalence_lib_cid::{Cid, Cid64, CidFormat, Claim, Format, Multicodec, Sha256};
use covalence_lib_error::snafu::{OptionExt, ensure};
use covalence_lib_serde::{
    Deserialize, Serialize,
    serde::{Deserializer, Serializer, de},
};
use data_encoding::HEXLOWER;

use crate::{DigestSnafu, Error, MismatchSnafu, UnsupportedSnafu};

/// A content digest, `<algorithm>:<encoded>`, as the image spec's
/// [Digests](https://github.com/opencontainers/image-spec/blob/v1.1.1/descriptor.md#digests)
/// define it. Any digest matching the grammar parses; only the registered
/// algorithms, [`Algorithm`], can be computed, checked or made a CID.
///
/// ```
/// use covalence_oci_spec::{Algorithm, Digest};
///
/// let digest = Digest::of(Algorithm::Sha512, b"hello");
/// assert_eq!(digest.registered(), Some(Algorithm::Sha512));
/// assert!(digest.verify(b"other").is_err());
///
/// // Registered algorithms need lowercase hex of the right length.
/// assert!("sha256:ABC".parse::<Digest>().is_err());
/// // Others need only the grammar, and cannot be verified.
/// let other: Digest = "sha256+b64u:LCa0a2j_xo_5m0U8HTBBNBNCLXBkg7-g-YpeiGJm564".parse()?;
/// assert!(other.registered().is_none() && other.verify(b"").is_err());
/// # Ok::<(), covalence_oci_spec::Error>(())
/// ```
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Digest {
    text: String,
    /// Where the `:` is.
    colon: usize,
}

/// A digest algorithm registered in image spec v1.1.1, encoded as lowercase
/// hex.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Algorithm {
    /// `sha256`: 64 hex digits.
    Sha256,
    /// `sha512`: 128 hex digits.
    Sha512,
}

impl Algorithm {
    /// The algorithm's name in digests.
    pub const fn name(self) -> &'static str {
        match self {
            Algorithm::Sha256 => "sha256",
            Algorithm::Sha512 => "sha512",
        }
    }

    /// The multihash function computing it.
    pub const fn multihash(self) -> Multicodec {
        match self {
            Algorithm::Sha256 => Multicodec::SHA2_256,
            Algorithm::Sha512 => Multicodec::SHA2_512,
        }
    }

    /// The raw CID format of its digests.
    pub const fn format(self) -> Format {
        match self {
            Algorithm::Sha256 => Format::SHA2_256,
            Algorithm::Sha512 => Format::SHA2_512,
        }
    }

    /// The digest's length in bytes.
    pub const fn digest_len(self) -> usize {
        match self {
            Algorithm::Sha256 => 32,
            Algorithm::Sha512 => 64,
        }
    }

    /// The registered algorithm named `name`.
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "sha256" => Some(Algorithm::Sha256),
            "sha512" => Some(Algorithm::Sha512),
            _ => None,
        }
    }

    /// The registered algorithm a multihash function computes.
    pub fn from_multihash(hash: Multicodec) -> Option<Self> {
        match hash {
            Multicodec::SHA2_256 => Some(Algorithm::Sha256),
            Multicodec::SHA2_512 => Some(Algorithm::Sha512),
            _ => None,
        }
    }
}

impl Digest {
    /// The digest of `bytes` by `algorithm`.
    pub fn of(algorithm: Algorithm, bytes: &[u8]) -> Self {
        let raw = algorithm
            .multihash()
            .digest(bytes)
            .expect("registered algorithms are computed");
        Self::from_raw(algorithm, &raw)
    }

    /// The SHA-256 digest of `bytes`.
    pub fn sha256(bytes: &[u8]) -> Self {
        Self::of(Algorithm::Sha256, bytes)
    }

    /// The digest by `algorithm` whose bytes are `raw`, of the algorithm's
    /// length.
    fn from_raw(algorithm: Algorithm, raw: &[u8]) -> Self {
        let name = algorithm.name();
        Digest {
            text: format!("{name}:{}", HEXLOWER.encode(raw)),
            colon: name.len(),
        }
    }

    /// The algorithm, such as `sha256`.
    pub fn algorithm(&self) -> &str {
        &self.text[..self.colon]
    }

    /// The encoded digest after the `:`.
    pub fn encoded(&self) -> &str {
        &self.text[self.colon + 1..]
    }

    /// The registered algorithm, or `None` for one this crate does not know.
    pub fn registered(&self) -> Option<Algorithm> {
        Algorithm::from_name(self.algorithm())
    }

    /// The digest as text.
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// The digest's bytes, for a registered algorithm.
    pub fn raw(&self) -> Result<Vec<u8>, Error> {
        self.supported()?;
        Ok(HEXLOWER
            .decode(self.encoded().as_bytes())
            .expect("checked when parsed"))
    }

    /// The registered algorithm, or an error.
    fn supported(&self) -> Result<Algorithm, Error> {
        self.registered().context(UnsupportedSnafu {
            algorithm: self.algorithm(),
        })
    }

    /// Check that `bytes` have this digest.
    pub fn verify(&self, bytes: &[u8]) -> Result<(), Error> {
        let algorithm = self.supported()?;
        let actual = algorithm.multihash().digest(bytes).expect("computed");
        ensure!(actual == self.raw()?, MismatchSnafu);
        Ok(())
    }

    /// The raw CID of the same content: multihash `sha2-256` (0x12) or
    /// `sha2-512` (0x13).
    pub fn cid(&self) -> Result<Cid64, Error> {
        let algorithm = self.supported()?;
        Ok(Cid::new(algorithm.format(), &self.raw()?).expect("a 64-byte CID holds both"))
    }

    /// The [ChainID] of a stack of layers, given their DiffIDs base first,
    /// or `None` for no layers.
    ///
    /// The ChainID of one layer is its DiffID. The ChainID of a layer above
    /// others is the SHA-256 digest of the ChainID below, a space, and its
    /// DiffID. It names the filesystem the layers make, whatever their
    /// compression.
    ///
    /// ```
    /// use covalence_oci_spec::Digest;
    ///
    /// let (base, top) = (Digest::sha256(b"base"), Digest::sha256(b"top"));
    /// assert_eq!(Digest::chain_id(std::slice::from_ref(&base)), Some(base.clone()));
    /// assert_eq!(
    ///     Digest::chain_id(&[base.clone(), top.clone()]),
    ///     Some(Digest::sha256(format!("{base} {top}").as_bytes())),
    /// );
    /// assert_eq!(Digest::chain_id(&[]), None);
    /// ```
    ///
    /// [ChainID]: https://github.com/opencontainers/image-spec/blob/v1.1.1/config.md#layer-chainid
    pub fn chain_id(diff_ids: &[Digest]) -> Option<Digest> {
        let (base, above) = diff_ids.split_first()?;
        Some(above.iter().fold(base.clone(), |chain, diff_id| {
            Digest::sha256(format!("{chain} {diff_id}").as_bytes())
        }))
    }

    /// The digest of the content a CID names, whatever its codec, if its hash
    /// is registered.
    pub fn from_cid<S: CidFormat>(cid: &Cid<S>) -> Result<Self, Error> {
        let hash = cid.hash();
        let algorithm = Algorithm::from_multihash(hash).context(UnsupportedSnafu {
            algorithm: hash.name().unwrap_or("unknown"),
        })?;
        let raw = cid.digest().as_ref();
        ensure!(
            raw.len() == algorithm.digest_len(),
            DigestSnafu {
                digest: cid.to_string()
            }
        );
        Ok(Self::from_raw(algorithm, raw))
    }
}

/// Bytes hash to the digest, so a [`Fact`](covalence_lib_cid::Fact) can hold
/// a digest.
impl Claim for Digest {
    type Error = Error;

    fn check(&self, bytes: &[u8]) -> Result<(), Error> {
        self.verify(bytes)
    }
}

impl From<Sha256> for Digest {
    fn from(cid: Sha256) -> Self {
        Self::from_raw(Algorithm::Sha256, cid.digest())
    }
}

impl TryFrom<&Digest> for Sha256 {
    type Error = Error;

    fn try_from(digest: &Digest) -> Result<Self, Error> {
        ensure!(
            digest.registered() == Some(Algorithm::Sha256),
            UnsupportedSnafu {
                algorithm: digest.algorithm()
            }
        );
        Ok(Sha256::new(Format::SHA2_256, &digest.raw()?).expect("32 bytes"))
    }
}

/// Parse `<algorithm>:<encoded>`: algorithm components of `[a-z0-9]+`
/// separated by one of `+._-`, and an encoded part of `[a-zA-Z0-9=_-]+`,
/// which for a registered algorithm is its length in lowercase hex.
impl FromStr for Digest {
    type Err = Error;

    fn from_str(text: &str) -> Result<Self, Error> {
        let invalid = || DigestSnafu { digest: text }.build();
        let (algorithm, encoded) = text.split_once(':').ok_or_else(invalid)?;
        let component = |part: &str| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        };
        let encoded_ok = !encoded.is_empty()
            && encoded
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"=_-".contains(&b));
        ensure!(
            algorithm.split(['+', '.', '_', '-']).all(component) && encoded_ok,
            DigestSnafu { digest: text }
        );
        if let Some(registered) = Algorithm::from_name(algorithm) {
            let hex = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
            ensure!(
                encoded.len() == registered.digest_len() * 2 && encoded.bytes().all(hex),
                DigestSnafu { digest: text }
            );
        }
        Ok(Digest {
            text: text.to_owned(),
            colon: algorithm.len(),
        })
    }
}

impl fmt::Display for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

impl fmt::Debug for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Digest({})", self.text)
    }
}

impl Serialize for Digest {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.text)
    }
}

impl<'de> Deserialize<'de> for Digest {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse().map_err(de::Error::custom)
    }
}
