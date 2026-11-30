//! Names and paths.

use std::fmt;

use covalence_lib_data::Bytes;
use covalence_lib_error::snafu::ensure;

use crate::{Error, NameSnafu};

/// The most bytes a name has.
pub const MAX_NAME: usize = 255;

/// The byte between the names of a path key. No name contains it.
const SEPARATOR: u8 = 0;

/// Whether `bytes` are a name: 1 to [`MAX_NAME`] bytes, without `0x00` or
/// `/`, and neither `.` nor `..`.
///
/// Names are bytes. They need not be UTF-8 and are never normalized.
///
/// ```
/// use covalence_cas_vfs::is_name;
///
/// assert!(is_name(b"caf\xe9-\xff.txt"));
/// assert!(is_name(b"..."));
/// for bad in [&b""[..], b".", b"..", b"a/b", b"a\0b", &[b'x'; 256]] {
///     assert!(!is_name(bad));
/// }
/// ```
pub fn is_name(bytes: &[u8]) -> bool {
    (1..=MAX_NAME).contains(&bytes.len())
        && !matches!(bytes, b"." | b"..")
        && !bytes.iter().any(|&byte| byte == SEPARATOR || byte == b'/')
}

fn check_name(name: &[u8]) -> Result<(), Error> {
    ensure!(
        is_name(name),
        NameSnafu {
            name: Bytes::copy_from_slice(name)
        }
    );
    Ok(())
}

/// A path: a sequence of names. The empty sequence is the root path.
///
/// A path is kept as its *key*: its names joined by `0x00`, which no name
/// contains. `Ord` is the bytewise order of keys, which is depth-first order:
/// a directory sorts immediately before everything under it, and siblings in
/// bytewise name order. Change maps are keyed by it.
///
/// `Display` joins the names with `/` and writes bytes outside printable
/// ASCII, and the backslash, as `\xNN`. It is for people, and does not parse
/// back.
///
/// ```
/// use covalence_cas_vfs::Path;
///
/// let path = Path::parse("docs/img/logo.svg")?;
/// assert_eq!(path.key(), "docs\0img\0logo.svg");
/// assert_eq!(path.names().collect::<Vec<_>>(), [&b"docs"[..], b"img", b"logo.svg"]);
/// assert_eq!(path.parent().unwrap(), Path::parse("docs/img")?);
/// // Depth-first order: `a` and what is under it come before `a.b`.
/// assert!(Path::parse("a/z")? < Path::parse("a.b")?);
/// assert_eq!(Path::parse(b"caf\xe9")?.to_string(), "caf\\xe9");
/// assert!(Path::parse("a//b").is_err());
/// # Ok::<(), covalence_cas_vfs::Error>(())
/// ```
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Path {
    key: Bytes,
}

impl Path {
    /// Internal change-map key of a directory's timestamp, ordered before its children.
    pub(crate) fn times_key(&self) -> Self {
        self.child(b"")
    }

    /// Read a change-map key, returning its public path and whether it names directory times.
    pub(crate) fn from_change_key(
        key: Bytes,
        profile: crate::Profile,
    ) -> Result<(Self, bool), Error> {
        if profile.has_timestamps() {
            if key.is_empty() {
                return Ok((Self::root(), true));
            }
            if key.last() == Some(&SEPARATOR) && key.len() > 1 {
                let dir = Self::from_key(key.slice(..key.len() - 1))?;
                return Ok((dir, true));
            }
        }
        let path = Self::from_key(key)?;
        check_name(path.name().unwrap_or_default())?;
        Ok((path, false))
    }

    /// The root path, which has no names.
    pub fn root() -> Self {
        Self::default()
    }

    /// The path whose names are `path` split at each `/`.
    ///
    /// Fails with [`Error::Name`] if a part is not a name, so for the empty
    /// string too: the root path is [`Path::root`].
    pub fn parse(path: impl AsRef<[u8]>) -> Result<Self, Error> {
        Self::from_names(path.as_ref().split(|&byte| byte == b'/'))
    }

    /// The path with these names, or [`Error::Name`] if one is not a name.
    pub fn from_names<N: AsRef<[u8]>>(names: impl IntoIterator<Item = N>) -> Result<Self, Error> {
        let mut key = Vec::new();
        for (i, name) in names.into_iter().enumerate() {
            check_name(name.as_ref())?;
            if i > 0 {
                key.push(SEPARATOR);
            }
            key.extend_from_slice(name.as_ref());
        }
        Ok(Path { key: key.into() })
    }

    /// The path with key `key`, or [`Error::Name`] if a part of it is not a
    /// name. The empty key is the root path.
    pub fn from_key(key: impl Into<Bytes>) -> Result<Self, Error> {
        let path = Path { key: key.into() };
        path.names().try_for_each(check_name)?;
        Ok(path)
    }

    /// The key: the names joined by `0x00`.
    pub fn key(&self) -> &Bytes {
        &self.key
    }

    /// Whether this is the root path.
    pub fn is_root(&self) -> bool {
        self.key.is_empty()
    }

    /// The names, from the root down.
    pub fn names(&self) -> impl DoubleEndedIterator<Item = &[u8]> {
        let names = (!self.is_root()).then(|| self.key.split(|&byte| byte == SEPARATOR));
        names.into_iter().flatten()
    }

    /// The number of names.
    pub fn depth(&self) -> usize {
        self.names().count()
    }

    /// The last name, or `None` for the root path.
    pub fn name(&self) -> Option<&[u8]> {
        self.names().next_back()
    }

    /// The path without its last name, or `None` for the root path.
    pub fn parent(&self) -> Option<Path> {
        let name = self.name()?;
        let len = self.key.len() - name.len();
        Some(Path {
            key: self.key.slice(..len.saturating_sub(1)),
        })
    }

    /// This path with `name` added, or [`Error::Name`] if it is not a name.
    pub fn join(&self, name: impl AsRef<[u8]>) -> Result<Path, Error> {
        check_name(name.as_ref())?;
        Ok(self.child(name.as_ref()))
    }

    /// This path with `name`, which is a name, added.
    pub(crate) fn child(&self, name: &[u8]) -> Path {
        let mut key = Vec::with_capacity(self.key.len() + 1 + name.len());
        if !self.is_root() {
            key.extend_from_slice(&self.key);
            key.push(SEPARATOR);
        }
        key.extend_from_slice(name);
        Path { key: key.into() }
    }

    /// Whether this path is `ancestor` or lies under it.
    pub fn starts_with(&self, ancestor: &Path) -> bool {
        self == ancestor || self.is_under(ancestor)
    }

    /// Whether this path lies under `ancestor`, and is not `ancestor` itself.
    pub fn is_under(&self, ancestor: &Path) -> bool {
        if ancestor.is_root() {
            return !self.is_root();
        }
        self.key
            .strip_prefix(&ancestor.key[..])
            .is_some_and(|rest| rest.first() == Some(&SEPARATOR))
    }

    /// The names joined by `/`, as bytes.
    pub fn to_slash(&self) -> Vec<u8> {
        let mut bytes = self.key.to_vec();
        for byte in &mut bytes {
            if *byte == SEPARATOR {
                *byte = b'/';
            }
        }
        bytes
    }
}

impl fmt::Display for Path {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in self.to_slash() {
            match byte {
                b'\\' => f.write_str("\\x5c")?,
                0x20..=0x7e => write!(f, "{}", byte as char)?,
                _ => write!(f, "\\x{byte:02x}")?,
            }
        }
        Ok(())
    }
}

impl fmt::Debug for Path {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Path({self})")
    }
}
