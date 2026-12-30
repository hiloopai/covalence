//! Compact keys for already validated Lake artifact names. The full suffix
//! includes every dot and can be empty. Only downloads ignore it.

use crate::{error::Result, mapping};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fmt::Write,
    fs, io,
    path::Path,
    sync::Arc,
};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct LakeName<'a> {
    pub hash: u64,
    pub suffix: &'a str,
}
impl<'a> LakeName<'a> {
    pub fn split(name: &'a str) -> Self {
        let (hash, suffix) = name.split_at(16);
        Self {
            hash: mapping::hash_value(hash),
            suffix,
        }
    }
}

// Bound the number of tables even when every file has a custom suffix.
// Never evict a suffix: a key always follows the same path.
pub(crate) const GROUPS: usize = 32;
#[derive(Debug)]
pub(crate) struct SuffixMap<V> {
    groups: BTreeMap<Arc<str>, HashMap<u64, V>>,
    other: HashMap<Box<str>, V>,
}
impl<V> Default for SuffixMap<V> {
    fn default() -> Self {
        Self {
            groups: BTreeMap::new(),
            other: HashMap::new(),
        }
    }
}
impl<V: Copy> SuffixMap<V> {
    pub fn len(&self) -> usize {
        self.groups.values().map(HashMap::len).sum::<usize>() + self.other.len()
    }

    pub fn get(&self, name: &str) -> Option<V> {
        let key = LakeName::split(name);
        match self.groups.get(key.suffix) {
            Some(group) => group.get(&key.hash),
            None => self.other.get(name),
        }
        .copied()
    }
    pub fn insert(&mut self, name: &str, value: V) -> Option<V> {
        let key = LakeName::split(name);
        if let Some(group) = self.groups.get_mut(key.suffix) {
            group.insert(key.hash, value)
        } else if self.groups.len() < GROUPS {
            self.groups
                .entry(key.suffix.into())
                .or_default()
                .insert(key.hash, value)
        } else {
            self.other.insert(name.into(), value)
        }
    }
    pub fn remove(&mut self, name: &str) {
        let key = LakeName::split(name);
        match self.groups.get_mut(key.suffix) {
            Some(group) => group.remove(&key.hash),
            None => self.other.remove(name),
        };
    }
    pub fn retain(&mut self, keep: impl Fn(LakeName) -> bool) {
        for (suffix, group) in &mut self.groups {
            group.retain(|&hash, _| keep(LakeName { hash, suffix }));
        }
        self.other.retain(|name, _| keep(LakeName::split(name)));
    }
    pub fn merge(&mut self, other: Self) {
        for (suffix, group) in other.groups {
            if self.groups.len() < GROUPS || self.groups.contains_key(&suffix) {
                self.groups.entry(suffix).or_default().extend(group);
            } else {
                self.other.extend(
                    group
                        .into_iter()
                        .map(|(hash, v)| (format!("{hash:016x}{suffix}").into(), v)),
                );
            }
        }
        for (name, v) in other.other {
            self.insert(&name, v);
        }
    }
    pub fn entries(self) -> impl Iterator<Item = (u64, Arc<str>, V)> {
        self.groups
            .into_iter()
            .flat_map(|(suffix, group)| {
                group
                    .into_iter()
                    .map(move |(hash, v)| (hash, suffix.clone(), v))
            })
            .chain(self.other.into_iter().map(|(name, v)| {
                let key = LakeName::split(&name);
                (key.hash, key.suffix.into(), v)
            }))
    }
    // Fixed-width lowercase hex sorts numerically. Drain each group as we
    // build the sort buffer; borrow the suffixes until the last visit.
    pub fn visit(mut self, mut visit: impl FnMut(&str, V) -> Result<()>) -> Result<()> {
        let mut keys = Vec::with_capacity(self.len());
        for (suffix, group) in &mut self.groups {
            keys.extend(
                std::mem::take(group)
                    .into_iter()
                    .map(|(hash, v)| (LakeName { hash, suffix }, v)),
            );
        }
        keys.extend(
            self.other
                .iter()
                .map(|(name, &v)| (LakeName::split(name), v)),
        );
        keys.sort_unstable_by_key(|(key, _)| *key);
        let mut name = String::new();
        for (LakeName { hash, suffix }, v) in keys {
            name.clear();
            write!(name, "{hash:016x}{suffix}").expect("write to String");
            visit(&name, v)?;
        }
        Ok(())
    }
}

/// A bounded negative filter only. An incomplete or ambiguous listing
/// cannot rule out any files, and a hit still needs a full name check.
pub(crate) fn local_hashes(directory: &Path, limit: usize) -> Option<HashSet<u64>> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Some(HashSet::new()),
        Err(_) => return None,
    };
    let mut hashes = HashSet::new();
    for (i, entry) in entries.enumerate() {
        if i == limit {
            return None;
        }
        let name = entry.ok()?.file_name();
        if !name.is_ascii() {
            return None;
        }
        // Accept uppercase hex as well for case-insensitive volumes.
        if let Some(prefix) = name.to_str()?.get(..16)
            && let Ok(hash) = u64::from_str_radix(prefix, 16)
        {
            hashes.insert(hash);
        }
    }
    Some(hashes)
}
