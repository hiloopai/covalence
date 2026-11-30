use std::{collections::HashMap, io, sync::Arc};

use covalence_cas_vfs::Path;
use covalence_lib_data::Bytes;

use super::{Resolved, errno};
use crate::backend::{Inode, UNKNOWN_INODE};

// Cap the retained records independently of the number of kernel references.
const RESOLVED_SLOTS: usize = (12 << 20) / (size_of::<Resolved>() + 2 * size_of::<usize>());

pub(super) struct Identity {
    pub(super) path: Path,
    pub(super) resolved: Option<Arc<Resolved>>,
    lookups: u64,
    opens: u64,
}

enum Occupant {
    Live(Identity),
    // Use the vacant slot itself as a link, so FORGET need not allocate.
    Free(Option<usize>),
    Retired,
}

struct Slot {
    generation: u64,
    occupant: Occupant,
}

pub(super) struct Inodes {
    slots: Vec<Slot>,
    numbers: HashMap<Bytes, usize>,
    free: Option<usize>,
    key_bytes: usize,
    resolved_count: usize,
    pub(super) limit_paths: usize,
    pub(super) limit_bytes: usize,
}

fn index(ino: Inode) -> Option<usize> {
    usize::try_from(ino.checked_sub(1)?).ok()
}

impl Inodes {
    pub(super) fn new(limit_paths: usize, limit_bytes: usize) -> Self {
        Self {
            slots: vec![Slot {
                generation: 1,
                occupant: Occupant::Live(Identity {
                    path: Path::root(),
                    resolved: None,
                    lookups: 0,
                    opens: 0,
                }),
            }],
            numbers: HashMap::from([(Bytes::new(), 0)]),
            free: None,
            key_bytes: 0,
            resolved_count: 0,
            limit_paths,
            limit_bytes,
        }
    }

    pub(super) fn path(&self, ino: Inode) -> io::Result<(Path, u64)> {
        let (identity, generation) = self.identity(ino)?;
        Ok((identity.path.clone(), generation))
    }

    pub(super) fn identity(&self, ino: Inode) -> io::Result<(&Identity, u64)> {
        if let Some(slot) = index(ino).and_then(|i| self.slots.get(i))
            && let Occupant::Live(identity) = &slot.occupant
        {
            return Ok((identity, slot.generation));
        }
        Err(errno(libc::ESTALE))
    }

    pub(super) fn hint(&self, path: &Path) -> (Inode, u64) {
        self.numbers
            .get(path.key())
            .map_or((UNKNOWN_INODE, 0), |&i| {
                (i as Inode + 1, self.slots[i].generation)
            })
    }

    pub(super) fn named(&self, key: &[u8]) -> Option<(Path, Arc<Resolved>)> {
        let &i = self.numbers.get(key)?;
        let Occupant::Live(identity) = &self.slots[i].occupant else {
            unreachable!("path index must point to a live slot");
        };
        Some((identity.path.clone(), identity.resolved.as_ref()?.clone()))
    }

    pub(super) fn lookup(
        &mut self,
        path: Path,
        resolved: Option<Resolved>,
    ) -> io::Result<(Inode, u64)> {
        if let Some(&i) = self.numbers.get(path.key()) {
            let slot = &mut self.slots[i];
            let Occupant::Live(identity) = &mut slot.occupant else {
                unreachable!("path index must point to a live slot");
            };
            identity.lookups = identity
                .lookups
                .checked_add(1)
                .ok_or_else(|| errno(libc::EOVERFLOW))?;
            if identity.resolved.is_none() && self.resolved_count < RESOLVED_SLOTS {
                identity.resolved = resolved.map(Arc::new);
                self.resolved_count += usize::from(identity.resolved.is_some());
            }
            return Ok((i as Inode + 1, slot.generation));
        }
        let bytes = self
            .key_bytes
            .checked_add(path.key().len())
            .ok_or_else(|| errno(libc::ENOSPC))?;
        if bytes > self.limit_bytes || (self.free.is_none() && self.slots.len() == self.limit_paths)
        {
            return Err(errno(libc::ENOSPC));
        }
        self.numbers
            .try_reserve(1)
            .map_err(|_| errno(libc::ENOMEM))?;
        if self.free.is_none() {
            self.slots.try_reserve(1).map_err(|_| errno(libc::ENOMEM))?;
        }
        let resolved = resolved
            .filter(|_| self.resolved_count < RESOLVED_SLOTS)
            .map(Arc::new);
        self.resolved_count += usize::from(resolved.is_some());
        let key = path.key().clone();
        let occupant = Occupant::Live(Identity {
            path,
            resolved,
            lookups: 1,
            opens: 0,
        });
        let (i, generation) = if let Some(i) = self.free {
            let slot = &mut self.slots[i];
            let Occupant::Free(next) = slot.occupant else {
                unreachable!("free list must point to a vacant slot");
            };
            self.free = next;
            // Slots at u64::MAX are retired, never linked into the free list.
            slot.generation += 1;
            slot.occupant = occupant;
            (i, slot.generation)
        } else {
            let i = self.slots.len();
            self.slots.push(Slot {
                generation: 1,
                occupant,
            });
            (i, 1)
        };
        self.numbers.insert(key, i);
        self.key_bytes = bytes;
        Ok((i as Inode + 1, generation))
    }

    pub(super) fn open(&mut self, ino: Inode, generation: u64) -> io::Result<()> {
        if let Some(slot) = index(ino).and_then(|i| self.slots.get_mut(i))
            && slot.generation == generation
            && let Occupant::Live(identity) = &mut slot.occupant
        {
            identity.opens = identity
                .opens
                .checked_add(1)
                .ok_or_else(|| errno(libc::EOVERFLOW))?;
            return Ok(());
        }
        Err(errno(libc::ESTALE))
    }

    pub(super) fn forget(&mut self, ino: Inode, count: u64) {
        self.release(ino, count, 0);
    }

    pub(super) fn close(&mut self, ino: Inode) {
        self.release(ino, 0, 1);
    }

    fn release(&mut self, ino: Inode, lookups: u64, opens: u64) {
        let Some(i) = index(ino) else { return };
        let Some(slot) = self.slots.get_mut(i) else {
            return;
        };
        let Occupant::Live(identity) = &mut slot.occupant else {
            return;
        };
        identity.lookups = identity.lookups.saturating_sub(lookups);
        identity.opens = identity.opens.saturating_sub(opens);
        if i != 0 && identity.lookups == 0 && identity.opens == 0 {
            self.key_bytes -= identity.path.key().len();
            self.resolved_count -= usize::from(identity.resolved.is_some());
            self.numbers.remove(identity.path.key());
            slot.occupant = if slot.generation == u64::MAX {
                Occupant::Retired
            } else {
                Occupant::Free(self.free.replace(i))
            };
        }
    }
}

#[cfg(test)]
mod tests;
