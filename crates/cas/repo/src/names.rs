use std::{
    fmt::{self, Display},
    str::FromStr,
    time::{SystemTime, UNIX_EPOCH},
};

use covalence_lib_error::snafu::Snafu;
use covalence_lib_serde::{Deserialize, Serialize};
use proto_blue_syntax::{Did, Nsid, RecordKey, Tid};

use crate::{Error, Link};

const SCHEME: &str = "at:space/";

/// The text is not the name asked for.
#[derive(Clone, Debug, PartialEq, Eq, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[snafu(display("invalid {kind} {text:?}: {reason}"))]
pub struct InvalidName {
    kind: &'static str,
    text: String,
    reason: String,
}

fn invalid(kind: &'static str, text: &str, reason: impl Display) -> InvalidName {
    InvalidName {
        kind,
        text: text.into(),
        reason: reason.to_string(),
    }
}

/// Parse one part of the `kind` in `text`, keeping the reason it is refused.
fn part<T: FromStr<Err: Display>>(
    kind: &'static str,
    text: &str,
    part: &str,
) -> Result<T, InvalidName> {
    part.parse().map_err(|error| invalid(kind, text, error))
}

/// Where a record is in a repository: its collection and its key there.
///
/// Its text is `<collection>/<rkey>`.
///
/// ```
/// use covalence_cas_repo::RecordPath;
/// let path: RecordPath = "com.example.note/3jzfcijpj2z2a".parse()?;
/// assert_eq!(path.collection.name(), "note");
/// assert!("com.example.note/..".parse::<RecordPath>().is_err());
/// # Ok::<(), covalence_cas_repo::InvalidName>(())
/// ```
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RecordPath {
    /// The record's collection, which is also its `$type`.
    pub collection: Nsid,
    /// The record's key in the collection.
    pub rkey: RecordKey,
}

impl RecordPath {
    /// The path of the record `rkey` in `collection`.
    pub fn new(collection: Nsid, rkey: RecordKey) -> Self {
        Self { collection, rkey }
    }

    /// The element that stands for this record in a repository's
    /// [`LtHash`](crate::LtHash): `<collection>/<rkey>/<cid>`.
    pub fn element(&self, cid: &Link) -> String {
        format!("{self}/{cid}")
    }
}

impl Display for RecordPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.collection, self.rkey)
    }
}

impl FromStr for RecordPath {
    type Err = InvalidName;

    fn from_str(text: &str) -> Result<Self, InvalidName> {
        const KIND: &str = "record path";
        let (collection, rkey) = text
            .split_once('/')
            .ok_or_else(|| invalid(KIND, text, "expected a collection and a key"))?;
        Ok(Self {
            collection: part(KIND, text, collection)?,
            rkey: part(KIND, text, rkey)?,
        })
    }
}

/// The name of a space: a context that many repositories write records in.
///
/// Its text is `at:space/<authority>/<type>/<key>`, the `space-ref` of AT
/// Protocol permissioned data.
///
/// ```
/// use covalence_cas_repo::SpaceRef;
/// let space: SpaceRef = "at:space/did:plc:asdf123/com.example.group/default".parse()?;
/// assert_eq!(space.kind.as_str(), "com.example.group");
/// // The authority is a DID, not a handle, and the key is required.
/// assert!("at:space/user.bsky.social/com.example.group/x".parse::<SpaceRef>().is_err());
/// assert!("at:space/did:plc:asdf123/com.example.group".parse::<SpaceRef>().is_err());
/// # Ok::<(), covalence_cas_repo::InvalidName>(())
/// ```
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(
    crate = "covalence_lib_serde::serde",
    into = "String",
    try_from = "String"
)]
pub struct SpaceRef {
    /// The DID that controls the space.
    pub authority: Did,
    /// The kind of space.
    pub kind: Nsid,
    /// The key that tells apart one authority's spaces of one kind.
    pub key: RecordKey,
}

impl Display for SpaceRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{SCHEME}{}/{}/{}", self.authority, self.kind, self.key)
    }
}

impl FromStr for SpaceRef {
    type Err = InvalidName;

    fn from_str(text: &str) -> Result<Self, InvalidName> {
        const KIND: &str = "space";
        let parts: Vec<_> = text
            .strip_prefix(SCHEME)
            .map(|rest| rest.split('/').collect())
            .ok_or_else(|| invalid(KIND, text, "expected at:space/"))?;
        let [authority, kind, key] = parts[..] else {
            return Err(invalid(KIND, text, "expected an authority, type and key"));
        };
        Ok(Self {
            authority: part(KIND, text, authority)?,
            kind: part(KIND, text, kind)?,
            key: part(KIND, text, key)?,
        })
    }
}

impl From<SpaceRef> for String {
    fn from(space: SpaceRef) -> Self {
        space.to_string()
    }
}

impl TryFrom<String> for SpaceRef {
    type Error = InvalidName;

    fn try_from(text: String) -> Result<Self, InvalidName> {
        text.parse()
    }
}

/// The name of a record in a space, whoever wrote it.
///
/// Its text is the [`SpaceRef`], then `/<repo>/<collection>/<rkey>`. A record
/// in a public repository has an [`AtUri`](crate::AtUri) instead.
///
/// ```
/// use covalence_cas_repo::SpaceUri;
/// let text = "at:space/did:plc:org/com.example.group/a/did:plc:amy/com.example.note/1";
/// let uri: SpaceUri = text.parse()?;
/// assert_eq!(uri.repo.as_str(), "did:plc:amy");
/// assert_eq!(uri.path.to_string(), "com.example.note/1");
/// assert_eq!(uri.to_string(), text);
/// # Ok::<(), covalence_cas_repo::InvalidName>(())
/// ```
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SpaceUri {
    /// The space the record is in.
    pub space: SpaceRef,
    /// The DID whose repository holds the record.
    pub repo: Did,
    /// The record's place in that repository.
    pub path: RecordPath,
}

impl Display for SpaceUri {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}/{}", self.space, self.repo, self.path)
    }
}

impl FromStr for SpaceUri {
    type Err = InvalidName;

    fn from_str(text: &str) -> Result<Self, InvalidName> {
        const KIND: &str = "space record URI";
        // The fourth slash ends the space.
        let (space, record) = (text.match_indices('/').nth(3))
            .map(|(at, _)| (&text[..at], &text[at + 1..]))
            .ok_or_else(|| invalid(KIND, text, "expected a space and a record"))?;
        let (repo, path) = record
            .split_once('/')
            .ok_or_else(|| invalid(KIND, text, "expected a repo and a record path"))?;
        Ok(Self {
            space: space.parse()?,
            repo: part(KIND, text, repo)?,
            path: path.parse()?,
        })
    }
}

/// A new [`Tid`] from the clock, which sorts after `after`.
///
/// If the clock is behind `after`, the result is one microsecond later than
/// `after`. The low 10 bits are random, so two processes rarely make the same
/// one. Fails with [`Error::Rev`] only at the end of the 53-bit time range.
///
/// ```
/// use covalence_cas_repo::next_tid;
/// let first = next_tid(None)?;
/// assert!(next_tid(Some(&first))? > first);
/// # Ok::<(), covalence_cas_repo::Error>(())
/// ```
pub fn next_tid(after: Option<&Tid>) -> Result<Tid, Error> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros() as u64;
    let time = after.map_or(now, |after| now.max(after.timestamp_micros() + 1));
    if time >= 1 << 53 {
        return Err(Error::Rev);
    }
    let clock = covalence_lib_rand::random_range(0..1 << 10);
    Ok(Tid::from_timestamp(time, clock))
}
