use std::{fmt, str::FromStr};

use covalence_lib_error::snafu::ensure;

use crate::{Digest, Error, NameSnafu, ReferenceSnafu, TagSnafu};

/// The longest [`Name`], in bytes.
///
/// The distribution spec sets no limit on a name alone. It notes that many
/// clients limit the registry host and port, `/` and the name together to
/// 255 characters, so those clients take shorter names than this.
pub const MAX_NAME_LEN: usize = 255;

/// The longest [`Tag`], in bytes, as the distribution spec limits it.
pub const MAX_TAG_LEN: usize = 128;

/// A repository name, such as `library/ubuntu`: `/`-separated components of
/// `[a-z0-9]+`, joined within by `.`, `_`, `__` or dashes. This is the
/// grammar of distribution spec v1.1 and Docker references, a superset of
/// distribution spec v1.0's single `.`, `_` or `-`.
///
/// ```
/// use covalence_oci_spec::Name;
///
/// assert!("library/ubuntu".parse::<Name>().is_ok());
/// assert!("a__b/c--d".parse::<Name>().is_ok());
/// assert!("Library/ubuntu".parse::<Name>().is_err());
/// assert!("a___b".parse::<Name>().is_err());
/// ```
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Name(String);

/// A tag: up to 128 letters, digits, `_`, `.` and `-`, not starting with `.`
/// or `-`.
///
/// ```
/// use covalence_oci_spec::Tag;
///
/// assert!("v1.0_rc-2".parse::<Tag>().is_ok());
/// assert!(".hidden".parse::<Tag>().is_err());
/// assert!("x".repeat(129).parse::<Tag>().is_err());
/// ```
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Tag(String);

/// What a manifest is asked for by: a tag or a digest.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Reference {
    /// A tag.
    Tag(Tag),
    /// A manifest's digest.
    Digest(Digest),
}

/// An image reference, `name[:tag][@digest]`, without a registry host.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ImageReference {
    /// The repository.
    pub name: Name,
    /// The tag, if any.
    pub tag: Option<Tag>,
    /// The digest, if any; it decides over the tag.
    pub digest: Option<Digest>,
}

impl Name {
    /// The name as text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Tag {
    /// The tag as text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Reference {
    /// The reference as text.
    pub fn as_str(&self) -> &str {
        match self {
            Reference::Tag(tag) => tag.as_str(),
            Reference::Digest(digest) => digest.as_str(),
        }
    }
}

impl ImageReference {
    /// The tag or digest to fetch the manifest by: the digest if any.
    pub fn reference(&self) -> Option<Reference> {
        match (&self.digest, &self.tag) {
            (Some(digest), _) => Some(Reference::Digest(digest.clone())),
            (None, Some(tag)) => Some(Reference::Tag(tag.clone())),
            (None, None) => None,
        }
    }
}

/// Whether `component` is `[a-z0-9]+` runs joined by `.`, `_`, `__` or dashes.
fn component(component: &str) -> bool {
    let alnum = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
    component.starts_with(alnum)
        && component.ends_with(alnum)
        && component
            .split(alnum)
            .all(|sep| matches!(sep, "" | "." | "_" | "__") || sep.bytes().all(|b| b == b'-'))
}

impl FromStr for Name {
    type Err = Error;

    fn from_str(name: &str) -> Result<Self, Error> {
        ensure!(
            name.len() <= MAX_NAME_LEN && name.split('/').all(component),
            NameSnafu { name }
        );
        Ok(Name(name.to_owned()))
    }
}

impl FromStr for Tag {
    type Err = Error;

    fn from_str(tag: &str) -> Result<Self, Error> {
        let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
        ensure!(
            tag.len() <= MAX_TAG_LEN
                && tag.bytes().next().is_some_and(word)
                && tag.bytes().all(|b| word(b) || b == b'.' || b == b'-'),
            TagSnafu { tag }
        );
        Ok(Tag(tag.to_owned()))
    }
}

/// A digest if it has a `:`, else a tag.
impl FromStr for Reference {
    type Err = Error;

    fn from_str(text: &str) -> Result<Self, Error> {
        Ok(if text.contains(':') {
            Reference::Digest(text.parse()?)
        } else {
            Reference::Tag(text.parse()?)
        })
    }
}

impl FromStr for ImageReference {
    type Err = Error;

    fn from_str(text: &str) -> Result<Self, Error> {
        let invalid = |_| ReferenceSnafu { reference: text }.build();
        let (rest, digest) = match text.split_once('@') {
            Some((rest, digest)) => (rest, Some(digest.parse().map_err(invalid)?)),
            None => (text, None),
        };
        let (name, tag) = match rest.split_once(':') {
            Some((name, tag)) => (name, Some(tag.parse().map_err(invalid)?)),
            None => (rest, None),
        };
        Ok(ImageReference {
            name: name.parse().map_err(invalid)?,
            tag,
            digest,
        })
    }
}

impl fmt::Display for ImageReference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.name)?;
        if let Some(tag) = &self.tag {
            write!(f, ":{tag}")?;
        }
        if let Some(digest) = &self.digest {
            write!(f, "@{digest}")?;
        }
        Ok(())
    }
}

macro_rules! text {
    ($($type:ty),*) => {$(
        impl fmt::Display for $type {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl fmt::Debug for $type {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}({:?})", stringify!($type), self.as_str())
            }
        }
    )*};
}

text!(Name, Tag);

impl fmt::Display for Reference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}
