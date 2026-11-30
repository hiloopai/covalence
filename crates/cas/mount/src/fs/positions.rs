//! An offset identifies a block of 128 names and an ordinal within it.
//! Remember the exclusive raw-name lower bound once per visited block, not
//! every name. Re-reading from any issued position reuses its block. Across
//! an edit, a recent raw name can start a new chain at its exact boundary.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use super::{Backend, Errno, Inode, Node, PAGE, ROOT, Result, component};

#[derive(Default)]
pub(super) struct Positions {
    recent: VecDeque<(u64, Vec<u8>)>,
    version: Option<u64>,
    // IDs below `base` cannot be reused, even after restart at offset zero.
    base: u64,
    blocks: Vec<(Arc<[u8]>, usize)>,
    by_anchor: HashMap<Arc<[u8]>, usize>,
}

impl Positions {
    fn block(&mut self, anchor: &[u8]) -> Result<usize> {
        if let Some(&index) = self.by_anchor.get(anchor) {
            return Ok(index);
        }
        let index = self.blocks.len();
        if self.base + index as u64 >= (i64::MAX as u64 - 2) / PAGE as u64 {
            return Err(Errno::EOVERFLOW);
        }
        let anchor = Arc::<[u8]>::from(anchor);
        self.blocks.push((anchor.clone(), 0));
        self.by_anchor.insert(anchor, index);
        Ok(index)
    }

    pub(super) fn list(
        &mut self,
        backend: &dyn Backend,
        ino: Inode,
        offset: u64,
        mut emit: impl FnMut(Node, u64, &[u8]) -> bool,
    ) -> Result<()> {
        let position = offset.checked_sub(3).and_then(|n| {
            let block = usize::try_from((n / PAGE as u64).checked_sub(self.base)?).ok()?;
            let count = (n % PAGE as u64) as usize + 1;
            (count <= self.blocks.get(block)?.1).then_some((block, count))
        });
        let recent = self.recent.iter().rev().find(|(id, _)| *id == offset);
        let (lower, skip, expected) = if offset <= 2 {
            (&[][..], 0, None)
        } else if let Some((_, name)) = recent {
            (name.as_slice(), 0, None)
        } else if let Some((block, count)) = position {
            (self.blocks[block].0.as_ref(), count, self.version)
        } else {
            return Err(Errno::ESTALE);
        };
        let page = backend.directory_page(
            ino,
            (!lower.is_empty()).then_some(lower),
            PAGE + skip,
            expected,
        )?;
        if expected.is_some() && page.version != expected
            || !(skip..=PAGE + skip).contains(&page.entries.len())
        {
            return Err(Errno::EIO);
        }
        let mut previous = lower;
        for (name, node) in &page.entries {
            component(name).map_err(|_| Errno::EIO)?;
            if previous >= name.as_slice() || node.ino <= ROOT {
                return Err(Errno::EIO);
            }
            previous = name;
        }
        let mut anchor = if skip == 0 {
            lower
        } else {
            &page.entries[skip - 1].0
        }
        .to_vec();
        let mut continuation = position;
        if self.version != page.version || page.version.is_none() {
            self.base += self.blocks.len() as u64;
            self.blocks.clear();
            self.by_anchor.clear();
            self.version = page.version;
            continuation = None;
        }
        for (name, node) in page.entries.into_iter().skip(skip) {
            let (block, index) = match continuation {
                Some((b, i)) if i < PAGE => (b, i),
                _ => (self.block(&anchor)?, 0),
            };
            let cookie = 3 + (self.base + block as u64) * PAGE as u64 + index as u64;
            if emit(node, cookie, &name) {
                break;
            }
            self.blocks[block].1 = self.blocks[block].1.max(index + 1);
            continuation = Some((block, index + 1));
            if index + 1 == PAGE {
                anchor.clone_from(&name);
            }
            if self.recent.len() == PAGE {
                self.recent.pop_front();
            }
            self.recent.push_back((cookie, name));
        }
        Ok(())
    }
}
