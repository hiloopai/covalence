//! Per-open, local observations. All access is serialized by `Live`.

use super::{Attr, Bytes, HashMap, Ino};

// Bound bookkeeping even for one-byte reads and verified negative names.
const ENTRIES: usize = 131_072;

pub(super) struct ReadCache {
    pub meta: bool,
    budget: usize,
    held: usize,
    pub names: HashMap<(Ino, Vec<u8>), Option<Attr>>,
    pub attrs: HashMap<Ino, Attr>,
    pub linked: HashMap<Ino, bool>,
    pub ranges: HashMap<(Ino, u64, u32), Bytes>,
}

impl ReadCache {
    pub fn new(meta: bool, budget: usize) -> Self {
        Self {
            meta,
            budget,
            held: 0,
            names: HashMap::new(),
            attrs: HashMap::new(),
            linked: HashMap::new(),
            ranges: HashMap::new(),
        }
    }

    pub fn reset(&mut self) {
        *self = Self::new(self.meta, self.budget);
    }

    pub fn remember<K: std::hash::Hash + Eq, V>(table: &mut HashMap<K, V>, key: K, value: V) {
        if table.len() == ENTRIES {
            table.clear();
        }
        table.insert(key, value);
    }

    pub fn range(&mut self, key: (Ino, u64, u32), value: &Bytes) {
        if value.is_empty() || value.len() > self.budget {
            return;
        }
        if self.held > self.budget - value.len() || self.ranges.len() == ENTRIES {
            self.ranges.clear();
            self.held = 0;
        }
        self.held += value.len();
        self.ranges.insert(key, value.clone());
    }
}
