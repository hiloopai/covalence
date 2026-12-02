use std::{fmt, num::NonZeroU64, str::FromStr};

use covalence_cas_object_index::{DomainId, ObjectId};
use covalence_lib_cid::{Bdasl, Cid, Codec, HashFn, O256};
use covalence_lib_error::snafu::Snafu;
use data_encoding::{BASE32_NOPAD_NOCASE, HEXLOWER};
use url::Url;

/// The default public CAS origin.
pub const DEFAULT_ORIGIN: &str = "https://public-cas.autoresearch.inc";
// An omitted authority in the cq1 wire format always implies this origin.
const CQ1_IMPLIED_ORIGIN: &str = "https://cas.autoresearch.inc";
const MAX_TAG_BYTES: usize = 2953;

type Block = Cid<Bdasl>;

/// A tag or origin validation error.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
pub enum TagError {
    /// The tag is malformed or has another canonical spelling.
    #[snafu(display("invalid canonical CAS QR tag"))]
    InvalidTag,
    /// The origin is outside the canonical HTTPS origin syntax.
    #[snafu(display("expected a canonical HTTPS origin without credentials or a path"))]
    InvalidOrigin,
    /// The CID uses an unsupported hash or codec.
    #[snafu(display("expected a BLAKE3 CID with raw or DRISL codec"))]
    UnsupportedCid,
    /// The tag exceeds the largest byte-mode QR payload.
    #[snafu(display("tag exceeds {MAX_TAG_BYTES} bytes"))]
    TagTooLong,
}

/// A canonical HTTPS CAS origin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Origin(String);

impl Default for Origin {
    fn default() -> Self {
        Self(DEFAULT_ORIGIN.into())
    }
}

impl FromStr for Origin {
    type Err = TagError;

    fn from_str(text: &str) -> Result<Self, TagError> {
        let parsed = Url::parse(text).map_err(|_| TagError::InvalidOrigin)?;
        if parsed.scheme() != "https" || parsed.origin().ascii_serialization() != text {
            return Err(TagError::InvalidOrigin);
        }
        Ok(Self(text.into()))
    }
}

impl fmt::Display for Origin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Origin {
    /// Derive the public byte URL for an admissible CID.
    pub fn bytes_url(&self, cid: Block) -> Result<String, TagError> {
        let digest = digest_text(cid)?;
        Ok(format!("{self}/blake3/{digest}/bytes"))
    }
}

/// An optional reciprocal domain binding.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Alias {
    /// The domain whose binding is checked.
    pub domain: DomainId,
    /// The expected positive local slot, if known.
    pub slot: Option<NonZeroU64>,
}

/// An object binding at an immutable commit or snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Object {
    /// The object identity.
    pub id: ObjectId,
    /// The optional domain binding to check.
    pub alias: Option<Alias>,
}

/// A child membership selector within an assembly role.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Selector {
    /// A zero-based position in an ordered role or repeated sequence.
    Position(u64),
    /// A key in a keyed role.
    Key(Vec<u8>),
    /// A member CID in a set or multiset.
    Member(Block),
}

/// One child selection in an assembly path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Step {
    /// The role containing the child.
    pub role: String,
    /// The child membership selector.
    pub selector: Selector,
}

/// A named assembly profile and an optional child path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Assembly {
    /// The exact trusted profile version.
    pub profile: String,
    /// Child selection steps starting at the resolved block.
    pub path: Vec<Step>,
}

/// A named observation law and an optional peer layout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Observation {
    /// The exact registered observation law name.
    pub law: String,
    /// A peer checked under its own registered profile.
    pub peer: Option<Block>,
}

/// A QR reference to a block or an object binding.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tag {
    /// The origin used to derive byte URLs.
    pub origin: Origin,
    /// The block CID, or the commit or snapshot CID for an object binding.
    pub root: Block,
    /// The object binding to resolve, if any.
    pub object: Option<Object>,
    /// Whether an object root is a snapshot descriptor instead of a commit.
    pub snapshot: bool,
    /// The assembly profile and child selection to check, if any.
    pub assembly: Option<Assembly>,
    /// The observation to check, if any.
    pub observation: Option<Observation>,
}

impl Tag {
    /// Construct a direct reference using the default public origin.
    pub fn block(root: Block) -> Self {
        Self {
            origin: Origin::default(),
            root,
            object: None,
            snapshot: false,
            assembly: None,
            observation: None,
        }
    }

    /// Encode the unique canonical text for this tag.
    pub fn encode(&self) -> Result<String, TagError> {
        let mut out = format!("cq1:{}", compact_cid(self.root)?);
        if self.origin.0 != CQ1_IMPLIED_ORIGIN {
            // Omit the implied scheme to keep custom origins compact.
            out.push_str(&format!(";h={}", &self.origin.0[8..]));
        }
        if let Some(object) = &self.object {
            require_drisl(self.root)?;
            let field = if self.snapshot { 's' } else { 'o' };
            out.push_str(&format!(";{field}={}", b32(object.id.0.as_bytes())));
            if let Some(alias) = &object.alias {
                out.push_str(&format!(";a={}", b32(alias.domain.0.as_bytes())));
                if let Some(slot) = alias.slot {
                    out.push_str(&format!(".{slot}"));
                }
            }
        } else if self.snapshot {
            return Err(TagError::InvalidTag);
        }
        if let Some(assembly) = &self.assembly {
            if self.object.is_none() {
                require_drisl(self.root)?;
            }
            name(&assembly.profile)?;
            out.push_str(&format!(";p={}", assembly.profile));
            for step in &assembly.path {
                name(&step.role)?;
                out.push_str(&format!("/{}:", step.role));
                match &step.selector {
                    Selector::Position(pos) => out.push_str(&format!("i{pos}")),
                    Selector::Key(key) => out.push_str(&format!("k{}", HEXLOWER.encode(key))),
                    Selector::Member(cid) => out.push_str(&compact_cid(*cid)?),
                }
            }
        }
        if let Some(observation) = &self.observation {
            if self.object.is_none() {
                require_drisl(self.root)?;
            }
            name(&observation.law)?;
            out.push_str(&format!(";l={}", observation.law));
            if let Some(peer) = observation.peer {
                require_drisl(peer)?;
                out.push_str(&format!(";e={}", digest_text(peer)?));
            }
        }
        if out.len() > MAX_TAG_BYTES {
            return Err(TagError::TagTooLong);
        }
        Ok(out)
    }

    /// Parse canonical text and reject every alternate spelling.
    pub fn decode(text: &str) -> Result<Self, TagError> {
        if text.len() > MAX_TAG_BYTES {
            return Err(TagError::TagTooLong);
        }
        let mut fields = text
            .strip_prefix("cq1:")
            .ok_or(TagError::InvalidTag)?
            .split(';');
        let mut tag = Self::block(parse_cid(fields.next().ok_or(TagError::InvalidTag)?)?);
        tag.origin = Origin(CQ1_IMPLIED_ORIGIN.into());
        for field in fields {
            let (key, val) = field.split_once('=').ok_or(TagError::InvalidTag)?;
            match key {
                "h" => tag.origin = format!("https://{val}").parse()?,
                "o" | "s" => {
                    tag.snapshot = key == "s";
                    tag.object = Some(Object {
                        id: ObjectId(O256::from_array(parse_digest(val)?)),
                        alias: None,
                    });
                }
                "a" => {
                    let object = tag.object.as_mut().ok_or(TagError::InvalidTag)?;
                    let (domain, slot) = match val.split_once('.') {
                        Some((domain, slot)) => (domain, Some(number(slot)?)),
                        None => (val, None),
                    };
                    object.alias = Some(Alias {
                        domain: DomainId(O256::from_array(parse_digest(domain)?)),
                        slot,
                    });
                }
                "p" => tag.assembly = Some(parse_assembly(val)?),
                "l" => {
                    tag.observation = Some(Observation {
                        law: val.into(),
                        peer: None,
                    })
                }
                "e" => {
                    tag.observation.as_mut().ok_or(TagError::InvalidTag)?.peer = Some(
                        Block::from_digest(Codec::Drisl, HashFn::Blake3, parse_digest(val)?),
                    );
                }
                _ => return Err(TagError::InvalidTag),
            }
        }
        if tag.encode()? != text {
            return Err(TagError::InvalidTag);
        }
        Ok(tag)
    }

    /// Derive the root byte URL, including for a commit or snapshot root.
    pub fn root_url(&self) -> Result<String, TagError> {
        self.origin.bytes_url(self.root)
    }
}

fn name(value: &str) -> Result<(), TagError> {
    if value.is_empty()
        || !value.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
        })
    {
        return Err(TagError::InvalidTag);
    }
    Ok(())
}

fn number<T: FromStr>(value: &str) -> Result<T, TagError> {
    value.parse().map_err(|_| TagError::InvalidTag)
}

fn parse_assembly(val: &str) -> Result<Assembly, TagError> {
    let mut parts = val.split('/');
    let profile = parts.next().ok_or(TagError::InvalidTag)?.into();
    let path = parts
        .map(|part| {
            let (role, selector) = part.split_once(':').ok_or(TagError::InvalidTag)?;
            let selector = if let Some(pos) = selector.strip_prefix('i') {
                Selector::Position(number(pos)?)
            } else if let Some(key) = selector.strip_prefix('k') {
                Selector::Key(
                    HEXLOWER
                        .decode(key.as_bytes())
                        .map_err(|_| TagError::InvalidTag)?,
                )
            } else {
                Selector::Member(parse_cid(selector)?)
            };
            Ok(Step {
                role: role.into(),
                selector,
            })
        })
        .collect::<Result<_, TagError>>()?;
    Ok(Assembly { profile, path })
}

pub(crate) fn digest_text(cid: Block) -> Result<String, TagError> {
    if cid.hash() != HashFn::Blake3.code() || Codec::from_code(cid.codec()).is_none() {
        return Err(TagError::UnsupportedCid);
    }
    Ok(b32(cid.digest()))
}

pub(crate) fn b32(bytes: &[u8]) -> String {
    BASE32_NOPAD_NOCASE.encode(bytes).to_ascii_lowercase()
}

fn parse_digest(text: &str) -> Result<[u8; 32], TagError> {
    if text.len() != 52 || text.bytes().any(|b| b.is_ascii_uppercase()) {
        return Err(TagError::InvalidTag);
    }
    BASE32_NOPAD_NOCASE
        .decode(text.as_bytes())
        .ok()
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or(TagError::InvalidTag)
}

fn require_drisl(cid: Block) -> Result<(), TagError> {
    if cid.codec() != Codec::Drisl.code() {
        return Err(TagError::UnsupportedCid);
    }
    Ok(())
}

fn compact_cid(cid: Block) -> Result<String, TagError> {
    let digest = digest_text(cid)?;
    let codec = if cid.codec() == Codec::Raw.code() {
        'r'
    } else {
        'd'
    };
    Ok(format!("{codec}{digest}"))
}

fn parse_cid(value: &str) -> Result<Block, TagError> {
    let (codec, digest) = if let Some(rest) = value.strip_prefix('r') {
        (Codec::Raw, rest)
    } else if let Some(rest) = value.strip_prefix('d') {
        (Codec::Drisl, rest)
    } else {
        return Err(TagError::InvalidTag);
    };
    Ok(Block::from_digest(
        codec,
        HashFn::Blake3,
        parse_digest(digest)?,
    ))
}

impl FromStr for Assembly {
    type Err = TagError;

    fn from_str(value: &str) -> Result<Self, TagError> {
        let tag = format!("cq1:d{};p={value}", "a".repeat(52));
        if value.contains(';') {
            return Err(TagError::InvalidTag);
        }
        Tag::decode(&tag)?.assembly.ok_or(TagError::InvalidTag)
    }
}
