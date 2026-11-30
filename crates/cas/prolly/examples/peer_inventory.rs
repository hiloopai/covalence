//! Compare three ways for each peer to learn which of its visible blocks the other lacks.
//!
//! Run with `cargo run --release -p covalence-cas-prolly --example peer_inventory`.
//! Both peers already know the scoped roots. Counters cover application payloads
//! exchanged in process. The two node stores and their read caches are separate.

use std::{
    collections::BTreeSet,
    error::Error,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
    time::Instant,
};

use covalence_cas_memory::MemoryCas;
use covalence_cas_prolly::Map;
use covalence_cas_trait::{AsyncGet, AsyncPut, Cas, CasFuture, Error as CasError, Get, Put, ready};
use covalence_lib_cid::{Bdasl, Blake3, Cid};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;

type Inventory = BTreeSet<[u8; 32]>;
type Difference = (Inventory, Inventory);

/// Scoped membership and a separate store containing only that scope's index nodes.
struct InventoryView {
    visible: Inventory,
    root: Cid<Bdasl>,
    nodes: Arc<MemoryCas>,
}

impl InventoryView {
    fn new(visible: Inventory) -> Result<Self, Box<dyn Error>> {
        let nodes = Arc::new(MemoryCas::default());
        let root = Map::build(
            nodes.clone(),
            visible
                .iter()
                .map(|k| (Bytes::copy_from_slice(k), Value::Null)),
        )?
        .root();
        Ok(Self {
            visible,
            root,
            nodes,
        })
    }

    fn has(&self, key: &[u8; 32]) -> u8 {
        u8::from(self.visible.contains(key))
    }
}

/// Only reads of the right peer's index cross this boundary during exact diff.
struct RemoteNodes {
    nodes: Arc<MemoryCas>,
    calls: AtomicUsize,
    bytes: AtomicUsize,
}

impl Get for RemoteNodes {
    fn get_unchecked(&self, key: &Cid) -> Result<Option<Bytes>, CasError> {
        let reply = self.nodes.get_unchecked(key)?;
        self.calls.fetch_add(1, Relaxed);
        self.bytes.fetch_add(
            key.to_bytes().len() + reply.as_ref().map_or(0, Bytes::len),
            Relaxed,
        );
        Ok(reply)
    }
}

impl AsyncGet for RemoteNodes {
    fn aget_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get_unchecked(key))
    }
}

impl Put for RemoteNodes {
    fn put(&self, _: Bytes) -> Result<Cid, CasError> {
        Err(covalence_cas_trait::Op::Put.unsupported())
    }
}

impl AsyncPut for RemoteNodes {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
        ready(self.put(bytes))
    }
}

impl Cas for RemoteNodes {}

struct Transfer {
    calls: usize,
    bytes: usize,
    diff: Difference,
}

fn encode(keys: &Inventory) -> Vec<u8> {
    keys.iter().flatten().copied().collect()
}

fn receive(payload: &[u8]) -> Inventory {
    let (keys, remainder) = payload.as_chunks::<32>();
    assert!(remainder.is_empty());
    keys.iter().copied().collect()
}

fn exact(left: &InventoryView, right: &InventoryView) -> Result<Transfer, Box<dyn Error>> {
    let remote = Arc::new(RemoteNodes {
        nodes: right.nodes.clone(),
        calls: 0.into(),
        bytes: 0.into(),
    });
    let local = Map::open(left.nodes.clone(), left.root);
    let other = Map::open(remote.clone(), right.root);
    let mut left_only = Inventory::new();
    let mut right_only = Inventory::new();
    for change in local.diff_iter(&other)? {
        let change = change?;
        let key = change.key.as_ref().try_into()?;
        match (change.old, change.new) {
            (Some(Value::Null), None) => left_only.insert(key),
            (None, Some(Value::Null)) => right_only.insert(key),
            _ => return Err("invalid membership change".into()),
        };
    }
    // The initiator computed both sides; deliver the right peer's result.
    let reply = encode(&right_only);
    Ok(Transfer {
        calls: remote.calls.load(Relaxed) + 1,
        bytes: remote.bytes.load(Relaxed) + reply.len(),
        diff: (left_only, receive(&reply)),
    })
}

fn full(left: &InventoryView, right: &InventoryView) -> Transfer {
    let left_list = encode(&left.visible);
    let right_list = encode(&right.visible);
    Transfer {
        calls: 2,
        bytes: left_list.len() + right_list.len(),
        diff: (
            left.visible
                .difference(&receive(&right_list))
                .copied()
                .collect(),
            right
                .visible
                .difference(&receive(&left_list))
                .copied()
                .collect(),
        ),
    }
}

fn fallback(left: &InventoryView, right: &InventoryView) -> Transfer {
    let mut calls = 0;
    let mut bytes = 0;
    let mut probe = |sender: &InventoryView, receiver: &InventoryView| {
        sender
            .visible
            .iter()
            .copied()
            .filter(|key| {
                let answer = receiver.has(key);
                calls += 1;
                bytes += key.len() + size_of_val(&answer);
                answer == 0
            })
            .collect()
    };
    let diff = (probe(left, right), probe(right, left));
    Transfer { calls, bytes, diff }
}

fn key(i: u32) -> [u8; 32] {
    *Blake3::of(&i.to_be_bytes()).digest()
}

fn main() -> Result<(), Box<dyn Error>> {
    // The other tenant at each peer holds the public keys exclusive to its
    // counterpart. A global per-key probe would return the wrong difference.
    let shared: Inventory = (0..8192).map(key).collect();
    let left_only: Inventory = (8192..8200).map(key).collect();
    let right_only: Inventory = (8200..8212).map(key).collect();
    let left = InventoryView::new(shared.union(&left_only).copied().collect())?;
    let right = InventoryView::new(shared.union(&right_only).copied().collect())?;
    let private_left = InventoryView::new(right_only.clone())?;
    let private_right = InventoryView::new(left_only.clone())?;
    for k in &left_only {
        assert_eq!((right.has(k), private_right.has(k)), (0, 1));
    }
    for k in &right_only {
        assert_eq!((left.has(k), private_left.has(k)), (0, 1));
    }
    let expected = (left_only, right_only);
    println!(
        "trial,mode,left_root,right_root,left_only,right_only,calls,payload_bytes,nanoseconds"
    );
    for trial in 0..9 {
        // Rotate which method goes first. Each exact trial opens fresh node caches.
        for offset in 0..3 {
            let start = Instant::now();
            let (mode, result) = match (trial + offset) % 3 {
                0 => ("exact", exact(&left, &right)?),
                1 => ("full", full(&left, &right)),
                _ => ("scoped_has", fallback(&left, &right)),
            };
            let ns = start.elapsed().as_nanos();
            assert_eq!(result.diff, expected);
            println!(
                "{trial},{mode},{},{},{},{},{},{},{ns}",
                left.root,
                right.root,
                result.diff.0.len(),
                result.diff.1.len(),
                result.calls,
                result.bytes
            );
        }
    }
    Ok(())
}
