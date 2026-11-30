use std::collections::{HashMap, HashSet};

use covalence_cas_trait::{
    ArenaError, ArenaId, ArenaInfo, ArenaOptions, ArenaStorage, Error, Reclaimed, RetentionPolicy,
    arena_storage::{closure, deadline, encode_meta, now},
};
use covalence_lib_cid::{Blake3, Cid, Fact};

use covalence_lib_data::HashTable;

use super::{Block, MemoryCas, Table, find, hash};

type Coverage = HashSet<Blake3>;

#[derive(Default)]
pub(super) struct Arenas {
    next: i64,
    scopes: HashMap<ArenaId, Scope>,
    pins: HashMap<(ArenaId, Cid), Coverage>,
    readers: HashMap<i64, Coverage>,
}

struct Scope {
    info: ArenaInfo,
    claims: HashMap<Blake3, Claim>,
}

struct Claim {
    order: i64,
    expires: Option<i64>,
}

impl Arenas {
    fn next(&mut self) -> Result<i64, Error> {
        self.next = self.next.checked_add(1).ok_or(ArenaError::Limit {
            what: "identifiers",
        })?;
        Ok(self.next)
    }

    fn scope(&self, id: ArenaId) -> Result<&Scope, Error> {
        self.scopes
            .get(&id)
            .ok_or_else(|| ArenaError::Unknown { id }.into())
    }

    fn describe(&self, id: ArenaId) -> Result<ArenaInfo, Error> {
        if id == ArenaId::ROOT {
            return Ok(ArenaInfo {
                id,
                parent: None,
                options: ArenaOptions::default(),
                closed: false,
            });
        }
        Ok(self.scope(id)?.info.clone())
    }

    fn require_open(&self, id: ArenaId) -> Result<(), Error> {
        if id != ArenaId::ROOT && self.scope(id)?.info.closed {
            return Err(ArenaError::Closed { id }.into());
        }
        Ok(())
    }

    fn claim(&mut self, id: ArenaId, key: Blake3) -> Result<(), Error> {
        let order = self.next()?;
        let scope = self.scopes.get_mut(&id).expect("open child");
        let expires = deadline(scope.info.options.policy);
        scope
            .claims
            .entry(key)
            .and_modify(|claim| claim.expires = expires)
            .or_insert(Claim { order, expires });
        Ok(())
    }
}

impl Table {
    pub(super) fn collect(&mut self) -> Reclaimed {
        let mut covered = HashSet::new();
        for scope in self.arenas.scopes.values() {
            covered.extend(scope.claims.keys().copied());
        }
        for coverage in self
            .arenas
            .pins
            .values()
            .chain(self.arenas.readers.values())
        {
            covered.extend(coverage);
        }
        let mut reclaimed = Reclaimed::default();
        self.blocks.retain(|block| {
            if block.durable || covered.contains(block.fact.claim()) {
                return true;
            }
            reclaimed.blocks += 1;
            reclaimed.bytes += block.fact.bytes().len() as u64;
            false
        });
        reclaimed
    }

    fn closure(&self, root: &Cid) -> Result<Coverage, Error> {
        closure(root, |key| {
            Ok(key.raw_blake3().and_then(|key| {
                find(&self.blocks, &key).map(|block| (key, block.fact.bytes().clone()))
            }))
        })
    }
}

fn trim(claims: &mut HashMap<Blake3, Claim>, blocks: &HashTable<Block>, budget: u64) {
    let size = |key: &Blake3| find(blocks, key).unwrap().fact.bytes().len() as u64;
    let mut total = claims.keys().map(size).sum::<u64>();
    if total <= budget {
        return;
    }
    let mut ordered: Vec<_> = claims
        .iter()
        .map(|(key, claim)| (claim.order, *key))
        .collect();
    ordered.sort_unstable_by_key(|&(order, _)| order);
    for (_, key) in ordered {
        claims.remove(&key);
        total -= size(&key);
        if total <= budget {
            break;
        }
    }
}

impl ArenaStorage for MemoryCas {
    fn create(&self, parent: ArenaId, options: ArenaOptions) -> Result<ArenaId, Error> {
        encode_meta(&options.meta)?;
        let mut table = self.0.write().unwrap();
        table.arenas.require_open(parent)?;
        let id = ArenaId::new(table.arenas.next()?).unwrap();
        let info = ArenaInfo {
            id,
            parent: Some(parent),
            options,
            closed: false,
        };
        table.arenas.scopes.insert(
            id,
            Scope {
                info,
                claims: HashMap::new(),
            },
        );
        Ok(id)
    }

    fn describe(&self, id: ArenaId) -> Result<ArenaInfo, Error> {
        self.0.read().unwrap().arenas.describe(id)
    }

    fn put_in(&self, id: ArenaId, fact: Fact) -> Result<Cid, Error> {
        let fact = match fact.raw_blake3() {
            Some(fact) => fact,
            None => Fact::of(fact.bytes().clone()),
        };
        let key = *fact.claim();
        let mut table = self.0.write().unwrap();
        table.arenas.require_open(id)?;
        if id != ArenaId::ROOT {
            table.arenas.claim(id, key)?;
        }
        table.insert_block(fact, id == ArenaId::ROOT);
        Ok(key.into())
    }

    fn delete_in(&self, id: ArenaId, key: &Cid) -> Result<bool, Error> {
        let mut table = self.0.write().unwrap();
        let scope = table
            .arenas
            .scopes
            .get_mut(&id)
            .ok_or(ArenaError::Unknown { id })?;
        Ok(key
            .raw_blake3()
            .is_some_and(|key| scope.claims.remove(&key).is_some()))
    }

    fn close_scope(&self, id: ArenaId) -> Result<Reclaimed, Error> {
        if id == ArenaId::ROOT {
            return Ok(Reclaimed::default());
        }
        let mut table = self.0.write().unwrap();
        let scope = table.arenas.scope(id)?;
        if scope.info.closed {
            return Ok(Reclaimed::default());
        }
        if table
            .arenas
            .scopes
            .values()
            .any(|scope| scope.info.parent == Some(id) && !scope.info.closed)
        {
            return Err(ArenaError::OpenChildren { id }.into());
        }
        let scope = table.arenas.scopes.get_mut(&id).unwrap();
        let policy = scope.info.options.policy;
        let parent = scope.info.parent.unwrap();
        scope.info.closed = true;
        let claims = std::mem::take(&mut scope.claims);
        if policy == RetentionPolicy::PromoteOnClose {
            if parent == ArenaId::ROOT {
                for key in claims.keys() {
                    table
                        .blocks
                        .find_mut(hash(key), |block| block.fact.claim() == key)
                        .expect("existing claim")
                        .durable = true;
                }
            } else {
                let parent = table.arenas.scopes.get_mut(&parent).unwrap();
                let expires = deadline(parent.info.options.policy);
                for (key, mut claim) in claims {
                    claim.expires = expires;
                    parent
                        .claims
                        .entry(key)
                        .and_modify(|old| old.expires = expires)
                        .or_insert(claim);
                }
            }
        }
        Ok(if policy == RetentionPolicy::ExplicitSweep {
            Reclaimed::default()
        } else {
            table.collect()
        })
    }

    fn sweep(&self, id: ArenaId) -> Result<Reclaimed, Error> {
        let mut table = self.0.write().unwrap();
        let Table { arenas, blocks } = &mut *table;
        if id != ArenaId::ROOT {
            let scope = arenas
                .scopes
                .get_mut(&id)
                .ok_or(ArenaError::Unknown { id })?;
            match scope.info.options.policy {
                RetentionPolicy::PinOnly => scope.claims.clear(),
                RetentionPolicy::Ttl { .. } => {
                    let now = now();
                    scope
                        .claims
                        .retain(|_, claim| claim.expires.is_none_or(|end| end > now));
                }
                RetentionPolicy::Quota { bytes } => trim(&mut scope.claims, blocks, bytes),
                _ => {}
            }
        }
        Ok(table.collect())
    }

    fn pin_root(&self, id: ArenaId, root: &Cid, promote: bool) -> Result<(), Error> {
        let mut table = self.0.write().unwrap();
        table.arenas.require_open(id)?;
        let target = if promote {
            table.arenas.scope(id)?.info.parent.unwrap()
        } else {
            id
        };
        if !table.arenas.pins.contains_key(&(target, *root)) {
            let coverage = table.closure(root)?;
            table.arenas.pins.insert((target, *root), coverage);
        }
        Ok(())
    }

    fn unpin_root(&self, id: ArenaId, root: &Cid) -> Result<bool, Error> {
        Ok(self
            .0
            .write()
            .unwrap()
            .arenas
            .pins
            .remove(&(id, *root))
            .is_some())
    }

    fn hold(&self, id: ArenaId, root: &Cid) -> Result<i64, Error> {
        let mut table = self.0.write().unwrap();
        table.arenas.require_open(id)?;
        let coverage = table.closure(root)?;
        let reader = table.arenas.next()?;
        table.arenas.readers.insert(reader, coverage);
        Ok(reader)
    }

    fn release(&self, reader: i64) -> Result<(), Error> {
        self.0.write().unwrap().arenas.readers.remove(&reader);
        Ok(())
    }
}
