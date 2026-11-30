use covalence_lib_cid::{Cid, Fact};

use crate::{Error, View, WalkLimits};

/// Select which whole-block reads a client performs ahead of demand.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Prefetch {
    /// Do no work, even if keys were provided.
    #[default]
    None,
    /// Walk the checked link closure from the supplied roots in depth-first order.
    Closure,
    /// Read only the supplied keys in priority order, ignoring their links.
    Hinted,
}

/// Checked work done by a prefetch call, including any cache hits.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Prefetched {
    /// Number of distinct blocks read successfully.
    pub blocks: usize,
    /// Total verified payload bytes read successfully.
    pub bytes: usize,
    /// Whether the caller requested an early stop.
    pub cancelled: bool,
}

impl View {
    /// Warm the configured cache with bounded, cancellable checked reads.
    ///
    /// This is a blocking operation and starts no workers. Call it separately
    /// from demand reads, and use `should_continue` to yield between reads
    /// when demand is pending or the link is busy. It cannot cancel an
    /// in-flight provider call. This does not change any later read's grant.
    /// Without a retention provider the verified results are discarded.
    ///
    /// Missing blocks, bad bytes, denied reads and exhausted limits are
    /// errors. Earlier successful reads may already have warmed the cache.
    pub fn prefetch<F>(
        &self,
        policy: Prefetch,
        keys: &[Cid],
        limits: WalkLimits,
        mut links: F,
        mut should_continue: impl FnMut() -> bool,
    ) -> Result<Prefetched, Error>
    where
        F: FnMut(&Fact, &mut dyn FnMut(Cid) -> Result<(), Error>) -> Result<(), Error>,
    {
        let mut result = Prefetched::default();
        if policy == Prefetch::None || keys.is_empty() {
            return Ok(result);
        }
        let mut walk = self.walk(keys, limits, |fact, visit| match policy {
            Prefetch::Closure => links(fact, visit),
            _ => Ok(()),
        })?;
        while walk.has_pending() {
            if !should_continue() {
                result.cancelled = true;
                break;
            }
            let Some(fact) = walk.next().transpose()? else {
                break;
            };
            result.blocks += 1;
            result.bytes += fact.bytes().len();
        }
        Ok(result)
    }
}
