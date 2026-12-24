use std::{
    collections::BTreeMap,
    num::NonZeroUsize,
    ops::Bound,
    sync::{Mutex, MutexGuard, PoisonError},
};

use crate::{
    Error, Head, Refs,
    cell::{Cell, Write, writes},
    check_name,
};

/// Refs in memory, lost when this is dropped.
///
/// Deleted names keep a few bytes each, so that no version is used twice.
pub struct MemoryRefs {
    epoch: u64,
    cells: Mutex<BTreeMap<String, Cell>>,
}

impl Default for MemoryRefs {
    fn default() -> Self {
        Self {
            epoch: covalence_lib_rand::random(),
            cells: Mutex::default(),
        }
    }
}

impl MemoryRefs {
    fn cells(&self) -> MutexGuard<'_, BTreeMap<String, Cell>> {
        // Every change is one insert, so a panic cannot leave half of one.
        self.cells.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn write(&self, name: &str, write: Write) -> Result<Cell, Error> {
        check_name(name)?;
        let mut cells = self.cells();
        let cell = cells.get(name).copied();
        let next = write.apply(cell.unwrap_or_else(|| Cell::missing(self.epoch)))?;
        cells.insert(name.into(), next);
        Ok(next)
    }
}

impl Refs for MemoryRefs {
    fn get(&self, name: &str) -> Result<Option<Head>, Error> {
        check_name(name)?;
        Ok(self.cells().get(name).and_then(|cell| cell.head()))
    }

    writes!();

    fn list(
        &self,
        prefix: &str,
        after: &str,
        limit: NonZeroUsize,
    ) -> Result<Vec<(String, Head)>, Error> {
        let from = if after < prefix {
            Bound::Included(prefix)
        } else {
            Bound::Excluded(after)
        };
        let cells = self.cells();
        Ok(cells
            .range::<str, _>((from, Bound::Unbounded))
            .take_while(|(name, _)| name.starts_with(prefix))
            .filter_map(|(name, cell)| Some((name.clone(), cell.head()?)))
            .take(limit.get())
            .collect())
    }
}
