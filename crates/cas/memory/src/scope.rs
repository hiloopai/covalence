use std::collections::{HashMap, HashSet};

use covalence_cas_trait::{
    Error, Reclaimed, RetentionPolicy, ScopeError, ScopeId, ScopeInfo, ScopeOptions, ScopeStorage,
    scope_storage::{closure, deadline, encode_meta, now},
};
use covalence_lib_cid::{Blake3, Cid, Fact};

use covalence_lib_data::HashTable;

use super::{Block, MemoryCas, Table, find, hash};

type Coverage = HashSet<Blake3>;

#[derive(Default)]
pub(super) struct Scopes {
    next: i64,
    scopes: HashMap<ScopeId, Scope>,
    pins: HashMap<(ScopeId, Cid), Coverage>,
    readers: HashMap<i64, Coverage>,
}

struct Scope {
    info: ScopeInfo,
    claims: HashMap<Blake3, Claim>,
}

struct Claim {
    order: i64,
    expires: Option<i64>,
}

impl Scopes {
    fn next(&mut self) -> Result<i64, Error> {
        self.next = self.next.checked_add(1).ok_or(ScopeError::Limit {
            what: "identifiers",
        })?;
        Ok(self.next)
    }

    fn scope(&self, id: ScopeId) -> Result<&Scope, Error> {
        self.scopes
            .get(&id)
            .ok_or_else(|| ScopeError::Unknown { id }.into())
    }

    fn describe(&self, id: ScopeId) -> Result<ScopeInfo, Error> {
        if id == ScopeId::ROOT {
            return Ok(ScopeInfo {
                id,
                parent: None,
                options: ScopeOptions::default(),
                closed: false,
            });
        }
        Ok(self.scope(id)?.info.clone())
    }

    fn require_open(&self, id: ScopeId) -> Result<(), Error> {
        if id != ScopeId::ROOT && self.scope(id)?.info.closed {
            return Err(ScopeError::Closed { id }.into());
        }
        Ok(())
    }

    fn claim(&mut self, id: ScopeId, key: Blake3) -> Result<(), Error> {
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

    /// What pins and reader guards cover.
    fn guarded(&self) -> impl Iterator<Item = &Coverage> {
        self.pins.values().chain(self.readers.values())
    }
}

impl Table {
    pub(super) fn erase(&mut self, keys: &[Blake3]) -> Result<(), Error> {
        let held = |key: &Blake3| {
            let mut scopes = self.scopes.scopes.values();
            scopes.any(|scope| scope.claims.contains_key(key))
                || self.scopes.guarded().any(|blocks| blocks.contains(key))
        };
        if let Some(key) = keys.iter().find(|key| held(key)) {
            return Err(ScopeError::Held { key: (*key).into() }.into());
        }
        for key in keys {
            let block = |block: &Block| block.fact.claim() == key;
            if let Ok(block) = self.blocks.find_entry(hash(key), block) {
                block.remove();
            }
        }
        Ok(())
    }

    pub(super) fn collect(&mut self) -> Reclaimed {
        let mut covered = HashSet::new();
        for scope in self.scopes.scopes.values() {
            covered.extend(scope.claims.keys().copied());
        }
        for coverage in self.scopes.guarded() {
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

impl ScopeStorage for MemoryCas {
    fn create(&self, parent: ScopeId, options: ScopeOptions) -> Result<ScopeId, Error> {
        encode_meta(&options.meta)?;
        let mut table = self.0.write().unwrap();
        table.scopes.require_open(parent)?;
        let id = ScopeId::new(table.scopes.next()?).unwrap();
        let info = ScopeInfo {
            id,
            parent: Some(parent),
            options,
            closed: false,
        };
        table.scopes.scopes.insert(
            id,
            Scope {
                info,
                claims: HashMap::new(),
            },
        );
        Ok(id)
    }

    fn describe(&self, id: ScopeId) -> Result<ScopeInfo, Error> {
        self.0.read().unwrap().scopes.describe(id)
    }

    fn put_in(&self, id: ScopeId, fact: Fact) -> Result<Cid, Error> {
        let fact = match fact.raw_blake3() {
            Some(fact) => fact,
            None => Fact::of(fact.bytes().clone()),
        };
        let key = *fact.claim();
        let mut table = self.0.write().unwrap();
        table.scopes.require_open(id)?;
        if id != ScopeId::ROOT {
            table.scopes.claim(id, key)?;
        }
        table.insert_block(fact, id == ScopeId::ROOT);
        Ok(key.into())
    }

    fn delete_in(&self, id: ScopeId, key: &Cid) -> Result<bool, Error> {
        let mut table = self.0.write().unwrap();
        let scope = table
            .scopes
            .scopes
            .get_mut(&id)
            .ok_or(ScopeError::Unknown { id })?;
        Ok(key
            .raw_blake3()
            .is_some_and(|key| scope.claims.remove(&key).is_some()))
    }

    fn close_scope(&self, id: ScopeId) -> Result<Reclaimed, Error> {
        if id == ScopeId::ROOT {
            return Ok(Reclaimed::default());
        }
        let mut table = self.0.write().unwrap();
        let scope = table.scopes.scope(id)?;
        if scope.info.closed {
            return Ok(Reclaimed::default());
        }
        if table
            .scopes
            .scopes
            .values()
            .any(|scope| scope.info.parent == Some(id) && !scope.info.closed)
        {
            return Err(ScopeError::OpenChildren { id }.into());
        }
        let scope = table.scopes.scopes.get_mut(&id).unwrap();
        let policy = scope.info.options.policy;
        let parent = scope.info.parent.unwrap();
        scope.info.closed = true;
        let claims = std::mem::take(&mut scope.claims);
        if policy == RetentionPolicy::PromoteOnClose {
            if parent == ScopeId::ROOT {
                for key in claims.keys() {
                    table
                        .blocks
                        .find_mut(hash(key), |block| block.fact.claim() == key)
                        .expect("existing claim")
                        .durable = true;
                }
            } else {
                let parent = table.scopes.scopes.get_mut(&parent).unwrap();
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

    fn sweep(&self, id: ScopeId) -> Result<Reclaimed, Error> {
        let mut table = self.0.write().unwrap();
        let Table { scopes, blocks } = &mut *table;
        if id != ScopeId::ROOT {
            let scope = scopes
                .scopes
                .get_mut(&id)
                .ok_or(ScopeError::Unknown { id })?;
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

    fn pin_root(&self, id: ScopeId, root: &Cid, promote: bool) -> Result<(), Error> {
        let mut table = self.0.write().unwrap();
        table.scopes.require_open(id)?;
        let target = if promote {
            table.scopes.scope(id)?.info.parent.unwrap()
        } else {
            id
        };
        if !table.scopes.pins.contains_key(&(target, *root)) {
            let coverage = table.closure(root)?;
            table.scopes.pins.insert((target, *root), coverage);
        }
        Ok(())
    }

    fn unpin_root(&self, id: ScopeId, root: &Cid) -> Result<bool, Error> {
        Ok(self
            .0
            .write()
            .unwrap()
            .scopes
            .pins
            .remove(&(id, *root))
            .is_some())
    }

    fn hold(&self, id: ScopeId, root: &Cid) -> Result<i64, Error> {
        let mut table = self.0.write().unwrap();
        table.scopes.require_open(id)?;
        let coverage = table.closure(root)?;
        let reader = table.scopes.next()?;
        table.scopes.readers.insert(reader, coverage);
        Ok(reader)
    }

    fn release(&self, reader: i64) -> Result<(), Error> {
        self.0.write().unwrap().scopes.readers.remove(&reader);
        Ok(())
    }
}
