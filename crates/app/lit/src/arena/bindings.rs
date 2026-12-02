use std::{collections::BTreeMap, num::NonZeroU64, ops::Bound::Included};

use covalence_cas_object_index::ObjectIndex;
use covalence_cas_prolly::{Edit, Map};
use covalence_lib_cid::{Bdasl, Cid, O256};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;

use super::{Arena, Rows};
use crate::{Error, ObjectId, Operation, invalid, wire};

// ObjectIndex currently exposes single-object writes. Keep its wire layout
// here so arena batches can rewrite each map once without changing the format.
pub(super) struct Bindings<'a> {
    arena: &'a Arena,
    descriptor: BTreeMap<String, Value>,
    names: Map,
    slots: BTreeMap<Bytes, Value>,
    cursor: u64,
}

impl<'a> Bindings<'a> {
    pub(super) fn new(arena: &'a Arena) -> Result<Self, Error> {
        let Value::Map(descriptor) = wire::load(&*arena.cas, arena.state.root())? else {
            return Err(invalid("object index descriptor"));
        };
        let Some(Value::Link(root)) = descriptor.get("names") else {
            return Err(invalid("object index names"));
        };
        let names = Map::open_read_through(arena.cas.clone(), *root);
        let mut bindings = Self {
            arena,
            descriptor,
            names,
            slots: BTreeMap::new(),
            cursor: 0,
        };
        if let Some(value) = bindings
            .names
            .get(&bindings.key(0, &[]))
            .context("read number counter")?
        {
            let Value::Bytes(bytes) = value else {
                return Err(invalid("number counter"));
            };
            bindings.cursor = u64::from_be_bytes(
                bytes
                    .as_ref()
                    .try_into()
                    .map_err(|_| invalid("number counter"))?,
            );
            if bindings.cursor == 0 {
                return Err(invalid("number counter"));
            }
        }
        if let Some(first) = bindings.cursor.checked_add(1) {
            let start = bindings.key(1, &first.to_be_bytes());
            let end = bindings.key(1, &u64::MAX.to_be_bytes());
            if bindings
                .names
                .range((Included(start.as_ref()), Included(end.as_ref())))
                .context("check number counter")?
                .next()
                .transpose()
                .context("read number row")?
                .is_some()
            {
                return Err(invalid("number binding exceeds counter"));
            }
        }
        Ok(bindings)
    }

    fn key(&self, tag: u8, suffix: &[u8]) -> Bytes {
        let mut key = self.arena.domain().0.as_bytes().to_vec();
        key.push(tag);
        key.extend_from_slice(suffix);
        key.into()
    }

    pub(super) fn read_numbers(&self) -> Result<BTreeMap<ObjectId, NonZeroU64>, Error> {
        let mut numbers = BTreeMap::new();
        let start = self.key(1, &1u64.to_be_bytes());
        let end = self.key(1, &u64::MAX.to_be_bytes());
        for (i, entry) in self
            .names
            .range((Included(start.as_ref()), Included(end.as_ref())))
            .context("scan arena numbers")?
            .enumerate()
        {
            let (key, value) = entry.context("read arena number")?;
            let number = NonZeroU64::new(i as u64 + 1).expect("positive row position");
            let Value::Bytes(bytes) = value else {
                return Err(invalid("number binding"));
            };
            let id = ObjectId(O256::from_array(
                bytes
                    .as_ref()
                    .try_into()
                    .map_err(|_| invalid("number binding"))?,
            ));
            if key[33..] != number.get().to_be_bytes() || numbers.insert(id, number).is_some() {
                return Err(invalid("inconsistent arena number binding"));
            }
        }
        let start = self.key(2, &[0; 32]);
        let end = self.key(2, &[255; 32]);
        let mut reverse_count = 0;
        for entry in self
            .names
            .range((Included(start.as_ref()), Included(end.as_ref())))
            .context("scan reverse arena numbers")?
        {
            let (key, value) = entry.context("read reverse arena number")?;
            let id = ObjectId(O256::from_array(
                key[33..]
                    .try_into()
                    .map_err(|_| invalid("object ID length"))?,
            ));
            let Some(number) = numbers.get(&id) else {
                return Err(invalid("inconsistent arena number binding"));
            };
            if !matches!(value, Value::Bytes(bytes) if bytes.as_ref() == number.get().to_be_bytes())
            {
                return Err(invalid("inconsistent arena number binding"));
            }
            reverse_count += 1;
        }
        if reverse_count != numbers.len() || numbers.len() as u64 != self.cursor {
            return Err(invalid("arena numbers are not dense"));
        }
        Ok(numbers)
    }

    pub(super) fn allocate(&mut self, id: ObjectId) -> Result<NonZeroU64, Error> {
        let slot = self
            .cursor
            .checked_add(1)
            .and_then(NonZeroU64::new)
            .ok_or_else(|| invalid("arena numbers exhausted"))?;
        self.cursor = slot.get();
        let bytes = self.cursor.to_be_bytes();
        let number = Value::Bytes(Bytes::copy_from_slice(&bytes));
        self.slots.insert(self.key(0, &[]), number.clone());
        self.slots.insert(
            self.key(1, &bytes),
            Value::Bytes(Bytes::copy_from_slice(id.0.as_bytes())),
        );
        self.slots.insert(self.key(2, id.0.as_bytes()), number);
        Ok(slot)
    }

    pub(super) fn apply_names(&self) -> Result<Cid<Bdasl>, Error> {
        Ok(self
            .names
            .apply(
                self.slots
                    .iter()
                    .map(|(key, value)| Edit::Insert(key.clone(), value.clone())),
            )
            .context("apply arena number edits")?
            .root())
    }

    pub(super) fn apply_objects(
        &self,
        rows: &Rows,
        ids: impl IntoIterator<Item = ObjectId>,
        names: Cid<Bdasl>,
        state: &ObjectIndex,
    ) -> Result<ObjectIndex, Error> {
        let cas = &self.arena.cas;
        let objects = Map::open_read_through(cas.clone(), state.objects_root())
            .apply(ids.into_iter().map(|id| {
                Edit::Insert(
                    Bytes::copy_from_slice(id.0.as_bytes()),
                    Value::Link(rows[&id].cid),
                )
            }))
            .context("apply arena object edits")?;
        let mut descriptor = self.descriptor.clone();
        descriptor.insert("objects".into(), Value::Link(objects.root()));
        descriptor.insert("names".into(), Value::Link(names));
        let root = wire::store(&**cas, &Value::Map(descriptor))?;
        ObjectIndex::open(cas.clone(), root).context("open batched object index")
    }
}
