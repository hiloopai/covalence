use std::collections::HashSet;
use std::ops::Range;

use covalence_lib_cid::{Blake3, Cid, Fact};
use covalence_lib_data::Bytes;

use crate::{Error, View};

/// A literal or an exact range copied from a named block.
#[derive(Clone, Debug)]
pub enum Part {
    /// Copy these literal bytes directly.
    Literal(Bytes),
    /// Reconstruct and check a source, then copy its requested bytes.
    Copy {
        /// The source's byte identity.
        key: Cid,
        /// The absolute half-open interval to copy.
        range: Range<u64>,
    },
}

/// Source evidence for an eager concatenation.
pub enum Recipe {
    /// Inline bytes with optional untrusted optimization metadata.
    Inline {
        /// Unchecked bytes, which must match the requested key.
        bytes: Bytes,
        /// A frontier hint; the eager path counts it but never trusts or decodes it.
        frontier: Option<Bytes>,
    },
    /// An ordered, potentially nested concatenation to reconstruct and hash.
    Concat(Vec<Part>),
    /// A whole-object fact, which must still name the exact requested key.
    Fact(Fact),
}

/// The bounded recipe source; authorization belongs at this boundary.
pub trait Source {
    /// Obtain evidence without exceeding the supplied payload or part limits.
    ///
    /// The source must bound its own encoded I/O before materialization.
    /// If using network evidence, count literal and frontier bytes in `bytes`.
    fn load(&self, key: Cid, bytes: usize, parts: usize) -> Result<Option<Recipe>, Error>;
}

impl Source for View {
    fn load(&self, key: Cid, bytes: usize, _parts: usize) -> Result<Option<Recipe>, Error> {
        Ok(self.get(key, bytes)?.map(Recipe::Fact))
    }
}

/// Limits for one eager reconstruction, including every nested source.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Total bytes in assembled output buffers, including intermediate results.
    pub output_bytes: usize,
    /// Total literal, frontier and whole-object payload bytes from the source.
    pub read_bytes: usize,
    /// Number of parts to visit, including those in the top-level request.
    pub parts: usize,
    /// Number of nested copy sources (the implementation caps this at 64).
    pub depth: usize,
}

/// Assemble the bytes eagerly and compute their raw BLAKE3 CID.
pub fn concat(source: &impl Source, parts: &[Part], limits: Limits) -> Result<Fact<Blake3>, Error> {
    let bytes = State {
        source,
        limits,
        active: HashSet::new(),
    }
    .assemble(parts, 0)?;
    Ok(Fact::of(bytes))
}

struct State<'a, S> {
    source: &'a S,
    limits: Limits,
    active: HashSet<Cid>,
}

fn charge(left: &mut usize, amount: usize) -> Result<(), Error> {
    *left = left.checked_sub(amount).ok_or(Error::Budget)?;
    Ok(())
}

impl<S: Source> State<'_, S> {
    fn assemble(&mut self, parts: &[Part], depth: usize) -> Result<Bytes, Error> {
        charge(&mut self.limits.parts, parts.len())?;
        let total = parts.iter().try_fold(0usize, |total, part| {
            let len = match part {
                Part::Literal(bytes) => bytes.len(),
                Part::Copy { range, .. } => {
                    let len = range.end.checked_sub(range.start).ok_or(Error::Bounds)?;
                    usize::try_from(len).map_err(|_| Error::Budget)?
                }
            };
            total.checked_add(len).ok_or(Error::Budget)
        })?;
        charge(&mut self.limits.output_bytes, total)?;
        let mut output = Vec::new();
        output.try_reserve_exact(total).map_err(|_| Error::Budget)?;
        for part in parts {
            match part {
                Part::Literal(bytes) => output.extend_from_slice(bytes),
                Part::Copy { key, range } => {
                    let fact = self.resolve(*key, depth + 1)?;
                    if range.end > fact.bytes().len() as u64 {
                        return Err(Error::Bounds);
                    }
                    output
                        .extend_from_slice(&fact.bytes()[range.start as usize..range.end as usize]);
                }
            }
        }
        Ok(output.into())
    }

    fn resolve(&mut self, key: Cid, depth: usize) -> Result<Fact, Error> {
        if depth > self.limits.depth.min(64) {
            return Err(Error::Budget);
        }
        if !self.active.insert(key) {
            return Err(Error::Cycle);
        }
        let recipe = self
            .source
            .load(key, self.limits.read_bytes, self.limits.parts)?
            .ok_or(Error::Incomplete)?;
        let fact = match recipe {
            Recipe::Inline { bytes, frontier } => {
                charge(&mut self.limits.read_bytes, bytes.len())?;
                charge(
                    &mut self.limits.read_bytes,
                    frontier.as_ref().map_or(0, Bytes::len),
                )?;
                Fact::new(key, bytes)?
            }
            Recipe::Fact(fact) => {
                charge(&mut self.limits.read_bytes, fact.bytes().len())?;
                if *fact.claim() != key {
                    return Err(Error::Corrupt);
                }
                fact
            }
            Recipe::Concat(parts) => {
                if parts.len() > self.limits.parts {
                    return Err(Error::Budget);
                }
                for part in &parts {
                    if let Part::Literal(bytes) = part {
                        charge(&mut self.limits.read_bytes, bytes.len())?;
                    }
                }
                Fact::new(key, self.assemble(&parts, depth)?)?
            }
        };
        self.active.remove(&key);
        Ok(fact)
    }
}
