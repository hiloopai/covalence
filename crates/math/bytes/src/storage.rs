//! Authenticated storage artifacts for typed lists, with explicit loading.
//!
//! Segment CIDs name tagged storage nodes, not mathematical list terms. A node
//! contains ordered links to other segments; ordinary DASL links in a logical
//! list never acquire this interpretation. Loading authenticates every block,
//! checks the type and leaf syntax, and returns ordinary compact list syntax.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use covalence_lib_cid::{Bdasl, Cid, Fact};
use covalence_lib_dasl::Value;

/// A storage artifact identifier, intentionally distinct from term/proof APIs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct SegmentCid(pub Cid<Bdasl>);

/// Explicit operation budgets. Failure returns no list and grants no truth.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Maximum recursive segment depth, including the root (default 64).
    pub max_depth: usize,
    /// Segment visits per load, including repeated shared leaves (100,000).
    pub max_visits: usize,
    /// Maximum output list elements per load (1,000,000).
    pub max_elements: usize,
    /// Maximum authenticated block size before decoding (16 MiB).
    pub max_block_bytes: usize,
    /// Maximum total fetched bytes per load (64 MiB).
    pub max_fetched_bytes: usize,
    /// Maximum encoded bytes retained in the decoded cache (64 MiB).
    /// This bounds encoded size; container allocation overhead is additional.
    pub max_cache_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_depth: 64,
            max_visits: 100_000,
            max_elements: 1_000_000,
            max_block_bytes: 16 * 1024 * 1024,
            max_fetched_bytes: 64 * 1024 * 1024,
            max_cache_bytes: 64 * 1024 * 1024,
        }
    }
}

/// Errors owned by this untrusted storage layer.
#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    Missing(SegmentCid),
    Source(String),
    Authentication,
    Malformed(&'static str),
    Type,
    Validation(String),
    Cycle(SegmentCid),
    Limit(&'static str),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing(cid) => write!(f, "missing segment {}", cid.0),
            Self::Source(error) => write!(f, "segment store: {error}"),
            Self::Authentication => write!(f, "segment bytes do not authenticate their CID"),
            Self::Malformed(message) => write!(f, "malformed segment: {message}"),
            Self::Type => write!(f, "segment element type mismatch"),
            Self::Validation(error) => write!(f, "segment leaf validation: {error}"),
            Self::Cycle(cid) => write!(f, "cyclic segment {}", cid.0),
            Self::Limit(name) => write!(f, "segment {name} limit exceeded"),
        }
    }
}

impl std::error::Error for Error {}

fn record(tag: &str, element: Value, field: &str, payload: Value) -> Value {
    Value::Map(BTreeMap::from([
        ("$type".into(), Value::String(tag.into())),
        ("element".into(), element),
        (field.into(), payload),
    ]))
}

/// A compact typed mathematical list term, without expansion to cons nodes.
#[must_use]
pub fn list(element: Value, items: Vec<Value>) -> Value {
    record("vc.cov.tm#list", element, "items", Value::List(items))
}

/// Typed leaf artifact. Each item must later pass the checked term decoder.
#[must_use]
pub fn leaf(element: Value, items: Vec<Value>) -> Value {
    record(
        "vc.cov.storage#listLeaf",
        element,
        "items",
        Value::List(items),
    )
}

/// Ordered tree node. Links refer to storage artifacts, never theorem truth.
#[must_use]
pub fn node(element: Value, children: &[SegmentCid]) -> Value {
    record(
        "vc.cov.storage#listNode",
        element,
        "segments",
        Value::List(children.iter().map(|cid| Value::Link(cid.0)).collect()),
    )
}

/// Authenticate-able artifact bytes and its storage identifier.
///
/// # Errors
/// Propagates invalid/deep DASL encoding errors.
pub fn encode(value: &Value) -> Result<(SegmentCid, Vec<u8>), covalence_lib_dasl::Error> {
    let bytes = value.encode()?;
    let cid = value.cid()?;
    Ok((SegmentCid(cid), bytes))
}

enum Kind {
    Leaf(Vec<Value>),
    Node(Vec<SegmentCid>),
}

struct Validated {
    element: Value,
    kind: Kind,
    /// Recomputed from validated children; never a stored claim.
    length: usize,
}

struct Budget {
    visits: usize,
    fetched_bytes: usize,
}

/// A bounded cache of authenticated, decoded and fully validated segments.
///
/// It is untrusted optimization state and cannot return a theorem. Construct a
/// fresh loader when the term-decoder policy changes. Cache entries retain no
/// caller-supplied lengths or range claims. The cache may be cleared at any time.
pub struct Loader {
    limits: Limits,
    cache: BTreeMap<SegmentCid, Arc<Validated>>,
    cache_bytes: usize,
}

impl Default for Loader {
    fn default() -> Self {
        Self::new(Limits::default())
    }
}

impl Loader {
    #[must_use]
    pub fn new(limits: Limits) -> Self {
        Self {
            limits,
            cache: BTreeMap::new(),
            cache_bytes: 0,
        }
    }

    pub fn clear(&mut self) {
        self.cache.clear();
        self.cache_bytes = 0;
    }

    #[must_use]
    pub fn cached_segments(&self) -> usize {
        self.cache.len()
    }

    /// Explicit typed interpretation boundary from a segment tree to a list.
    ///
    /// `fetch` returns untrusted bytes. `validate` must check the whole ordinary
    /// list term, including exact element types; a kernel term decoder is the
    /// intended callback. Neither callback success nor this returned Value
    /// conveys theorem truth. Repeated segment links repeat their elements in
    /// logical order; balancing has no effect on that order.
    ///
    /// # Errors
    /// Rejects missing/wrong bytes, malformed types/links, cycles and budgets.
    pub fn load(
        &mut self,
        root: SegmentCid,
        element: &Value,
        mut fetch: impl FnMut(SegmentCid) -> Result<Option<Vec<u8>>, String>,
        mut validate: impl FnMut(&Value) -> Result<(), String>,
    ) -> Result<Value, Error> {
        let mut budget = Budget {
            visits: 0,
            fetched_bytes: 0,
        };
        let mut active = BTreeSet::new();
        let mut output = Vec::new();
        self.visit(
            root,
            element,
            1,
            &mut budget,
            &mut active,
            &mut output,
            &mut fetch,
            &mut validate,
        )?;
        let result = list(element.clone(), output);
        // Recheck even a cache-only result with the current checked decoder.
        // This prevents a caller changing validation policy from accepting an
        // earlier cache entry without revalidating the returned mathematical term.
        validate(&result).map_err(Error::Validation)?;
        Ok(result)
    }

    #[allow(clippy::too_many_arguments)]
    fn visit(
        &mut self,
        cid: SegmentCid,
        element: &Value,
        depth: usize,
        budget: &mut Budget,
        active: &mut BTreeSet<SegmentCid>,
        output: &mut Vec<Value>,
        fetch: &mut impl FnMut(SegmentCid) -> Result<Option<Vec<u8>>, String>,
        validate: &mut impl FnMut(&Value) -> Result<(), String>,
    ) -> Result<usize, Error> {
        if depth > self.limits.max_depth {
            return Err(Error::Limit("depth"));
        }
        budget.visits = budget.visits.checked_add(1).ok_or(Error::Limit("visits"))?;
        if budget.visits > self.limits.max_visits {
            return Err(Error::Limit("visits"));
        }
        if !active.insert(cid) {
            return Err(Error::Cycle(cid));
        }
        let result = self.visit_inner(cid, element, depth, budget, active, output, fetch, validate);
        active.remove(&cid);
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn visit_inner(
        &mut self,
        cid: SegmentCid,
        element: &Value,
        depth: usize,
        budget: &mut Budget,
        active: &mut BTreeSet<SegmentCid>,
        output: &mut Vec<Value>,
        fetch: &mut impl FnMut(SegmentCid) -> Result<Option<Vec<u8>>, String>,
        validate: &mut impl FnMut(&Value) -> Result<(), String>,
    ) -> Result<usize, Error> {
        let (mut cached, encoded_size) = if let Some(cached) = self.cache.get(&cid) {
            (cached.clone(), None)
        } else {
            if cid.0.codec() != covalence_lib_cid::Multicodec::DAG_CBOR {
                return Err(Error::Malformed("storage segments must use DRISL"));
            }
            let bytes = fetch(cid)
                .map_err(Error::Source)?
                .ok_or(Error::Missing(cid))?;
            if bytes.len() > self.limits.max_block_bytes {
                return Err(Error::Limit("block bytes"));
            }
            budget.fetched_bytes = budget
                .fetched_bytes
                .checked_add(bytes.len())
                .ok_or(Error::Limit("fetched bytes"))?;
            if budget.fetched_bytes > self.limits.max_fetched_bytes {
                return Err(Error::Limit("fetched bytes"));
            }
            let encoded_size = bytes.len();
            let fact = Fact::new(cid.0, bytes.into()).map_err(|_| Error::Authentication)?;
            let value =
                Value::from_fact(&fact).map_err(|_| Error::Malformed("invalid DASL encoding"))?;
            (
                Arc::new(parse(
                    value,
                    element,
                    self.limits.max_elements.saturating_sub(output.len()),
                    self.limits.max_visits.saturating_sub(budget.visits),
                    validate,
                )?),
                Some(encoded_size),
            )
        };
        if cached.element != *element {
            return Err(Error::Type);
        }
        let start = output.len();
        match &cached.kind {
            Kind::Leaf(items) => {
                let total = output
                    .len()
                    .checked_add(items.len())
                    .ok_or(Error::Limit("elements"))?;
                if total > self.limits.max_elements {
                    return Err(Error::Limit("elements"));
                }
                output.extend_from_slice(items);
            }
            Kind::Node(children) => {
                for child in children {
                    self.visit(
                        *child,
                        element,
                        depth + 1,
                        budget,
                        active,
                        output,
                        fetch,
                        validate,
                    )?;
                }
            }
        }
        let length = output.len() - start;
        if encoded_size.is_none() && cached.length != length {
            // A cache is never allowed to introduce a contradictory length.
            return Err(Error::Malformed("inconsistent cache length"));
        }
        if let Some(encoded_size) = encoded_size {
            let retained = self
                .cache_bytes
                .checked_add(encoded_size)
                .ok_or(Error::Limit("cache bytes"))?;
            // Reaching the cache bound disables retention, not the valid load.
            if retained <= self.limits.max_cache_bytes {
                Arc::get_mut(&mut cached)
                    .expect("new decoded entry is exclusively owned")
                    .length = length;
                self.cache.insert(cid, cached);
                self.cache_bytes = retained;
            }
        }
        Ok(length)
    }
}

fn parse(
    value: Value,
    element: &Value,
    remaining_elements: usize,
    remaining_visits: usize,
    validate: &mut impl FnMut(&Value) -> Result<(), String>,
) -> Result<Validated, Error> {
    let Value::Map(mut fields) = value else {
        return Err(Error::Malformed("expected tagged map"));
    };
    if fields.len() != 3 {
        return Err(Error::Malformed(
            "unexpected fields, including claimed length",
        ));
    }
    let Some(Value::String(tag)) = fields.remove("$type") else {
        return Err(Error::Malformed("missing tag"));
    };
    if fields.remove("element").as_ref() != Some(element) {
        return Err(Error::Type);
    }
    let kind = match tag.as_str() {
        "vc.cov.storage#listLeaf" => {
            let Some(Value::List(items)) = fields.remove("items") else {
                return Err(Error::Malformed("missing leaf items"));
            };
            if items.len() > remaining_elements {
                return Err(Error::Limit("elements"));
            }
            validate(&list(element.clone(), items.clone())).map_err(Error::Validation)?;
            Kind::Leaf(items)
        }
        "vc.cov.storage#listNode" => {
            // Check the type application even for an empty node, before any
            // decoded entry can enter the cache. Child leaves alone would not
            // validate the element type of a node with no children.
            validate(&list(element.clone(), vec![])).map_err(Error::Validation)?;
            let Some(Value::List(links)) = fields.remove("segments") else {
                return Err(Error::Malformed("missing segment links"));
            };
            if links.len() > remaining_visits {
                return Err(Error::Limit("visits"));
            }
            let children = links
                .into_iter()
                .map(|value| match value {
                    Value::Link(cid) => Ok(SegmentCid(cid)),
                    _ => Err(Error::Malformed("segment child is not a link")),
                })
                .collect::<Result<Vec<_>, _>>()?;
            Kind::Node(children)
        }
        _ => return Err(Error::Malformed("unknown segment tag")),
    };
    Ok(Validated {
        element: element.clone(),
        kind,
        length: 0,
    })
}

// Content-addressed cycles would require a hash fixed point/collision, but keep
// the independent graph guard testable rather than relying on that assumption.
#[cfg(test)]
mod tests {
    use super::*;
    use covalence_lib_cid::{Codec, HashFn};

    #[test]
    fn active_path_guard_rejects_cycles_even_in_internal_cache() {
        let root = SegmentCid(Cid::<Bdasl>::of(Codec::Drisl, HashFn::Blake3, b"test"));
        let element = Value::Null;
        let mut loader = Loader::default();
        loader.cache.insert(
            root,
            Arc::new(Validated {
                element: element.clone(),
                kind: Kind::Node(vec![root]),
                length: 0,
            }),
        );
        let result = loader.load(root, &element, |_| panic!("cache hit"), |_| Ok(()));
        assert_eq!(result.unwrap_err(), Error::Cycle(root));
    }
}
