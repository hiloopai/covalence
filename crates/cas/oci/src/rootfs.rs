use std::{collections::BTreeMap, sync::Arc};

use covalence_cas_prolly::{Edit, Map};
use covalence_cas_trait::{Cas, GetExt};
use covalence_cas_vfs::{Delta, Path, Profile, Tree};
use covalence_lib_cid::{Bdasl, Blake3, Cid, Codec, Fact, Format};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;

use crate::Error;

const ROOT: &str = "vc.cov.fs.x1.oci.c20.f10";
const OVERLAY: &str = "vc.cov.fs.x1.oci.overlay";
pub(crate) const PORTABLE: Profile = Profile::CANDIDATE;

/// The extended metadata of one filesystem entry, including the root.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Metadata {
    /// Numeric user ID.
    pub uid: u32,
    /// Numeric group ID.
    pub gid: u32,
    /// Permission and special bits, without file type bits.
    pub mode: u16,
    /// Whole seconds from the Unix epoch, rounded down.
    pub mtime_seconds: i64,
    /// Nanoseconds after `mtime_seconds`.
    pub mtime_nanos: u32,
    /// `user.*` extended attribute names and their raw byte values.
    pub xattrs: BTreeMap<Bytes, Bytes>,
    /// The least member by path-key order if this inode has multiple names.
    pub hardlink: Option<Path>,
}

impl Metadata {
    pub(crate) fn implicit(mode: u16) -> Self {
        Self {
            uid: 0,
            gid: 0,
            mode,
            mtime_seconds: 0,
            mtime_nanos: 0,
            xattrs: BTreeMap::new(),
            hardlink: None,
        }
    }

    pub(crate) fn value(&self) -> Value {
        Value::List(vec![
            Value::Integer(self.uid.into()),
            Value::Integer(self.gid.into()),
            Value::Integer(self.mode.into()),
            Value::Integer(self.mtime_seconds),
            Value::Integer(self.mtime_nanos.into()),
            Value::List(
                self.xattrs
                    .iter()
                    .map(|(name, bytes)| {
                        Value::List(vec![
                            Value::Bytes(name.clone()),
                            Value::Bytes(bytes.clone()),
                        ])
                    })
                    .collect(),
            ),
            self.hardlink
                .as_ref()
                .map_or(Value::Null, |path| Value::Bytes(path.key().clone())),
        ])
    }

    fn from_value(value: &Value) -> Result<Self, Error> {
        let Value::List(fields) = value else {
            return Err(Error::Record);
        };
        let [
            Value::Integer(uid),
            Value::Integer(gid),
            Value::Integer(mode),
            Value::Integer(seconds),
            Value::Integer(nanos),
            Value::List(attrs),
            group,
        ] = fields.as_slice()
        else {
            return Err(Error::Record);
        };
        if !(0..=0o7777).contains(mode) || !(0..1_000_000_000).contains(nanos) {
            return Err(Error::Record);
        }
        let mut xattrs = BTreeMap::new();
        for attr in attrs {
            let Value::List(pair) = attr else {
                return Err(Error::Record);
            };
            let [Value::Bytes(name), Value::Bytes(bytes)] = pair.as_slice() else {
                return Err(Error::Record);
            };
            if !name.starts_with(b"user.")
                || !(6..=255).contains(&name.len())
                || name.contains(&0)
                || bytes.len() > 65536
                || xattrs
                    .last_key_value()
                    .is_some_and(|(last, _)| last >= name)
            {
                return Err(Error::Record);
            }
            xattrs.insert(name.clone(), bytes.clone());
        }
        let hardlink = match group {
            Value::Null => None,
            Value::Bytes(key) if !key.is_empty() => Some(Path::from_key(key.clone())?),
            _ => return Err(Error::Record),
        };
        Ok(Self {
            uid: (*uid).try_into().map_err(|_| Error::Record)?,
            gid: (*gid).try_into().map_err(|_| Error::Record)?,
            mode: *mode as u16,
            mtime_seconds: *seconds,
            mtime_nanos: *nanos as u32,
            xattrs,
            hardlink,
        })
    }
}

fn store_record(cas: &dyn Cas, kind: &str, links: &[Cid<Bdasl>]) -> Result<Cid<Bdasl>, Error> {
    let record = Value::List(
        std::iter::once(Value::String(kind.into()))
            .chain(links.iter().copied().map(Value::Link))
            .collect(),
    );
    let fact = Fact::<Blake3>::of(record.encode()?.into());
    let cid = Cid::<Bdasl>::from(*fact.claim()).with_codec(Codec::Drisl);
    if !cas.put_fact(fact.widen())?.same_multihash(&cid.into()) {
        return Err(Error::Rekeyed);
    }
    Ok(cid)
}

fn load_record<const N: usize>(
    cas: &dyn Cas,
    cid: Cid<Bdasl>,
    kind: &str,
) -> Result<[Cid<Bdasl>; N], Error> {
    if cid.format() != Format::DRISL_BLAKE3 {
        return Err(Error::Record);
    }
    let fact = cas.get_fact(&cid.into())?.ok_or(Error::Missing { cid })?;
    let Value::List(fields) = Value::decode(fact.bytes())? else {
        return Err(Error::Record);
    };
    let Some((Value::String(tag), links)) = fields.split_first() else {
        return Err(Error::Record);
    };
    if tag != kind || links.len() != N {
        return Err(Error::Record);
    }
    let mut result = [cid; N];
    for (link, slot) in links.iter().zip(&mut result) {
        match link {
            Value::Link(link) if link.format() == Format::DRISL_BLAKE3 => *slot = *link,
            _ => return Err(Error::Record),
        }
    }
    Ok(result)
}

/// An extended filesystem snapshot stored separately from the original OCI image.
#[derive(Clone)]
pub struct Rootfs {
    root: Cid<Bdasl>,
    tree: Tree,
    metadata: Map,
}

impl Rootfs {
    pub(crate) fn store(tree: Tree, metadata: Map) -> Result<Self, Error> {
        let root = store_record(&**tree.cas(), ROOT, &[tree.root(), metadata.root()])?;
        Ok(Self {
            root,
            tree,
            metadata,
        })
    }

    /// Check the snapshot record and open its children for lazy reads.
    ///
    /// This checks only the record itself, not the completeness of the tree
    /// or the agreement between its portable and metadata maps.
    pub fn open(cas: Arc<dyn Cas>, root: Cid<Bdasl>) -> Result<Self, Error> {
        let [tree, metadata] = load_record(&*cas, root, ROOT)?;
        Ok(Self {
            root,
            tree: Tree::open(cas.clone(), PORTABLE, tree),
            metadata: Map::open(cas, metadata),
        })
    }

    /// Return the CID that binds both the file tree and its extended metadata.
    pub fn root(&self) -> Cid<Bdasl> {
        self.root
    }

    /// Borrow the portable file tree, which omits extended metadata.
    pub fn tree(&self) -> &Tree {
        &self.tree
    }

    /// Read the checked metadata at `path`, or `None` for an absent path.
    pub fn metadata(&self, path: &Path) -> Result<Option<Metadata>, Error> {
        let value = self.metadata.get(path.key())?;
        if !path.is_root() && self.tree.lookup(path)?.is_some() != value.is_some() {
            return Err(Error::Record);
        }
        if path.is_root() && value.is_none() {
            return Err(Error::Record);
        }
        value.as_ref().map(Metadata::from_value).transpose()
    }

    pub(crate) fn checked_metadata(&self) -> Result<BTreeMap<Path, Metadata>, Error> {
        self.metadata.verify()?;
        self.metadata
            .range(..)?
            .map(|item| {
                let (key, value) = item?;
                Ok((Path::from_key(key)?, Metadata::from_value(&value)?))
            })
            .collect()
    }

    /// Store an overlay from this basis to `result` on the result's store.
    ///
    /// It contains a portable tree delta and changed metadata values only.
    /// It does not copy unchanged data or flush the store.
    pub fn diff(&self, result: &Self) -> Result<Cid<Bdasl>, Error> {
        let (delta, _) = self.tree.diff(&result.tree)?;
        let cas = result.tree.cas();
        let edits = self
            .metadata
            .diff(&result.metadata)?
            .into_iter()
            .map(|change| (change.key, change.new.unwrap_or(Value::Null)));
        let metadata = Map::build(cas.clone(), edits)?;
        store_record(
            &**cas,
            OVERLAY,
            &[self.root, result.root, delta, metadata.root()],
        )
    }

    /// Replay an overlay on its named basis and check the resulting root.
    ///
    /// The local store must have the overlay and any new content it names.
    /// A successful replay does not flush or prove completeness of file data.
    pub fn apply(&self, overlay: Cid<Bdasl>) -> Result<Self, Error> {
        let cas = self.tree.cas();
        let [basis, result, delta, metadata] = load_record(&**cas, overlay, OVERLAY)?;
        if basis != self.root {
            return Err(Error::Overlay);
        }
        let tree = self.tree.apply(&Delta::load(&**cas, delta)?)?;
        let updates = Map::open(cas.clone(), metadata);
        let mut edits = Vec::new();
        for item in updates.range(..)? {
            let (key, value) = item?;
            let path = Path::from_key(key.clone())?;
            if value == Value::Null {
                if path.is_root()
                    || tree.lookup(&path)?.is_some()
                    || self.metadata.get(&key)?.is_none()
                {
                    return Err(Error::Record);
                }
                edits.push(Edit::Remove(key));
            } else {
                Metadata::from_value(&value)?;
                if (!path.is_root() && tree.lookup(&path)?.is_none())
                    || self.metadata.get(&key)? == Some(value.clone())
                {
                    return Err(Error::Record);
                }
                edits.push(Edit::Insert(key, value));
            }
        }
        let rebuilt = Self::store(tree, self.metadata.apply(edits)?)?;
        if rebuilt.root != result {
            return Err(Error::Overlay);
        }
        Ok(rebuilt)
    }
}
