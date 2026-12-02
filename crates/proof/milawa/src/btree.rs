//! A deterministic in-memory B-tree map for local prover state.
//!
//! [`BTree`] indexes prover state, such as symbols and declaration names, in
//! sorted key order, so iteration never depends on hashing or insertion
//! history. It can be bounded to a maximum number of entries.
//!
//! This is a clean-room textbook B-tree patterned on the BSD-3-Clause
//! CakeML/HOL Jitawa work: no code is taken from it, ACL2, Milawa or Jitawa.

use std::borrow::Borrow;
use std::cmp::Ordering;
use std::fmt;
use std::ops::{Bound, RangeBounds};

/// The minimum degree: a node other than the root has at least
/// `MIN_DEGREE - 1` keys, and every node has at most `2 * MIN_DEGREE - 1`
/// keys, so at most 8 children.
const MIN_DEGREE: usize = 4;
const MIN_KEYS: usize = MIN_DEGREE - 1;
const MAX_KEYS: usize = 2 * MIN_DEGREE - 1;

/// One node: a leaf when it has no children, otherwise it has one more child
/// than keys, and `children[i]` holds the keys between `keys[i - 1]` and
/// `keys[i]`.
#[derive(Debug, Clone)]
struct Node<K, V> {
    keys: Vec<K>,
    vals: Vec<V>,
    children: Vec<Node<K, V>>,
}

/// The effect of inserting into a subtree.
enum Inserted<K, V> {
    /// The key was present; this is its old value.
    Replaced(V),
    /// The key was added and the subtree root still fits.
    Added,
    /// The key was added and the subtree root split around this separator,
    /// with the new right half.
    Split(K, V, Node<K, V>),
}

impl<K: Ord, V> Node<K, V> {
    fn leaf() -> Self {
        Self {
            keys: Vec::new(),
            vals: Vec::new(),
            children: Vec::new(),
        }
    }

    fn is_leaf(&self) -> bool {
        self.children.is_empty()
    }

    fn search<Q>(&self, key: &Q) -> Result<usize, usize>
    where
        K: Borrow<Q>,
        Q: Ord + ?Sized,
    {
        self.keys.binary_search_by(|probe| probe.borrow().cmp(key))
    }

    fn insert(&mut self, key: K, val: V) -> Inserted<K, V> {
        let i = match self.search(&key) {
            Ok(i) => return Inserted::Replaced(std::mem::replace(&mut self.vals[i], val)),
            Err(i) => i,
        };
        if self.is_leaf() {
            self.keys.insert(i, key);
            self.vals.insert(i, val);
        } else {
            match self.children[i].insert(key, val) {
                Inserted::Split(key, val, right) => {
                    self.keys.insert(i, key);
                    self.vals.insert(i, val);
                    self.children.insert(i + 1, right);
                }
                done => return done,
            }
        }
        if self.keys.len() <= MAX_KEYS {
            return Inserted::Added;
        }
        // Split an overfull node of MAX_KEYS + 1 keys around its median.
        let mid = self.keys.len() / 2;
        let keys = self.keys.split_off(mid + 1);
        let vals = self.vals.split_off(mid + 1);
        let children = if self.is_leaf() {
            Vec::new()
        } else {
            self.children.split_off(mid + 1)
        };
        let key = self.keys.pop().expect("an overfull node has a median");
        let val = self.vals.pop().expect("an overfull node has a median");
        Inserted::Split(
            key,
            val,
            Self {
                keys,
                vals,
                children,
            },
        )
    }

    /// Remove `key` from this subtree, leaving this node possibly one key
    /// short of [`MIN_KEYS`] for the parent to repair.
    fn remove<Q>(&mut self, key: &Q) -> Option<(K, V)>
    where
        K: Borrow<Q>,
        Q: Ord + ?Sized,
    {
        match self.search(key) {
            Ok(i) if self.is_leaf() => Some((self.keys.remove(i), self.vals.remove(i))),
            Ok(i) => {
                // Replace the key with its predecessor, the last key of the
                // left subtree.
                let (key, val) = self.children[i].pop_last();
                let old_key = std::mem::replace(&mut self.keys[i], key);
                let old_val = std::mem::replace(&mut self.vals[i], val);
                self.repair(i);
                Some((old_key, old_val))
            }
            Err(_) if self.is_leaf() => None,
            Err(i) => {
                let removed = self.children[i].remove(key)?;
                self.repair(i);
                Some(removed)
            }
        }
    }

    fn pop_last(&mut self) -> (K, V) {
        if self.is_leaf() {
            let key = self.keys.pop().expect("a non-root node has keys");
            let val = self.vals.pop().expect("a non-root node has keys");
            return (key, val);
        }
        let last = self.children.len() - 1;
        let popped = self.children[last].pop_last();
        self.repair(last);
        popped
    }

    /// Bring `children[i]` back to at least [`MIN_KEYS`] keys by borrowing
    /// from a sibling or merging with one.
    fn repair(&mut self, i: usize) {
        if self.children[i].keys.len() >= MIN_KEYS {
            return;
        }
        if i > 0 && self.children[i - 1].keys.len() > MIN_KEYS {
            // Rotate right: the left sibling's last key moves up and the
            // separator moves down.
            let (left, right) = self.children.split_at_mut(i);
            let (left, child) = (&mut left[i - 1], &mut right[0]);
            let key = left.keys.pop().expect("the sibling has spare keys");
            let val = left.vals.pop().expect("the sibling has spare keys");
            child
                .keys
                .insert(0, std::mem::replace(&mut self.keys[i - 1], key));
            child
                .vals
                .insert(0, std::mem::replace(&mut self.vals[i - 1], val));
            if let Some(grandchild) = left.children.pop() {
                child.children.insert(0, grandchild);
            }
        } else if i + 1 < self.children.len() && self.children[i + 1].keys.len() > MIN_KEYS {
            // Rotate left: the right sibling's first key moves up and the
            // separator moves down.
            let (left, right) = self.children.split_at_mut(i + 1);
            let (child, right) = (&mut left[i], &mut right[0]);
            let key = right.keys.remove(0);
            let val = right.vals.remove(0);
            child.keys.push(std::mem::replace(&mut self.keys[i], key));
            child.vals.push(std::mem::replace(&mut self.vals[i], val));
            if !right.is_leaf() {
                child.children.push(right.children.remove(0));
            }
        } else if i > 0 {
            self.merge(i - 1);
        } else {
            self.merge(i);
        }
    }

    /// Merge `children[i + 1]` and the separator `keys[i]` into `children[i]`.
    fn merge(&mut self, i: usize) {
        let right = self.children.remove(i + 1);
        let key = self.keys.remove(i);
        let val = self.vals.remove(i);
        let left = &mut self.children[i];
        left.keys.push(key);
        left.vals.push(val);
        left.keys.extend(right.keys);
        left.vals.extend(right.vals);
        left.children.extend(right.children);
    }
}

/// A sorted map backed by a B-tree, with an optional limit on its length.
///
/// - Keys are kept in ascending [`Ord`] order, so iteration and range queries
///   are deterministic.
/// - Each node holds at most 7 keys; every leaf is at the same depth, so
///   lookups, insertions and removals take time logarithmic in the length.
/// - A tree made with [`BTree::with_capacity_limit`] refuses new keys once
///   full; replacing the value of an existing key is always allowed.
///
/// ```
/// use covalence_proof_milawa::BTree;
/// let mut names = BTree::new();
/// for name in ["CAR", "CONS", "APPEND", "CDR"] {
///     names.insert(name, name.len());
/// }
/// assert_eq!(names.insert("CONS", 0), Some(4));
/// let keys: Vec<_> = names.iter().map(|(k, _)| *k).collect();
/// assert_eq!(keys, ["APPEND", "CAR", "CDR", "CONS"]);
/// ```
#[derive(Clone)]
pub struct BTree<K, V> {
    root: Node<K, V>,
    len: usize,
    limit: Option<usize>,
}

impl<K: Ord, V> Default for BTree<K, V> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K: Ord + fmt::Debug, V: fmt::Debug> fmt::Debug for BTree<K, V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map().entries(self.iter()).finish()
    }
}

impl<K: Ord, V> BTree<K, V> {
    /// Create an empty, unbounded map.
    pub fn new() -> Self {
        Self {
            root: Node::leaf(),
            len: 0,
            limit: None,
        }
    }

    /// Create an empty map that holds at most `max_len` entries.
    ///
    /// [`BTree::try_insert`] refuses a new key once the map is full, and
    /// [`BTree::insert`] panics.
    pub fn with_capacity_limit(max_len: usize) -> Self {
        Self {
            limit: Some(max_len),
            ..Self::new()
        }
    }

    /// The most entries the map may hold, if it is bounded.
    pub fn limit(&self) -> Option<usize> {
        self.limit
    }

    /// The number of entries.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether the map has no entries.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The number of node levels: 0 when empty, 1 while every entry fits in
    /// the root.
    pub fn height(&self) -> usize {
        if self.is_empty() {
            return 0;
        }
        let mut height = 1;
        let mut node = &self.root;
        while let Some(child) = node.children.first() {
            height += 1;
            node = child;
        }
        height
    }

    /// The value for `key`.
    pub fn get<Q>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
        Q: Ord + ?Sized,
    {
        let mut node = &self.root;
        loop {
            match node.search(key) {
                Ok(i) => return Some(&node.vals[i]),
                Err(i) => node = node.children.get(i)?,
            }
        }
    }

    /// Whether the map has an entry for `key`.
    pub fn contains_key<Q>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Ord + ?Sized,
    {
        self.get(key).is_some()
    }

    /// Insert or replace the value for `key`, returning the old value.
    ///
    /// # Panics
    ///
    /// Panics if the map is bounded, full, and `key` is new. Use
    /// [`BTree::try_insert`] to handle that case.
    pub fn insert(&mut self, key: K, val: V) -> Option<V> {
        match self.try_insert(key, val) {
            Ok(old) => old,
            Err(_) => panic!("BTree::insert: the map is at its capacity limit"),
        }
    }

    /// Insert or replace the value for `key`, unless that would exceed the
    /// capacity limit.
    ///
    /// Returns the old value on success. Returns the rejected entry, leaving
    /// the map unchanged, if the map is bounded, full, and `key` is new.
    ///
    /// ```
    /// use covalence_proof_milawa::BTree;
    /// let mut map = BTree::with_capacity_limit(1);
    /// assert_eq!(map.try_insert("A", 1), Ok(None));
    /// assert_eq!(map.try_insert("A", 2), Ok(Some(1)));
    /// assert_eq!(map.try_insert("B", 3), Err(("B", 3)));
    /// assert_eq!(map.len(), 1);
    /// ```
    pub fn try_insert(&mut self, key: K, val: V) -> Result<Option<V>, (K, V)> {
        if self.limit.is_some_and(|limit| self.len >= limit) && !self.contains_key(&key) {
            return Err((key, val));
        }
        match self.root.insert(key, val) {
            Inserted::Replaced(old) => return Ok(Some(old)),
            Inserted::Added => {}
            Inserted::Split(key, val, right) => {
                let left = std::mem::replace(&mut self.root, Node::leaf());
                self.root = Node {
                    keys: vec![key],
                    vals: vec![val],
                    children: vec![left, right],
                };
            }
        }
        self.len += 1;
        Ok(None)
    }

    /// Remove the entry for `key`, returning its value.
    pub fn remove<Q>(&mut self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
        Q: Ord + ?Sized,
    {
        let (_, val) = self.root.remove(key)?;
        self.len -= 1;
        if self.root.keys.is_empty() && !self.root.is_leaf() {
            self.root = self
                .root
                .children
                .pop()
                .expect("an internal node has a child");
        }
        Some(val)
    }

    /// The entry with the least key.
    pub fn first(&self) -> Option<(&K, &V)> {
        let mut node = &self.root;
        while let Some(child) = node.children.first() {
            node = child;
        }
        Some((node.keys.first()?, node.vals.first()?))
    }

    /// The entry with the greatest key.
    pub fn last(&self) -> Option<(&K, &V)> {
        let mut node = &self.root;
        while let Some(child) = node.children.last() {
            node = child;
        }
        Some((node.keys.last()?, node.vals.last()?))
    }

    /// All entries in ascending key order.
    pub fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        let mut iter = Iter { stack: Vec::new() };
        iter.descend_left(&self.root);
        iter
    }

    /// The entries whose keys lie in `range`, in ascending key order.
    ///
    /// An empty or inverted range yields nothing.
    ///
    /// ```
    /// use covalence_proof_milawa::BTree;
    /// let mut map = BTree::new();
    /// for n in 0..100 {
    ///     map.insert(n, n * n);
    /// }
    /// let squares: Vec<_> = map.range(10..13).map(|(_, v)| *v).collect();
    /// assert_eq!(squares, [100, 121, 144]);
    /// assert_eq!(map.range(98..).count(), 2);
    /// ```
    pub fn range<Q, R>(&self, range: R) -> impl Iterator<Item = (&K, &V)>
    where
        K: Borrow<Q>,
        Q: Ord + ?Sized,
        R: RangeBounds<Q>,
    {
        // Find the first key at or after the start bound, keeping the path.
        let mut iter = Iter { stack: Vec::new() };
        let mut node = &self.root;
        loop {
            let i = node.keys.partition_point(|key| match range.start_bound() {
                Bound::Included(start) => key.borrow() < start,
                Bound::Excluded(start) => key.borrow() <= start,
                Bound::Unbounded => false,
            });
            iter.stack.push((node, i));
            match node.children.get(i) {
                Some(child) => node = child,
                None => break,
            }
        }
        iter.take_while(move |(key, _)| match range.end_bound() {
            Bound::Included(end) => (*key).borrow().cmp(end) != Ordering::Greater,
            Bound::Excluded(end) => (*key).borrow() < end,
            Bound::Unbounded => true,
        })
    }

    /// Assert the B-tree invariants: equal leaf depths, key counts within
    /// bounds outside the root, sorted keys, and separators that bound their
    /// subtrees.
    #[cfg(test)]
    fn check_invariants(&self) {
        fn check<K: Ord, V>(
            node: &Node<K, V>,
            lo: Option<&K>,
            hi: Option<&K>,
            depth: usize,
            leaf_depth: &mut Option<usize>,
        ) -> usize {
            assert_eq!(node.keys.len(), node.vals.len());
            assert!(node.keys.len() <= MAX_KEYS);
            assert!(node.keys.windows(2).all(|w| w[0] < w[1]), "unsorted keys");
            if let (Some(lo), Some(first)) = (lo, node.keys.first()) {
                assert!(lo < first, "key below its separator");
            }
            if let (Some(hi), Some(last)) = (hi, node.keys.last()) {
                assert!(last < hi, "key above its separator");
            }
            if node.is_leaf() {
                assert_eq!(*leaf_depth.get_or_insert(depth), depth, "uneven leaves");
                return node.keys.len();
            }
            assert_eq!(node.children.len(), node.keys.len() + 1);
            let mut count = node.keys.len();
            for (i, child) in node.children.iter().enumerate() {
                assert!(child.keys.len() >= MIN_KEYS, "underfull node");
                let lo = if i == 0 { lo } else { Some(&node.keys[i - 1]) };
                let hi = node.keys.get(i).or(hi);
                count += check(child, lo, hi, depth + 1, leaf_depth);
            }
            count
        }
        if !self.root.is_leaf() {
            assert!(!self.root.keys.is_empty(), "empty internal root");
        }
        let mut leaf_depth = None;
        let count = check(&self.root, None, None, 1, &mut leaf_depth);
        assert_eq!(count, self.len);
        let expected_height = if self.is_empty() {
            0
        } else {
            leaf_depth.unwrap()
        };
        assert_eq!(self.height(), expected_height);
        if let Some(limit) = self.limit {
            assert!(self.len <= limit);
        }
    }
}

/// An in-order walk. Each frame is a node and the index of its next key; the
/// subtree left of that key is either done or on the stack above the frame.
struct Iter<'a, K, V> {
    stack: Vec<(&'a Node<K, V>, usize)>,
}

impl<'a, K, V> Iter<'a, K, V> {
    fn descend_left(&mut self, mut node: &'a Node<K, V>) {
        loop {
            self.stack.push((node, 0));
            match node.children.first() {
                Some(child) => node = child,
                None => break,
            }
        }
    }
}

impl<'a, K, V> Iterator for Iter<'a, K, V> {
    type Item = (&'a K, &'a V);

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let (node, i) = self.stack.last_mut()?;
            let node: &'a Node<K, V> = node;
            if *i < node.keys.len() {
                let item = (&node.keys[*i], &node.vals[*i]);
                *i += 1;
                if let Some(child) = node.children.get(*i) {
                    self.descend_left(child);
                }
                return Some(item);
            }
            self.stack.pop();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    /// A deterministic xorshift64 generator.
    struct XorShift(u64);

    impl XorShift {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }

    fn entries<K: Ord + Clone, V: Clone>(tree: &BTree<K, V>) -> Vec<(K, V)> {
        tree.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
    }

    fn model_entries<K: Clone, V: Clone>(model: &BTreeMap<K, V>) -> Vec<(K, V)> {
        model.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
    }

    #[test]
    fn insert_get_and_replace() {
        let mut tree = BTree::new();
        assert!(tree.is_empty());
        assert_eq!(tree.height(), 0);
        assert_eq!(tree.insert(5, "five"), None);
        assert_eq!(tree.insert(3, "three"), None);
        assert_eq!(tree.insert(5, "FIVE"), Some("five"));
        assert_eq!(tree.len(), 2);
        assert_eq!(tree.get(&5), Some(&"FIVE"));
        assert_eq!(tree.get(&4), None);
        assert!(tree.contains_key(&3));
        assert_eq!(tree.first(), Some((&3, &"three")));
        assert_eq!(tree.last(), Some((&5, &"FIVE")));
        assert_eq!(tree.remove(&3), Some("three"));
        assert_eq!(tree.remove(&3), None);
        tree.check_invariants();
    }

    #[test]
    fn sequential_growth_and_shrinkage_keep_invariants() {
        let mut tree = BTree::new();
        for n in 0..1000u32 {
            tree.insert(n, n);
            tree.check_invariants();
        }
        assert!(tree.height() >= 4);
        assert_eq!(
            entries(&tree),
            (0..1000).map(|n| (n, n)).collect::<Vec<_>>()
        );
        for n in (0..1000u32).rev().step_by(2) {
            assert_eq!(tree.remove(&n), Some(n));
            tree.check_invariants();
        }
        for n in 0..1000u32 {
            tree.remove(&n);
            tree.check_invariants();
        }
        assert!(tree.is_empty());
        assert_eq!((tree.height(), tree.first(), tree.last()), (0, None, None));
    }

    #[test]
    fn random_operations_match_std_btreemap() {
        let mut rng = XorShift(0x9E37_79B9_7F4A_7C15);
        let mut tree = BTree::new();
        let mut model = BTreeMap::new();
        for step in 0..5000 {
            let key = rng.below(700);
            if rng.below(10) < 6 {
                let val = rng.next();
                assert_eq!(tree.insert(key, val), model.insert(key, val));
            } else {
                assert_eq!(tree.remove(&key), model.remove(&key));
            }
            assert_eq!(tree.get(&key), model.get(&key));
            assert_eq!(tree.len(), model.len());
            if step % 100 == 0 {
                tree.check_invariants();
                assert_eq!(entries(&tree), model_entries(&model));
            }
        }
        tree.check_invariants();
        assert_eq!(entries(&tree), model_entries(&model));
        assert_eq!(
            tree.first().map(|(k, v)| (*k, *v)),
            model.first_key_value().map(|(k, v)| (*k, *v))
        );
        assert_eq!(
            tree.last().map(|(k, v)| (*k, *v)),
            model.last_key_value().map(|(k, v)| (*k, *v))
        );
    }

    #[test]
    fn range_queries_match_std_btreemap() {
        let mut rng = XorShift(0x2545_F491_4F6C_DD1D);
        let mut tree = BTree::new();
        let mut model = BTreeMap::new();
        for _ in 0..600 {
            let key = rng.below(1000);
            tree.insert(key, key * 3);
            model.insert(key, key * 3);
        }
        let collect = |iter: &mut dyn Iterator<Item = (&u64, &u64)>| {
            iter.map(|(k, v)| (*k, *v)).collect::<Vec<_>>()
        };
        for _ in 0..300 {
            let a = rng.below(1100);
            let b = a + rng.below(300);
            let bounds = [
                (Bound::Included(a), Bound::Excluded(b)),
                (Bound::Included(a), Bound::Included(b)),
                (Bound::Excluded(a), Bound::Excluded(b)),
                (Bound::Excluded(a), Bound::Unbounded),
                (Bound::Unbounded, Bound::Included(a)),
            ];
            for bound in bounds {
                if matches!(bound, (Bound::Excluded(a), Bound::Excluded(b)) if a == b) {
                    continue; // std rejects this empty range by panicking.
                }
                assert_eq!(
                    collect(&mut tree.range(bound)),
                    collect(&mut model.range(bound)),
                    "{bound:?}"
                );
            }
        }
        assert_eq!(tree.range(..).count(), model.len());
        assert_eq!(
            tree.range((Bound::Included(9), Bound::Excluded(3))).count(),
            0
        );
    }

    #[test]
    fn capacity_limit_rejects_only_new_keys() {
        let mut tree = BTree::with_capacity_limit(3);
        assert_eq!(tree.limit(), Some(3));
        for n in 0..3 {
            assert_eq!(tree.try_insert(n, n), Ok(None));
        }
        assert_eq!(tree.try_insert(9, 9), Err((9, 9)));
        assert_eq!(tree.try_insert(1, 10), Ok(Some(1)));
        assert_eq!(tree.insert(2, 20), Some(2));
        assert_eq!(entries(&tree), [(0, 0), (1, 10), (2, 20)]);
        assert_eq!(tree.remove(&0), Some(0));
        assert_eq!(tree.try_insert(9, 9), Ok(None));
        tree.check_invariants();

        let mut empty = BTree::with_capacity_limit(0);
        assert_eq!(empty.try_insert("K", ()), Err(("K", ())));
        assert!(empty.is_empty());
    }

    #[test]
    #[should_panic(expected = "capacity limit")]
    fn insert_beyond_the_limit_panics() {
        let mut tree = BTree::with_capacity_limit(1);
        tree.insert(1, ());
        tree.insert(2, ());
    }

    #[test]
    fn string_keys_support_borrowed_lookups() {
        let mut rng = XorShift(7);
        let mut tree: BTree<String, usize> = BTree::new();
        let mut model = BTreeMap::new();
        for n in 0..400 {
            let name = format!("DECL-{}", rng.below(250));
            assert_eq!(tree.insert(name.clone(), n), model.insert(name, n));
        }
        tree.check_invariants();
        assert_eq!(entries(&tree), model_entries(&model));
        let some = model.keys().nth(17).unwrap().clone();
        assert_eq!(tree.get(some.as_str()), model.get(some.as_str()));
        assert!(!tree.contains_key("MISSING"));
        let bound = (Bound::Included("DECL-1"), Bound::Excluded("DECL-2"));
        let got: Vec<&String> = tree.range::<str, _>(bound).map(|(k, _)| k).collect();
        let want: Vec<&String> = model.range::<str, _>(bound).map(|(k, _)| k).collect();
        assert_eq!(got, want);
        assert_eq!(tree.remove(some.as_str()), model.remove(some.as_str()));
        tree.check_invariants();
        assert_eq!(format!("{:?}", BTree::<&str, u8>::new()), "{}");
    }
}
