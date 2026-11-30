//! An in-memory object store.

use std::collections::{BTreeMap, HashMap};

use covalence_lib_data::Bytes;

use crate::{Absence, Error, Kind, Lookup, Object, ObjectFormat, Objects, Oid};

/// Git objects of one repository held in memory, by ID.
///
/// It is the reference [`Objects`] view: small, and able to model the ways a
/// view can lack an object. [`MemoryObjects::remove`] forgets an object, as a
/// partial clone lacks one, and [`MemoryObjects::mark_absent`] records why an
/// object is not held, such as a shallow boundary.
///
/// ```
/// use covalence_git_object::{Absence, Kind, Lookup, MemoryObjects, ObjectFormat, Objects};
///
/// let mut store = MemoryObjects::new(ObjectFormat::Sha256);
/// let id = store.insert(Kind::Blob, "hello\n".into());
/// assert!(matches!(store.get(&id)?, Lookup::Found(_)));
/// store.remove(&id);
/// assert_eq!(store.get(&id)?, Lookup::Absent(Absence::Missing));
/// store.mark_absent(id, Absence::Shallow);
/// assert_eq!(store.get(&id)?, Lookup::Absent(Absence::Shallow));
/// # Ok::<(), covalence_git_object::Error>(())
/// ```
#[derive(Debug, Clone)]
pub struct MemoryObjects {
    format: ObjectFormat,
    objects: HashMap<Oid, Object>,
    absent: BTreeMap<Oid, Absence>,
}

impl MemoryObjects {
    /// An empty store for a repository of `format`.
    pub fn new(format: ObjectFormat) -> Self {
        MemoryObjects {
            format,
            objects: HashMap::new(),
            absent: BTreeMap::new(),
        }
    }

    /// Store an object and return its ID, hashing it.
    pub fn insert(&mut self, kind: Kind, content: Bytes) -> Oid {
        let object = Object { kind, content };
        let id = object.id(self.format);
        self.absent.remove(&id);
        self.objects.insert(id, object);
        id
    }

    /// Store an object under the ID it is claimed to have, after checking
    /// that it hashes to it.
    ///
    /// - [`Error::Format`] if `id` has another format than the store.
    /// - [`Error::Corrupt`] if the object hashes to another ID.
    pub fn insert_claimed(&mut self, id: Oid, kind: Kind, content: Bytes) -> Result<(), Error> {
        self.format.expect(&id)?;
        let object = Object { kind, content };
        if object.id(self.format) != id {
            return Err(Error::Corrupt { id });
        }
        self.absent.remove(&id);
        self.objects.insert(id, object);
        Ok(())
    }

    /// Forget object `id`, returning it if it was held. Later reads answer
    /// [`Absence::Missing`], unless [`MemoryObjects::mark_absent`] says why.
    pub fn remove(&mut self, id: &Oid) -> Option<Object> {
        self.objects.remove(id)
    }

    /// Record why the store does not hold `id`, forgetting the object if it
    /// was held.
    pub fn mark_absent(&mut self, id: Oid, absence: Absence) {
        self.objects.remove(&id);
        self.absent.insert(id, absence);
    }

    /// The number of objects held.
    pub fn len(&self) -> usize {
        self.objects.len()
    }

    /// Whether the store holds no objects.
    pub fn is_empty(&self) -> bool {
        self.objects.is_empty()
    }

    /// The IDs of the objects held, in no particular order.
    pub fn ids(&self) -> impl Iterator<Item = &Oid> {
        self.objects.keys()
    }

    /// The objects held with their IDs, in no particular order.
    pub fn iter(&self) -> impl Iterator<Item = (&Oid, &Object)> {
        self.objects.iter()
    }
}

impl Objects for MemoryObjects {
    fn format(&self) -> ObjectFormat {
        self.format
    }

    fn get(&self, id: &Oid) -> Result<Lookup, Error> {
        self.format.expect(id)?;
        Ok(match self.objects.get(id) {
            Some(object) => Lookup::Found(object.clone()),
            None => Lookup::Absent(self.absent.get(id).copied().unwrap_or(Absence::Missing)),
        })
    }
}
