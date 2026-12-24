//! The state of one name and the rule for changing it, shared by every store.
//!
//! A store supplies only an atomic read and replacement of a [`Cell`]. This is
//! `Cell` and `commit` of `RefLaws.lean`, for a batch of one command.

use crate::{Error, Head, Root, Version};

/// Generations fit the signed 64-bit integers that SQLite and DRISL store.
const LAST: u64 = i64::MAX as u64;

/// A name's root and version. The version outlives the root, so that a name
/// that is created again never repeats one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Cell {
    pub(crate) root: Option<Root>,
    pub(crate) version: Version,
}

impl Cell {
    /// The cell of a name that was never written.
    pub(crate) fn missing(epoch: u64) -> Self {
        Self {
            root: None,
            version: Version {
                epoch,
                generation: 0,
            },
        }
    }

    pub(crate) fn head(self) -> Option<Head> {
        self.root.map(|root| Head {
            root,
            version: self.version,
        })
    }
}

/// A condition on a cell and the root it gets if the condition holds.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Write {
    Create(Root),
    Swap(Version, Root),
    Delete(Version),
}

impl Write {
    pub(crate) fn apply(self, cell: Cell) -> Result<Cell, Error> {
        let current = cell.head();
        let (expected, root) = match self {
            Self::Create(root) => (None, Some(root)),
            Self::Swap(expected, root) => (Some(expected), Some(root)),
            Self::Delete(expected) => (Some(expected), None),
        };
        if current.map(|head| head.version) != expected {
            return Err(Error::Conflict { current });
        }
        if cell.version.generation >= LAST {
            return Err(Error::Exhausted);
        }
        Ok(Cell {
            root,
            version: Version {
                generation: cell.version.generation + 1,
                ..cell.version
            },
        })
    }
}

/// The write methods of [`Refs`](crate::Refs), over an inherent
/// `write(&self, name: &str, write: Write) -> Result<Cell, Error>`.
macro_rules! writes {
    () => {
        fn create(&self, name: &str, root: $crate::Root) -> Result<$crate::Head, $crate::Error> {
            let cell = self.write(name, $crate::cell::Write::Create(root))?;
            Ok(cell.head().expect("a created ref has a root"))
        }

        fn compare_and_swap(
            &self,
            name: &str,
            expected: $crate::Version,
            root: $crate::Root,
        ) -> Result<$crate::Head, $crate::Error> {
            let cell = self.write(name, $crate::cell::Write::Swap(expected, root))?;
            Ok(cell.head().expect("a moved ref has a root"))
        }

        fn delete(&self, name: &str, expected: $crate::Version) -> Result<(), $crate::Error> {
            self.write(name, $crate::cell::Write::Delete(expected))?;
            Ok(())
        }
    };
}
pub(crate) use writes;

#[cfg(test)]
mod tests {
    use covalence_lib_cid::{Codec, HashFn};

    use super::*;

    #[test]
    fn the_last_version_cannot_be_replaced() {
        let root = Root::of(Codec::Raw, HashFn::Blake3, b"root");
        let mut cell = Cell::missing(1);
        cell.version.generation = LAST - 1;
        let last = Write::Create(root).apply(cell).unwrap();
        assert_eq!(last.version.generation, LAST);
        for write in [Write::Swap(last.version, root), Write::Delete(last.version)] {
            assert!(matches!(write.apply(last), Err(Error::Exhausted)));
        }
    }
}
