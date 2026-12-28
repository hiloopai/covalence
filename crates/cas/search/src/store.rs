use std::{collections::BTreeSet, sync::Arc};

use covalence_cas_client::{
    put_verified,
    record::{Link, Record},
};
use covalence_cas_trait::{Cas, CasExt, PutDrisl};
use covalence_lib_cache::{Cache, MemoryLruCache};
use covalence_lib_cid::Cid;

use crate::{
    Batch, DefaultEngine, Deleted, Engine, Error, Hit, Live, Manifest, Merge, Policy, Position,
    Query, Root, Schema, Segment, Sort,
    bundle::{Files, pack, unpack},
    error::input,
    query::check_order,
};

/// Search indexes on one content-addressed store, and their open segments.
///
/// - Every method takes a root and returns a new one. Nothing here remembers a
///   current root: the caller names it, for example with `covalence-cas-refs`.
/// - Each write stores its blocks before the manifest that needs them. Flush the
///   store before you publish the root.
/// - Open segments are shared by all roots, up to a number of bytes. To keep
///   blobs on a local disk too, pass a store with a cache, such as `VerifiedCas`.
/// - Calls block. In async code, run them on a thread for blocking work.
///
/// Open only roots from writers you trust. A block's CID shows that it is the
/// one the root names, not that its files are well formed.
pub struct SegmentStore<E: Engine = DefaultEngine> {
    cas: Arc<dyn Cas>,
    engine: Arc<E>,
    // The same blob can be read under two schemas, which name its fields differently.
    open: MemoryLruCache<(Schema, Cid), Arc<E::Reader>>,
}

impl SegmentStore {
    /// Use the default engine and settings, keeping up to `cache_bytes` of segments open.
    pub fn new(cas: Arc<dyn Cas>, cache_bytes: usize) -> Self {
        Self::with_engine(cas, cache_bytes, DefaultEngine::default())
    }
}

impl<E: Engine> SegmentStore<E> {
    /// Use this engine, keeping up to `cache_bytes` of segments open.
    pub fn with_engine(cas: Arc<dyn Cas>, cache_bytes: usize, engine: E) -> Self {
        Self {
            cas,
            engine: Arc::new(engine),
            open: MemoryLruCache::new(cache_bytes, None),
        }
    }

    /// Store an index with no documents.
    pub fn create(&self, schema: Schema) -> Result<Root, Error> {
        self.write(&Manifest::empty(schema))
    }

    /// Apply a batch and return the new root.
    ///
    /// - Writes one segment if the batch adds documents, and one manifest.
    /// - Reads every segment that is not open, to find what the batch removes.
    /// - Returns the same root if the batch changes nothing.
    pub fn append(&self, root: Root, batch: &Batch) -> Result<Root, Error> {
        let mut manifest = self.manifest(root)?;
        let doomed = batch.doomed(&manifest.schema)?;
        let before = manifest.clone();
        let readers = self.readers(&manifest.schema, &manifest.segments)?;
        for (segment, reader) in manifest.segments.iter_mut().zip(readers) {
            if let Some(reader) = reader {
                segment.deleted.extend(self.engine.find(&reader, &doomed)?);
            }
        }
        if !batch.add.is_empty() {
            let docs = u32::try_from(batch.add.len())
                .map_err(|_| input("a batch has too many documents"))?;
            let files = self.engine.build(&manifest.schema, &batch.add)?;
            manifest.segments.push(self.segment(&files, docs)?);
        }
        if manifest == before {
            return Ok(root);
        }
        self.write(&manifest)
    }

    /// Merge once if the policy asks for it, and return the new root.
    ///
    /// Call it after [`SegmentStore::append`], before publishing: one published
    /// root then has both, and no background job is needed. A call does at most
    /// one merge, of at most [`Policy::max_bytes`].
    pub fn compact(&self, root: Root, policy: &Policy) -> Result<Option<Root>, Error> {
        match self.merge(root, policy)? {
            Some(merge) => self.apply(root, &merge),
            None => Ok(None),
        }
    }

    /// Do the slow part of [`SegmentStore::compact`] without changing any root.
    ///
    /// Use it to merge beside a writer, then [`SegmentStore::apply`] the result.
    pub fn merge(&self, root: Root, policy: &Policy) -> Result<Option<Merge>, Error> {
        policy.check()?;
        let Manifest { schema, segments } = self.manifest(root)?;
        let Some(picked) = policy.pick(&segments) else {
            return Ok(None);
        };
        let inputs: Vec<Segment> = picked.into_iter().map(|at| segments[at].clone()).collect();
        let readers = self.readers(&schema, &inputs)?;
        let live: Vec<Live<'_, E::Reader>> = inputs
            .iter()
            .zip(&readers)
            .filter_map(|(segment, reader)| Some((&**reader.as_ref()?, &segment.deleted)))
            .collect();
        let output = if live.is_empty() {
            None
        } else {
            let docs = inputs
                .iter()
                .map(|segment| u64::from(segment.live()))
                .sum::<u64>();
            let docs = u32::try_from(docs).map_err(|_| input("a merge has too many documents"))?;
            Some(self.segment(&self.engine.merge(&schema, &live)?, docs)?)
        };
        Ok(Some(Merge { inputs, output }))
    }

    /// Put a finished merge into a root, or return `None` if another merge took its inputs.
    ///
    /// - `root` is the current root: the one the merge began at, or any later one.
    ///   Documents added or deleted since stay added or deleted.
    /// - Writes one manifest and reads no segments. If publishing the result
    ///   fails because the name moved again, apply the merge to the newer root.
    pub fn apply(&self, root: Root, merge: &Merge) -> Result<Option<Root>, Error> {
        merge
            .rebase(self.manifest(root)?)
            .map(|manifest| self.write(&manifest))
            .transpose()
    }

    /// Open a root for searching.
    ///
    /// Reads the manifest, and one blob for each segment that is not open and
    /// has live documents. The blobs are read in one batch.
    pub fn open(&self, root: Root) -> Result<Snapshot<E>, Error> {
        let Manifest { schema, segments } = self.manifest(root)?;
        let readers = self.readers(&schema, &segments)?;
        let segments = segments
            .into_iter()
            .zip(readers)
            .filter_map(|(segment, reader)| Some((reader?, segment.deleted)))
            .collect();
        Ok(Snapshot {
            engine: self.engine.clone(),
            schema,
            segments,
        })
    }

    /// The CID of every block that a root needs. See [`Manifest::blocks`].
    pub fn blocks(&self, root: Root) -> Result<BTreeSet<Cid>, Error> {
        self.manifest(root)?.blocks()
    }

    fn manifest(&self, root: Root) -> Result<Manifest, Error> {
        Ok(Manifest::load(&self.cas, root)?)
    }

    fn write(&self, manifest: &Manifest) -> Result<Root, Error> {
        let link = self.cas.put_bdasl(manifest.encode()?.into())?;
        Ok(link.try_into()?)
    }

    fn segment(&self, files: &Files, docs: u32) -> Result<Segment, Error> {
        let blob = pack(files)?;
        Ok(Segment {
            size: blob.len() as u64,
            blob: Link::from(put_verified(&self.cas, blob)?).try_into()?,
            format: E::FORMAT.to_owned(),
            docs,
            deleted: Deleted::default(),
        })
    }

    /// A reader for each segment, or `None` where nothing is alive.
    fn readers(
        &self,
        schema: &Schema,
        segments: &[Segment],
    ) -> Result<Vec<Option<Arc<E::Reader>>>, Error> {
        // A cached blob is not evidence that this root uses a readable format.
        if let Some(segment) = segments.iter().find(|s| s.format != E::FORMAT) {
            return Err(Error::Format {
                found: segment.format.clone(),
            });
        }
        let key = |segment: &Segment| (schema.clone(), segment.cid());
        let mut readers: Vec<_> = segments
            .iter()
            .map(|segment| self.open.get(&key(segment)).filter(|_| segment.live() > 0))
            .collect();
        let absent: Vec<usize> = (0..segments.len())
            .filter(|&at| readers[at].is_none() && segments[at].live() > 0)
            .collect();
        if absent.is_empty() {
            return Ok(readers);
        }
        let blobs: Vec<Cid> = absent.iter().map(|&at| segments[at].cid()).collect();
        let bytes = absent
            .iter()
            .try_fold(0u64, |total, &at| total.checked_add(segments[at].size))
            .ok_or(Error::Bundle {
                reason: "segment sizes overflow",
            })?;
        for (at, fact) in absent.into_iter().zip(self.cas.get_facts(&blobs, bytes)?) {
            let segment = &segments[at];
            let blob = segment.cid();
            let fact = fact.ok_or(Error::Missing { blob })?;
            let reader = Arc::new(
                self.engine
                    .open(schema, unpack(fact.bytes())?, segment.docs)?,
            );
            self.open
                .set(key(segment), reader.clone(), segment.size as usize, None);
            readers[at] = Some(reader);
        }
        Ok(readers)
    }
}

/// One root, open for searching. It never changes and reads nothing from the store.
pub struct Snapshot<E: Engine = DefaultEngine> {
    engine: Arc<E>,
    schema: Schema,
    segments: Vec<(Arc<E::Reader>, Deleted)>,
}

impl<E: Engine> Snapshot<E> {
    /// The declared fields.
    pub fn schema(&self) -> &Schema {
        &self.schema
    }

    /// The first `limit` documents that match, in order, after a position if given.
    ///
    /// Each pair of hits differs in some key or in ID, so pages neither repeat
    /// nor skip a hit.
    pub fn search(
        &self,
        query: &Query,
        order: &[Sort],
        limit: usize,
        after: Option<&Position>,
    ) -> Result<Vec<Hit>, Error> {
        query.check(&self.schema)?;
        check_order(order, after)?;
        let live: Vec<Live<'_, E::Reader>> = self
            .segments
            .iter()
            .map(|(reader, deleted)| (&**reader, deleted))
            .collect();
        if live.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        self.engine.search(&live, query, order, limit, after)
    }
}
