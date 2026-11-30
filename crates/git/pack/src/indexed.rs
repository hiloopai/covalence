use covalence_git_object::{Error as ObjectError, Object, Objects, Oid};

use crate::{Error, Idx, Pack, ReadAt, Resolved};

impl<R: ReadAt> Pack<R> {
    /// Decode each indexed object, checking named delta bases against their IDs.
    ///
    /// Tries this index before consulting `external`, which must expose only
    /// authorized bases. An absent base fails the read. Limits paths to 64
    /// deltas, including recursive reference deltas. As with the local pack
    /// reader, the returned top-level ID is an index claim to check at import.
    pub fn objects<'a, I: ReadAt>(
        &'a self,
        index: &'a Idx<I>,
        external: &'a dyn Objects,
    ) -> Result<impl Iterator<Item = Result<(Oid, Object), Error>> + 'a, Error> {
        if self.format() != index.format() || self.format() != external.format() {
            return Err(Error::Idx {
                what: "object format mismatch",
            });
        }
        if self.count() != index.count() {
            return Err(Error::Idx { what: "pack count" });
        }
        Ok((0..index.count()).map(move |row| {
            let id = index.id(row)?;
            let (kind, bytes) = self.resolve(index, external, index.offset(row)?, 64)?;
            Ok((id, Object::new(kind, bytes)))
        }))
    }

    fn resolve<I: ReadAt>(
        &self,
        index: &Idx<I>,
        external: &dyn Objects,
        offset: u64,
        depth: usize,
    ) -> Result<Resolved, Error> {
        self.object(offset, depth, &|id, left| {
            let (kind, bytes) = if let Some(offset) = index.find(id)? {
                self.resolve(index, external, offset, left)?
            } else if let Some(object) = external.get(id)?.found() {
                (object.kind, object.content.to_vec())
            } else {
                return Ok(None);
            };
            if self.format().hash_object_checked(kind, &bytes)? != *id {
                return Err(ObjectError::Corrupt { id: *id }.into());
            }
            Ok(Some((kind, bytes)))
        })
    }
}
