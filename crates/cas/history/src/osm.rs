//! Regional OpenStreetMap cuts and complete, bounded history archives.

mod ingest;

use std::collections::{BTreeMap, BTreeSet};

use covalence_lib_cid::Codec;
use covalence_lib_dasl::Value;

pub use ingest::validate_pbf;

use crate::{Error, Link, Manifest, Projection, Result, Store, block, get, invalid, timestamp};

/// One regional baseline or replication sequence.
pub struct Osm {
    /// Replication feed URL.
    pub feed: String,
    /// Sequence in this feed.
    pub sequence: u64,
    /// Inclusive cutoff in whole seconds, UTC.
    pub utc: String,
    /// Read a PBF snapshot if true or a gzip change if false.
    pub baseline: bool,
}

impl Osm {
    /// Name of this translation in the manifest.
    pub const TRANSLATION: &str = "osm.regional-cut/v1";
    const BASE: &str = "osmium.pbf-snapshot/zlib-v1";
    const DIFF: &str = "osmChange.0.6/gzip-v1";

    /// Name the format for a baseline or a change.
    pub fn schema(baseline: bool) -> &'static str {
        if baseline { Self::BASE } else { Self::DIFF }
    }
}

/// One PBF archive with its independently supplied cutoff.
pub struct OsmHistory {
    /// Inclusive cutoff in whole seconds, UTC.
    pub through: String,
}

impl OsmHistory {
    /// Name of this translation in the manifest.
    pub const TRANSLATION: &str = "osm.full-history/v1";
    /// Compressed archive format.
    pub const INPUT_SCHEMA: &str = "osmium.pbf-history/zlib-v1";
}

pub(crate) fn validate(schema: &str, d: &Projection) -> Result<()> {
    d.check_roots(&[("objects", Codec::Drisl), ("geometry", Codec::Drisl)])?;
    d.check_cursor(&["boundary", "sequence", "utc", "feed", "objects"])?;
    if !matches!(schema, Osm::BASE | Osm::DIFF) || d.text("boundary")? != "end-of-sequence" {
        return Err(invalid("expected a complete OSM cut"));
    }
    d.count("objects")?;
    d.count("sequence")?;
    timestamp(d.text("utc")?)?;
    if !d.text("feed")?.starts_with("https://") {
        return Err(invalid("expected regional replication feed URL"));
    }
    Ok(())
}

pub(crate) fn validate_history(schema: &str, d: &Projection) -> Result<()> {
    d.check_roots(&[("history", Codec::Drisl)])?;
    d.check_cursor(&["boundary", "through", "objects", "versions"])?;
    if schema != OsmHistory::INPUT_SCHEMA || d.text("boundary")? != "end-of-archive" {
        return Err(invalid("expected a complete OSM history archive"));
    }
    timestamp(d.text("through")?)?;
    if !(1..=d.count("versions")?).contains(&d.count("objects")?) {
        return Err(invalid("invalid OSM history counts"));
    }
    Ok(())
}

/// An OpenStreetMap object kind in index key order.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum Kind {
    /// Point at a longitude and latitude.
    Node,
    /// Named roles referencing objects.
    Relation,
    /// Ordered sequence of node references.
    Way,
}

impl Kind {
    /// Parse an XML element or a query kind.
    pub fn parse(name: &str) -> Result<Self> {
        match name {
            "node" => Ok(Self::Node),
            "relation" => Ok(Self::Relation),
            "way" => Ok(Self::Way),
            _ => Err(invalid("unknown OSM object kind")),
        }
    }

    /// Return the XML element name.
    pub fn name(self) -> &'static str {
        match self {
            Self::Node => "node",
            Self::Relation => "relation",
            Self::Way => "way",
        }
    }

    fn key(self, id: i64) -> [u8; 9] {
        let mut key = [self.name().as_bytes()[0]; 9];
        key[1..].copy_from_slice(&id.to_be_bytes());
        key
    }
}

/// Kind and positive ID identifying one object.
pub type ObjectId = (Kind, i64);

fn identity(key: &[u8]) -> Result<ObjectId> {
    let kind = match key.first() {
        Some(b'n') => Kind::Node,
        Some(b'w') => Kind::Way,
        Some(b'r') => Kind::Relation,
        _ => return Err(malformed()),
    };
    let number = key[1..].try_into().map_err(invalid)?;
    Ok((kind, positive(i64::from_be_bytes(number))?))
}

fn positive(n: i64) -> Result<i64> {
    if n <= 0 {
        return Err(invalid("expected a positive OSM ID or version"));
    }
    Ok(n)
}

fn malformed() -> Error {
    invalid("invalid OSM index entry")
}

fn list(v: Value) -> Result<Vec<Value>> {
    match v {
        Value::List(items) => Ok(items),
        _ => Err(malformed()),
    }
}

fn fields<const N: usize>(v: Value) -> Result<[Value; N]> {
    list(v)?.try_into().map_err(|_| malformed())
}

fn read(store: &Store, cid: Link) -> Result<Value> {
    Value::decode(&block(store, cid)?).map_err(invalid)
}

/// Longitude and latitude in ten-millionths of a degree.
pub type Point = [i64; 2];

/// The geometry of a visible object.
#[derive(Debug, PartialEq, Eq)]
pub enum Geometry {
    /// Longitude and latitude.
    Node(Point),
    /// Node IDs in traversal order.
    Way(Vec<i64>),
    /// Member kind, ID and role, in source order.
    Relation(Vec<(String, i64, String)>),
}

impl Geometry {
    fn parse(kind: Kind, value: Value) -> Result<Self> {
        use Value::{Integer, String};
        match kind {
            Kind::Node => match fields(value)? {
                [Integer(x), Integer(y)] => Ok(Self::Node([x, y])),
                _ => Err(malformed()),
            },
            Kind::Way => {
                let nodes = list(value)?.into_iter().map(|v| match v {
                    Integer(n) => positive(n),
                    _ => Err(malformed()),
                });
                Ok(Self::Way(nodes.collect::<Result<_>>()?))
            }
            Kind::Relation => {
                let refs = list(value)?.into_iter().map(|v| match fields(v)? {
                    [String(k), Integer(n), String(role)] => Ok((k, positive(n)?, role)),
                    _ => Err(malformed()),
                });
                Ok(Self::Relation(refs.collect::<Result<_>>()?))
            }
        }
    }
}

/// One observation with its position in the retained source.
#[derive(Debug, PartialEq, Eq)]
pub struct Version {
    /// Positive version number.
    pub version: i64,
    /// Source timestamp in whole seconds, UTC.
    pub timestamp: String,
    /// Visible geometry, or None for a deletion.
    pub geometry: Option<Geometry>,
    /// Tag keys and values in source order.
    pub tags: Vec<[String; 2]>,
    /// Zero-based position of the object in the source.
    pub ordinal: i64,
    /// CID of the retained source.
    pub raw_root: String,
}

fn versions(value: Value, kind: Kind, raw_root: &str) -> Result<Vec<Version>> {
    use Value::{Bool, Integer, String};
    let mut out = Vec::new();
    let mut last = 0;
    for row in list(value)? {
        let [
            Integer(version),
            String(ts),
            Bool(live),
            shape,
            tags,
            Integer(ordinal),
        ] = fields(row)?
        else {
            return Err(malformed());
        };
        if version <= last || ordinal < 0 || (!live && shape != Value::Null) {
            return Err(malformed());
        }
        last = version;
        let tags = list(tags)?.into_iter().map(|tag| match fields(tag)? {
            [String(k), String(v)] => Ok([k, v]),
            _ => Err(malformed()),
        });
        out.push(Version {
            version,
            timestamp: ts,
            geometry: live.then(|| Geometry::parse(kind, shape)).transpose()?,
            tags: tags.collect::<Result<_>>()?,
            ordinal,
            raw_root: raw_root.to_owned(),
        });
    }
    Ok(out)
}

fn cuts<'a>(manifests: &'a [Manifest], utc: &str) -> Result<Vec<&'a Manifest>> {
    timestamp(utc)?;
    let mut seen = BTreeMap::new();
    let mut included = Vec::new();
    let mut previous: Option<&Projection> = None;
    let mut exact = false;
    for manifest in manifests {
        manifest.check(Osm::TRANSLATION)?;
        let cut = &manifest.derived;
        let seq = cut.count("sequence")?;
        let error = |reason, expected| Error::Sequence {
            reason,
            expected,
            received: seq,
        };
        if let Some(old) = seen.insert(seq, manifest) {
            if old != manifest {
                return Err(error("conflicting regional sequence", Some(seq)));
            }
            continue;
        }
        let time = cut.text("utc")?;
        if let Some(prior) = previous {
            let expected = prior.count("sequence")?.checked_add(1);
            if expected != Some(seq) {
                return Err(error("missing regional sequence", expected));
            }
            if manifest.input_schema != Osm::DIFF
                || cut.text("feed")? != prior.text("feed")?
                || time <= prior.text("utc")?
            {
                return Err(error("invalid regional change", expected));
            }
        } else if manifest.input_schema != Osm::BASE {
            return Err(error("missing regional baseline", None));
        }
        if time <= utc {
            included.push(manifest);
            exact = time == utc;
        }
        previous = Some(cut);
    }
    if !exact {
        return Err(invalid("outside published cuts"));
    }
    Ok(included)
}

/// Read all observations of one object through an exact published cut.
pub fn history(
    store: &Store,
    manifests: &[Manifest],
    (kind, id): ObjectId,
    utc: &str,
) -> Result<Vec<Version>> {
    let key = kind.key(positive(id)?);
    let mut out = Vec::new();
    for m in cuts(manifests, utc)? {
        if let Some(rows) = get(store, m.derived.root("objects")?, &key)? {
            out.extend(versions(rows, kind, &m.raw_root)?);
        }
    }
    Ok(out)
}

/// A closed longitude and latitude box in ten-millionths of a degree.
#[derive(Clone, Copy)]
pub struct Bounds([i64; 4]);

impl Bounds {
    /// Validate the west, south, east and north edges.
    pub fn new([w, s, e, n]: [i64; 4]) -> Result<Self> {
        if w < -1_800_000_000
            || w > e
            || e > 1_800_000_000
            || s < -900_000_000
            || s > n
            || n > 900_000_000
        {
            return Err(invalid("invalid E7 bounding box"));
        }
        Ok(Self([w, s, e, n]))
    }

    fn contains(self, [x, y]: Point) -> bool {
        let [w, s, e, n] = self.0;
        (w..=e).contains(&x) && (s..=n).contains(&y)
    }
}

/// Object IDs and unresolved references at a published cut.
#[derive(Default)]
pub struct Spatial {
    /// IDs of nodes inside the box.
    pub nodes: Vec<i64>,
    /// IDs of ways with any vertex inside the box.
    pub ways: Vec<i64>,
    /// Distinct unresolved way-node pairs across the cut.
    pub missing: Vec<(i64, i64)>,
}

/// Select live nodes and any ways referring to them through an exact cut.
pub fn bbox(store: &Store, manifests: &[Manifest], utc: &str, bounds: Bounds) -> Result<Spatial> {
    let mut nodes = BTreeMap::new();
    let mut ways = BTreeMap::new();
    for cut in cuts(manifests, utc)? {
        for row in list(read(store, cut.derived.root("geometry")?)?)? {
            let [Value::String(kind), Value::Integer(id), shape] = fields(row)? else {
                return Err(malformed());
            };
            match (kind.as_str(), shape) {
                ("n", Value::Null) => {
                    nodes.remove(&id);
                }
                ("w", Value::Null) => {
                    ways.remove(&id);
                }
                ("n", shape) => {
                    if let Geometry::Node(p) = Geometry::parse(Kind::Node, shape)? {
                        nodes.insert(id, bounds.contains(p));
                    }
                }
                ("w", shape) => {
                    if let Geometry::Way(refs) = Geometry::parse(Kind::Way, shape)? {
                        ways.insert(id, refs);
                    }
                }
                _ => return Err(malformed()),
            }
        }
    }
    let mut out = Spatial::default();
    let mut missing = BTreeSet::new();
    for (id, refs) in ways {
        let mut inside = false;
        for target in refs {
            if let Some(hit) = nodes.get(&target) {
                inside |= *hit;
            } else {
                missing.insert((id, target));
            }
        }
        if inside {
            out.ways.push(id);
        }
    }
    out.nodes = nodes
        .into_iter()
        .filter_map(|(id, inside)| inside.then_some(id))
        .collect();
    out.missing = missing.into_iter().collect();
    Ok(out)
}

/// The state of one object at a requested time or version.
pub enum ObjectState {
    /// An observation, including a possible deletion.
    Observed(Version),
    /// No observation.
    Absent,
    /// Inclusive endpoints of an unobserved interval.
    Gap(i64, i64),
}

impl ObjectState {
    /// State name used by the history readers.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Observed(v) if v.geometry.is_some() => "visible",
            Self::Observed(_) => "deleted",
            Self::Absent => "absent",
            Self::Gap(_, _) => "version-gap",
        }
    }
}

fn at(rows: Vec<Version>, utc: &str) -> ObjectState {
    let mut following = None;
    for v in rows.into_iter().rev() {
        if v.timestamp.as_str() <= utc {
            if let Some(next) = following
                && v.version < next - 1
                && v.timestamp != utc
            {
                return ObjectState::Gap(v.version + 1, next - 1);
            }
            return ObjectState::Observed(v);
        }
        following = Some(v.version);
    }
    match following {
        Some(next) if next > 1 => ObjectState::Gap(1, next - 1),
        _ => ObjectState::Absent,
    }
}

/// Unresolved references and missing version intervals across an entire snapshot.
#[derive(Default)]
pub struct Gaps {
    /// Referring object, target and target state in first-reference order.
    pub missing: Vec<(ObjectId, ObjectId, &'static str)>,
    /// Inclusive endpoints of each unobserved interval.
    pub versions: BTreeMap<ObjectId, (i64, i64)>,
}

/// Visible objects and uncertainty at a point in time.
#[derive(Default)]
pub struct Snapshot {
    /// Objects known to be visible.
    pub objects: BTreeMap<ObjectId, Version>,
    /// Missing references and uncertain objects.
    pub gaps: Gaps,
}

/// Geometry matching a box, with gaps from the full snapshot.
#[derive(Default)]
pub struct HistorySpatial {
    /// Visible nodes in bounds.
    pub nodes: BTreeMap<i64, Version>,
    /// Visible ways with a node in bounds.
    pub ways: BTreeMap<i64, Version>,
    /// Coordinates in each way's reference order, or None for unresolved nodes.
    pub vertices: BTreeMap<i64, Vec<Option<Point>>>,
    /// Missing references and uncertain objects.
    pub gaps: Gaps,
}

/// A point index and ordered history shards for one verified archive.
pub struct Archive {
    store: Store,
    through: String,
    raw_root: String,
    index: Link,
    shards: Vec<Link>,
}

impl Archive {
    /// Open the indexes of an archive after verifying its manifest against a pin.
    pub fn open(store: Store, manifest: &Manifest) -> Result<Self> {
        manifest.check(OsmHistory::TRANSLATION)?;
        let root = manifest.derived.root("history")?;
        let [Value::Link(index), Value::List(shards)] = fields(read(&store, root)?)? else {
            return Err(malformed());
        };
        let shards = shards
            .into_iter()
            .map(|v| match v {
                Value::Link(link) => Ok(link),
                _ => Err(malformed()),
            })
            .collect::<Result<_>>()?;
        Ok(Self {
            store,
            through: manifest.derived.text("through")?.into(),
            raw_root: manifest.raw_root.clone(),
            index,
            shards,
        })
    }

    fn check_time(&self, utc: &str) -> Result<()> {
        timestamp(utc)?;
        if utc > self.through.as_str() {
            return Err(invalid("query follows the archive cutoff"));
        }
        Ok(())
    }

    fn rows(&self, (kind, id): ObjectId) -> Result<Vec<Version>> {
        let key = kind.key(positive(id)?);
        let Some(position) = get(&self.store, self.index, &key)? else {
            return Ok(vec![]);
        };
        let [Value::Link(shard), Value::Integer(offset)] = fields(position)? else {
            return Err(malformed());
        };
        let mut members = list(read(&self.store, shard)?)?;
        let offset = usize::try_from(offset).map_err(invalid)?;
        if offset >= members.len() {
            return Err(malformed());
        }
        let [Value::Bytes(stored), rows] = fields(members.swap_remove(offset))? else {
            return Err(malformed());
        };
        if stored.as_ref() != key {
            return Err(invalid("OSM history index points to the wrong object"));
        }
        versions(rows, kind, &self.raw_root)
    }

    /// Read an exact version or report a missing interval in the observed range.
    pub fn object_version(&self, id: ObjectId, version: i64) -> Result<ObjectState> {
        positive(version)?;
        let mut last = 0;
        for row in self.rows(id)? {
            if row.version == version {
                return Ok(ObjectState::Observed(row));
            }
            if row.version > version {
                return Ok(ObjectState::Gap(last + 1, row.version - 1));
            }
            last = row.version;
        }
        Ok(ObjectState::Absent)
    }

    /// Read an object at an inclusive UTC timestamp, reporting unobserved gaps.
    pub fn object_at(&self, id: ObjectId, utc: &str) -> Result<ObjectState> {
        self.check_time(utc)?;
        Ok(at(self.rows(id)?, utc))
    }

    /// Scan live objects and report uncertain versions and unresolved references.
    pub fn snapshot(&self, utc: &str) -> Result<Snapshot> {
        self.check_time(utc)?;
        let mut snapshot = Snapshot::default();
        let mut unavailable = BTreeMap::new();
        for &shard in &self.shards {
            for entry in list(read(&self.store, shard)?)? {
                let [Value::Bytes(key), rows] = fields(entry)? else {
                    return Err(malformed());
                };
                let id = identity(&key)?;
                let state = at(versions(rows, id.0, &self.raw_root)?, utc);
                match state {
                    ObjectState::Observed(row) if row.geometry.is_some() => {
                        snapshot.objects.insert(id, row);
                    }
                    _ => {
                        unavailable.insert(id, state.name());
                        if let ObjectState::Gap(a, b) = state {
                            snapshot.gaps.versions.insert(id, (a, b));
                        }
                    }
                }
            }
        }
        for (&id, version) in &snapshot.objects {
            let mut seen = BTreeSet::new();
            let mut reference = |target| {
                if !snapshot.objects.contains_key(&target) && seen.insert(target) {
                    let state = unavailable.get(&target).copied().unwrap_or("absent");
                    snapshot.gaps.missing.push((id, target, state));
                }
            };
            match &version.geometry {
                Some(Geometry::Way(nodes)) => {
                    for &node in nodes {
                        reference((Kind::Node, node));
                    }
                }
                Some(Geometry::Relation(members)) => {
                    for (kind, oid, _) in members {
                        reference((Kind::parse(kind)?, *oid));
                    }
                }
                _ => {}
            }
        }
        Ok(snapshot)
    }

    /// Select live nodes in bounds and ways with at least one such vertex.
    pub fn bbox(&self, utc: &str, bounds: Bounds) -> Result<HistorySpatial> {
        let snapshot = self.snapshot(utc)?;
        let mut out = HistorySpatial {
            gaps: snapshot.gaps,
            ..Default::default()
        };
        let mut points = BTreeMap::new();
        // Kind order puts every node before the first way.
        for ((_, id), version) in snapshot.objects {
            match &version.geometry {
                Some(Geometry::Node(p)) => {
                    points.insert(id, *p);
                    if bounds.contains(*p) {
                        out.nodes.insert(id, version);
                    }
                }
                Some(Geometry::Way(nodes)) if nodes.iter().any(|n| out.nodes.contains_key(n)) => {
                    out.vertices
                        .insert(id, nodes.iter().map(|n| points.get(n).copied()).collect());
                    out.ways.insert(id, version);
                }
                _ => {}
            }
        }
        Ok(out)
    }
}
