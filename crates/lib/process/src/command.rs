use covalence_lib_error::snafu::Snafu;
use covalence_lib_serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fmt, str::FromStr};

/// An invalid path or command.
#[derive(Debug, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[non_exhaustive]
pub enum Error {
    /// An invalid relative workspace name.
    #[snafu(display("expected a relative path of plain names"))]
    Name,
    /// An invalid absolute work path.
    #[snafu(display("expected an absolute path of plain names"))]
    Path,
    /// The executable is missing or empty.
    #[snafu(display("expected a program"))]
    NoProgram,
    /// The program or an argument contains NUL.
    #[snafu(display("NUL in command"))]
    Nul,
}

/// A path of plain names relative to a working directory.
///
/// - Names are nonempty, at most 255 bytes, and not `.` or `..`.
/// - Backslashes and control characters are rejected.
/// - The whole path is at most 4,096 bytes.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(crate = "covalence_lib_serde::serde", try_from = "String")]
pub struct RelativeName(String);

impl RelativeName {
    /// The path text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

fn segments(path: &str) -> bool {
    path.len() <= 4096
        && path.split('/').all(|name| {
            !matches!(name, "" | "." | "..")
                && name.len() <= 255
                && !name.contains(|c: char| c == '\\' || c.is_control())
        })
}

impl FromStr for RelativeName {
    type Err = Error;

    fn from_str(path: &str) -> Result<Self, Error> {
        if segments(path) {
            Ok(Self(path.into()))
        } else {
            Err(Error::Name)
        }
    }
}

impl fmt::Display for RelativeName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl TryFrom<String> for RelativeName {
    type Error = Error;
    fn try_from(text: String) -> Result<Self, Error> {
        text.parse()
    }
}

impl std::borrow::Borrow<str> for RelativeName {
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

/// An absolute working path beginning with `/`.
///
/// The names follow the rules of [`RelativeName`],
/// so the path has no `..` and no trailing slash.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(crate = "covalence_lib_serde::serde", try_from = "String")]
pub struct AbsolutePath(String);

impl AbsolutePath {
    /// The path text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for AbsolutePath {
    type Err = Error;

    fn from_str(path: &str) -> Result<Self, Error> {
        match path.strip_prefix('/') {
            Some(rest) if rest.is_empty() || segments(rest) => Ok(Self(path.into())),
            _ => Err(Error::Path),
        }
    }
}

impl fmt::Display for AbsolutePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// A program and its arguments. No shell reads them.
///
/// The program is not empty, and no part contains NUL.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(crate = "covalence_lib_serde::serde", try_from = "Vec<String>")]
pub struct Argv(Vec<String>);

impl Argv {
    /// Check the program and its arguments.
    pub fn new(argv: impl IntoIterator<Item = impl Into<String>>) -> Result<Self, Error> {
        let argv: Vec<String> = argv.into_iter().map(Into::into).collect();
        if argv.first().is_none_or(String::is_empty) {
            return Err(Error::NoProgram);
        }
        if argv.iter().any(|part| part.contains('\0')) {
            return Err(Error::Nul);
        }
        Ok(Self(argv))
    }

    /// The program.
    pub fn program(&self) -> &str {
        &self.0[0]
    }

    /// The arguments after the program.
    pub fn args(&self) -> &[String] {
        &self.0[1..]
    }
}

/// A program to run with explicit environment grants.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Command {
    /// The program and its arguments.
    pub argv: Argv,
    /// The working directory, or `None` for the provider’s default.
    pub cwd: Option<AbsolutePath>,
    /// Variables to set. The provider's own environment is never inherited.
    pub env: BTreeMap<String, String>,
}

impl Command {
    /// Use the default working directory and grant no environment variables.
    pub fn new(argv: Argv) -> Self {
        Self {
            argv,
            cwd: None,
            env: BTreeMap::new(),
        }
    }
}

impl TryFrom<String> for AbsolutePath {
    type Error = Error;
    fn try_from(text: String) -> Result<Self, Error> {
        text.parse()
    }
}

impl TryFrom<Vec<String>> for Argv {
    type Error = Error;
    fn try_from(parts: Vec<String>) -> Result<Self, Error> {
        Self::new(parts)
    }
}
