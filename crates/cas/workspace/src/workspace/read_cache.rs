//! Per-open, local observations. All access is serialized by `Live`.

use super::{Arc, Attr, Bytes, HashMap, Ino};

// Bound bookkeeping even for one-byte reads and verified negative names.
const ENTRIES: usize = 131_072;

pub(super) struct ReadCache {
    /// Distinguishes a replacement configuration while a read is in flight.
    pub identity: Arc<()>,
    pub meta: bool,
    budget: usize,
    held: usize,
    names: HashMap<Ino, HashMap<Vec<u8>, Option<Ino>>>,
    name_count: usize,
    pub attrs: HashMap<Ino, Attr>,
    pub linked: HashMap<Ino, bool>,
    pub directory_links: HashMap<Ino, u32>,
    ranges: HashMap<Ino, HashMap<(u64, u32), Bytes>>,
    range_count: usize,
}

impl ReadCache {
    pub fn new(meta: bool, budget: usize) -> Self {
        Self {
            identity: Arc::new(()),
            meta,
            budget,
            held: 0,
            names: HashMap::new(),
            name_count: 0,
            attrs: HashMap::new(),
            linked: HashMap::new(),
            directory_links: HashMap::new(),
            ranges: HashMap::new(),
            range_count: 0,
        }
    }

    pub fn reset(&mut self) {
        self.names.clear();
        self.name_count = 0;
        self.attrs.clear();
        self.linked.clear();
        self.directory_links.clear();
        self.ranges.clear();
        self.range_count = 0;
        self.held = 0;
    }

    pub fn name(&self, parent: Ino, name: &[u8]) -> Option<Option<Ino>> {
        self.names.get(&parent)?.get(name).copied()
    }

    pub fn remember_name(&mut self, parent: Ino, name: &[u8], ino: Option<Ino>) {
        if self.name_count == ENTRIES {
            self.names.clear();
            self.name_count = 0;
        }
        if self
            .names
            .entry(parent)
            .or_default()
            .insert(name.to_vec(), ino)
            .is_none()
        {
            self.name_count += 1;
        }
    }

    pub fn binding_changed(&mut self, parent: Ino, name: &[u8]) {
        if let Some(names) = self.names.get_mut(&parent) {
            self.name_count -= usize::from(names.remove(name).is_some());
            if names.is_empty() {
                self.names.remove(&parent);
            }
        }
        self.attrs.remove(&parent);
        self.directory_links.remove(&parent);
    }

    /// Existing descendants can change reachability when a binding is moved or removed.
    pub fn bindings_moved_or_removed(&mut self) {
        self.linked.clear();
        self.directory_links.clear();
    }

    pub fn inode_changed(&mut self, ino: Ino, data: bool) {
        self.attrs.remove(&ino);
        if data && let Some(ranges) = self.ranges.remove(&ino) {
            self.range_count -= ranges.len();
            self.held -= ranges.values().map(Bytes::len).sum::<usize>();
        }
    }

    pub fn remember<K: std::hash::Hash + Eq, V>(table: &mut HashMap<K, V>, key: K, value: V) {
        if table.len() == ENTRIES {
            table.clear();
        }
        table.insert(key, value);
    }

    pub fn range(&self, ino: Ino, offset: u64, size: u32) -> Option<&Bytes> {
        self.ranges.get(&ino)?.get(&(offset, size))
    }

    pub fn remember_range(&mut self, ino: Ino, offset: u64, size: u32, value: &Bytes) {
        if value.is_empty() || value.len() > self.budget || self.range(ino, offset, size).is_some()
        {
            return;
        }
        if self.held > self.budget - value.len() || self.range_count == ENTRIES {
            self.ranges.clear();
            self.range_count = 0;
            self.held = 0;
        }
        self.held += value.len();
        self.ranges
            .entry(ino)
            .or_default()
            .insert((offset, size), value.clone());
        self.range_count += 1;
    }
}
