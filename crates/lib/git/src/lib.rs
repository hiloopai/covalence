//! Strict Git object parsing, for SHA-1 and SHA-256 repositories.
//!
//! A block is one loose Git object, inflated (no zlib) and delta-resolved (no
//! pack deltas):
//!
//! ```text
//! block  = kind SP length NUL content
//! kind   = "blob" | "tree" | "commit" | "tag"
//! length = byte length of content, ASCII decimal, no leading zeros ("0" if empty)
//! ```
//!
//! A [CID] (content identifier) names bytes by their hash, tagged with how
//! to read the bytes and which hash function made it; [`covalence_lib_cid`]
//! implements them. A Git CID names a Git object (multicodec `git-raw`).
//!
//! The object ID is the hash of the whole block, as a Git CID: a
//! `Cid<GitSha1>` (20 bytes, 40 hex digits) or a `Cid<GitSha256>` (32 bytes, 64
//! hex digits). Hash a block with [`Cid::of`] or [`Fact::of`]; widen an ID to
//! `Cid<Git>` (either) with `From`. SHA-1 is plain SHA-1, without the
//! collision detection Git adds; trust in a hash is decided elsewhere.
//!
//! ```
//! use covalence_lib_cid::{Cid, GitSha1};
//! use covalence_lib_git::{Entry, Kind, Mode, encode_block, encode_tree, parse_block, parse_tree};
//!
//! let hex = |id: &Cid<GitSha1>| id.digest().iter().map(|b| format!("{b:02x}")).collect::<String>();
//!
//! // The empty file, as `git hash-object /dev/null` names it.
//! let blob = encode_block(Kind::Blob, b"");
//! assert_eq!(blob, b"blob 0\0");
//! let id = Cid::<GitSha1>::of(&blob);
//! assert_eq!(hex(&id), "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391");
//!
//! // A tree holding it as `empty`, as `git mktree` writes it.
//! let content = encode_tree(&[Entry { mode: Mode::FILE, name: b"empty", id }])?;
//! let tree = encode_block(Kind::Tree, &content);
//! assert_eq!(hex(&Cid::<GitSha1>::of(&tree)), "417c01c8795a35b8e835113a85a5c0c1c77f67fb");
//!
//! let (kind, content) = parse_block(&tree)?;
//! assert_eq!(kind, Kind::Tree);
//! assert_eq!(parse_tree::<GitSha1>(content)?, [Entry { mode: Mode::FILE, name: b"empty", id }]);
//! # Ok::<(), covalence_lib_git::Error>(())
//! ```
//!
//! - blob: the file bytes.
//! - tree: entries `mode SP name NUL id`, with `mode` Unix mode bits in octal
//!   without leading zeros, `name` non-empty raw bytes without `/` or NUL and
//!   not `.` or `..`, and `id` the raw binary ID. Git writes the modes
//!   `100644`, `100755`, `120000`, `40000` and `160000`, but older trees have
//!   others, such as `100664`; [`Mode::to_git`] maps any mode to one of these.
//!   Entries are sorted by name, a subtree's name compared as if it ended in
//!   `/`, and names are unique.
//! - commit: header lines `tree`, `parent` (zero or more), `author`,
//!   `committer`, then any others (such as `gpgsig`), then optionally a blank
//!   line and the message.
//! - tag: header lines `object`, `type`, `tag`, then any others (such as
//!   `tagger`), then optionally a blank line and the message.
//!
//! A header line is `name SP value LF`, with a non-empty name; the value
//! continues on each following line that starts with SP. [`split_headers`]
//! splits commit or tag content into its headers and message. IDs in commit and
//! tag headers are lowercase hex. References inside a block
//! use the block's own hash: the bytes alone do not tell SHA-1 from SHA-256, so
//! the caller picks the storage `S`, [`GitSha1`] or [`GitSha256`], and every ID
//! in one tree, commit or tag has that storage:
//!
//! ```compile_fail
//! use covalence_lib_cid::{Cid, GitSha1, GitSha256};
//! use covalence_lib_git::{Entry, Mode, encode_tree};
//! let id = Cid::<GitSha256>::of(b"blob 0\0");
//! encode_tree::<GitSha1>(&[Entry { mode: Mode::FILE, name: b"a", id }]);
//! ```
//!
//! [`Fact::of`]: covalence_lib_cid::Fact::of
//! [`GitSha1`]: covalence_lib_cid::GitSha1
//! [`GitSha256`]: covalence_lib_cid::GitSha256
//! [CID]: https://github.com/multiformats/cid

#![deny(missing_docs)]

use std::{io::Write, iter::FusedIterator};

use covalence_lib_cid::{Cid, Git, Hashed};
use covalence_lib_error::snafu::Snafu;

/// An error from parsing or encoding a Git object.
#[derive(Debug, Clone, PartialEq, Eq, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[non_exhaustive]
pub enum Error {
    /// The block header is not `kind SP length NUL`.
    #[snafu(display("malformed object header"))]
    Header,
    /// The kind is not `blob`, `tree`, `commit` or `tag`.
    #[snafu(display("unknown object kind"))]
    UnknownKind,
    /// The length is not minimal decimal or does not match the content.
    #[snafu(display("object length does not match its content"))]
    Length,
    /// A tree entry mode is not octal without leading zeros.
    #[snafu(display("bad tree entry mode"))]
    Mode,
    /// A tree entry name is empty, `.` or `..`, or contains `/` or NUL.
    #[snafu(display("bad tree entry name"))]
    Name,
    /// Tree entries are out of order or repeat a name.
    #[snafu(display("tree entries are not sorted and unique"))]
    Order,
    /// An object ID has the wrong width or is not lowercase hex.
    #[snafu(display("bad object ID"))]
    Id,
    /// A commit or tag header line is not `name SP value LF`.
    #[snafu(display("malformed header line"))]
    HeaderLine,
    /// A required commit or tag header is missing, out of order or malformed.
    #[snafu(display("missing or malformed `{field}` header"))]
    Field {
        /// The header name.
        field: &'static str,
    },
}

/// The ID with these raw digest bytes, which must be exactly the width of `S`.
fn id<S: Hashed>(digest: &[u8]) -> Result<Cid<S>, Error> {
    Cid::new(S::FORMAT, digest).map_err(|_| Error::Id)
}

/// An object kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    /// File contents.
    Blob,
    /// A directory listing.
    Tree,
    /// A commit.
    Commit,
    /// An annotated tag.
    Tag,
}

impl Kind {
    /// The kind's name in a block header.
    pub const fn as_str(self) -> &'static str {
        match self {
            Kind::Blob => "blob",
            Kind::Tree => "tree",
            Kind::Commit => "commit",
            Kind::Tag => "tag",
        }
    }

    /// The kind with this header name.
    pub fn from_name(name: &[u8]) -> Result<Kind, Error> {
        match name {
            b"blob" => Ok(Kind::Blob),
            b"tree" => Ok(Kind::Tree),
            b"commit" => Ok(Kind::Commit),
            b"tag" => Ok(Kind::Tag),
            _ => Err(Error::UnknownKind),
        }
    }
}

/// Split a block into its kind and content, checking the header strictly.
pub fn parse_block(block: &[u8]) -> Result<(Kind, &[u8]), Error> {
    let nul = block.iter().position(|&b| b == 0).ok_or(Error::Header)?;
    let (header, content) = (&block[..nul], &block[nul + 1..]);
    let space = header
        .iter()
        .position(|&b| b == b' ')
        .ok_or(Error::Header)?;
    let kind = Kind::from_name(&header[..space])?;
    if parse_number(&header[space + 1..], 10) != Some(content.len()) {
        return Err(Error::Length);
    }
    Ok((kind, content))
}

/// A minimal ASCII number: digits only, no leading zero unless exactly "0".
fn parse_number(digits: &[u8], radix: u32) -> Option<usize> {
    if digits.is_empty() || (digits[0] == b'0' && digits.len() > 1) {
        return None;
    }
    digits.iter().try_fold(0usize, |n, &d| {
        let d = char::from(d).to_digit(radix)?;
        n.checked_mul(radix as usize)?.checked_add(d as usize)
    })
}

/// Build a block from its kind and content.
pub fn encode_block(kind: Kind, content: &[u8]) -> Vec<u8> {
    let mut block = format!("{} {}\0", kind.as_str(), content.len()).into_bytes();
    block.extend_from_slice(content);
    block
}

/// A tree entry mode: Unix file type and permission bits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Mode(pub u32);

impl Mode {
    /// A regular file, `100644`.
    pub const FILE: Mode = Mode(0o100644);
    /// An executable file, `100755`.
    pub const EXECUTABLE: Mode = Mode(0o100755);
    /// A symbolic link, `120000`.
    pub const SYMLINK: Mode = Mode(0o120000);
    /// A subtree, `40000`.
    pub const TREE: Mode = Mode(0o40000);
    /// A submodule commit, `160000`.
    pub const SUBMODULE: Mode = Mode(0o160000);

    /// The file type bits.
    const TYPE: u32 = 0o170000;

    /// The mode with this written form: octal without leading zeros.
    pub fn from_octal(octal: &[u8]) -> Result<Mode, Error> {
        parse_number(octal, 8)
            .and_then(|n| u32::try_from(n).ok())
            .map(Mode)
            .ok_or(Error::Mode)
    }

    /// Whether the type bits are a directory's, so the entry is a subtree.
    pub const fn is_tree(self) -> bool {
        self.0 & Self::TYPE == Self::TREE.0
    }

    /// The mode Git writes for this one, as Git's `canon_mode`: a regular file
    /// is executable if its owner may execute it, and any type other than a
    /// file, symbolic link or directory is a submodule.
    pub const fn to_git(self) -> Mode {
        match self.0 & Self::TYPE {
            0o100000 if self.0 & 0o100 != 0 => Self::EXECUTABLE,
            0o100000 => Self::FILE,
            0o120000 => Self::SYMLINK,
            0o40000 => Self::TREE,
            _ => Self::SUBMODULE,
        }
    }
}

/// A tree entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry<'a, S: Hashed> {
    /// The entry mode.
    pub mode: Mode,
    /// The entry name, raw bytes.
    pub name: &'a [u8],
    /// The referenced object.
    pub id: Cid<S>,
}

impl<S: Hashed> Entry<'_, S> {
    /// The name Git sorts by: a subtree's name followed by `/`.
    fn sort_key(&self) -> impl Iterator<Item = u8> + '_ {
        let slash = self.mode.is_tree().then_some(b'/');
        self.name.iter().copied().chain(slash)
    }
}

/// Parse tree content, checking modes, names, ID widths, order and uniqueness.
pub fn parse_tree<S: Hashed>(mut content: &[u8]) -> Result<Vec<Entry<'_, S>>, Error>
where
    Cid<S>: Into<Cid<Git>>,
{
    let mut entries = Vec::new();
    while !content.is_empty() {
        let space = content.iter().position(|&b| b == b' ').ok_or(Error::Mode)?;
        let mode = Mode::from_octal(&content[..space])?;
        let rest = &content[space + 1..];
        let nul = rest.iter().position(|&b| b == 0).ok_or(Error::Name)?;
        let id_end = nul + 1 + size_of::<S::Digest>();
        let id = id(rest.get(nul + 1..id_end).ok_or(Error::Id)?)?;
        entries.push(Entry {
            mode,
            name: &rest[..nul],
            id,
        });
        content = &rest[id_end..];
    }
    check_tree(&entries)?;
    Ok(entries)
}

/// Encode tree content, sorting entries in Git's order.
pub fn encode_tree<S: Hashed>(entries: &[Entry<'_, S>]) -> Result<Vec<u8>, Error>
where
    Cid<S>: Into<Cid<Git>>,
{
    let mut entries = entries.to_vec();
    entries.sort_by(|a, b| a.sort_key().cmp(b.sort_key()));
    check_tree(&entries)?;
    let mut content = Vec::new();
    for entry in &entries {
        write!(content, "{:o} ", entry.mode.0).expect("writing to a Vec");
        content.extend_from_slice(entry.name);
        content.push(0);
        content.extend_from_slice(entry.id.digest().as_ref());
    }
    Ok(content)
}

/// Check names, sort order and uniqueness of tree entries.
fn check_tree<S: Hashed>(entries: &[Entry<'_, S>]) -> Result<(), Error> {
    for (i, entry) in entries.iter().enumerate() {
        let name = entry.name;
        if matches!(name, b"" | b"." | b"..") || name.contains(&b'/') || name.contains(&0) {
            return Err(Error::Name);
        }
        if i > 0 && !entries[i - 1].sort_key().lt(entry.sort_key()) {
            return Err(Error::Order);
        }
        // A subtree `a` sorts as `a/`, after a file `a` and any names between
        // them, such as `a-b`, all of which start with `a`.
        if entry.mode.is_tree()
            && entries[..i]
                .iter()
                .rev()
                .take_while(|e| e.name.starts_with(name))
                .any(|e| e.name == name)
        {
            return Err(Error::Order);
        }
    }
    Ok(())
}

/// The objects a commit references.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Commit<S: Hashed> {
    /// The root tree.
    pub tree: Cid<S>,
    /// The parent commits, in order.
    pub parents: Vec<Cid<S>>,
}

/// Parse commit content, checking its required headers and that every header
/// line is well-formed.
pub fn parse_commit<S: Hashed>(content: &[u8]) -> Result<Commit<S>, Error>
where
    Cid<S>: Into<Cid<Git>>,
{
    let mut headers = split_headers(content).0.peekable();
    let tree = hex_id(field(&mut headers, "tree")?)?;
    let mut parents = Vec::new();
    while let Some(parent) = headers.next_if(|h| matches!(h, Ok((b"parent", _)))) {
        parents.push(hex_id(parent?.1)?);
    }
    field(&mut headers, "author")?;
    field(&mut headers, "committer")?;
    headers.try_for_each(|h| h.map(drop))?;
    Ok(Commit { tree, parents })
}

/// The object an annotated tag references.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tag<S: Hashed> {
    /// The tagged object.
    pub object: Cid<S>,
    /// The tagged object's kind.
    pub kind: Kind,
}

/// Parse tag content, checking its required headers and that every header line
/// is well-formed.
pub fn parse_tag<S: Hashed>(content: &[u8]) -> Result<Tag<S>, Error>
where
    Cid<S>: Into<Cid<Git>>,
{
    let mut headers = split_headers(content).0;
    let object = hex_id(field(&mut headers, "object")?)?;
    let kind = Kind::from_name(field(&mut headers, "type")?)
        .map_err(|_| Error::Field { field: "type" })?;
    field(&mut headers, "tag")?;
    headers.try_for_each(|h| h.map(drop))?;
    Ok(Tag { object, kind })
}

/// Split commit or tag content at its first blank line into its header lines
/// and its message, which is `None` if there is no blank line.
pub fn split_headers(content: &[u8]) -> (Headers<'_>, Option<&[u8]>) {
    let mut offset = 0;
    for line in content.split_inclusive(|&b| b == b'\n') {
        if line == b"\n" {
            return (Headers(&content[..offset]), Some(&content[offset + 1..]));
        }
        offset += line.len();
    }
    (Headers(content), None)
}

/// The header lines of a commit or tag, from [`split_headers`]: each name and
/// value, with any continuation lines kept as written (`LF SP` between lines).
/// Ends after the first malformed line, which is an error.
#[derive(Debug, Clone)]
pub struct Headers<'a>(&'a [u8]);

impl<'a> Iterator for Headers<'a> {
    type Item = Result<(&'a [u8], &'a [u8]), Error>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.0.is_empty() {
            return None;
        }
        let Some((name, value, rest)) = split_header(self.0) else {
            self.0 = &[];
            return Some(Err(Error::HeaderLine));
        };
        self.0 = rest;
        Some(Ok((name, value)))
    }
}

impl FusedIterator for Headers<'_> {}

/// The first header in `text`: its name, its value and the text after it.
fn split_header(text: &[u8]) -> Option<(&[u8], &[u8], &[u8])> {
    let mut end = 0;
    loop {
        end += text[end..].iter().position(|&b| b == b'\n')?;
        if text.get(end + 1) != Some(&b' ') {
            break;
        }
        end += 1;
    }
    let space = text[..end].iter().position(|&b| b == b' ')?;
    let name = &text[..space];
    let named = !name.is_empty() && !name.contains(&b'\n');
    named.then_some((name, &text[space + 1..end], &text[end + 1..]))
}

/// The value of the next header, which must be `name`.
fn field<'a>(
    headers: &mut impl Iterator<Item = Result<(&'a [u8], &'a [u8]), Error>>,
    name: &'static str,
) -> Result<&'a [u8], Error> {
    match headers.next().transpose()? {
        Some((found, value)) if found == name.as_bytes() => Ok(value),
        _ => Err(Error::Field { field: name }),
    }
}

/// The ID written as lowercase hex.
fn hex_id<S: Hashed>(hex: &[u8]) -> Result<Cid<S>, Error> {
    if hex.iter().any(u8::is_ascii_uppercase) {
        return Err(Error::Id);
    }
    id(&hex::decode(hex).map_err(|_| Error::Id)?)
}
