use std::collections::BTreeMap;

use crate::{Error, Segment, error::input};

/// When to merge segments, by size tiers.
///
/// Segments of similar size merge together once there are enough of them, so
/// each document is rewritten about once per tier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Policy {
    /// Merge a tier when it has this many segments. Each tier holds segments
    /// this many times larger than the last. At least 2.
    pub fanout: usize,
    /// Segments with fewer live bytes than this share the lowest tier.
    pub floor_bytes: u64,
    /// Do not merge segments into one with more live bytes than this.
    pub max_bytes: u64,
    /// Rewrite a segment when more than this percentage of it is deleted.
    /// At most 100, which never does.
    pub max_deleted_percent: u32,
}

impl Default for Policy {
    /// Tiers of 8 from 64 KiB, segments up to 256 MiB, and at most 20% deleted.
    fn default() -> Self {
        Self {
            fanout: 8,
            floor_bytes: 64 << 10,
            max_bytes: 256 << 20,
            max_deleted_percent: 20,
        }
    }
}

impl Policy {
    /// Fail if a number is out of range. [`SegmentStore::merge`](crate::SegmentStore::merge)
    /// checks this too.
    pub fn check(&self) -> Result<(), Error> {
        if self.fanout < 2 {
            return Err(input("a policy's fanout is at least 2"));
        }
        if self.max_deleted_percent > 100 {
            return Err(input("a policy's deleted percentage is at most 100"));
        }
        Ok(())
    }

    /// The places of the segments to merge next, or `None` if there is no need.
    ///
    /// - Segments with nothing alive are always included. They cost no reads.
    /// - Then the lowest full tier, or else the segment with most deletes.
    /// - A merge always removes a segment or a deleted document, so merging
    ///   until `None` ends, and merges cannot hold up appends for ever.
    pub fn pick(&self, segments: &[Segment]) -> Option<Vec<usize>> {
        let mut picked: Vec<usize> = (0..segments.len())
            .filter(|&at| segments[at].live() == 0)
            .collect();
        picked.extend(
            self.full_tier(segments)
                .or_else(|| {
                    let share = |at: usize| {
                        u64::from(segments[at].deleted.len()) * 100 / u64::from(segments[at].docs)
                    };
                    (0..segments.len())
                        .filter(|&at| segments[at].live() > 0)
                        .max_by_key(|&at| share(at))
                        .filter(|&at| share(at) > u64::from(self.max_deleted_percent))
                        .map(|at| vec![at])
                })
                .unwrap_or_default(),
        );
        picked.sort_unstable();
        (!picked.is_empty()).then_some(picked)
    }

    fn full_tier(&self, segments: &[Segment]) -> Option<Vec<usize>> {
        let fanout = self.fanout.max(2);
        let mut tiers = BTreeMap::<u32, Vec<usize>>::new();
        for (at, segment) in segments.iter().enumerate() {
            let bytes = segment.live_bytes();
            // Two segments over half the limit can never share one.
            if segment.live() > 0 && bytes <= self.max_bytes / 2 {
                let ratio = bytes / self.floor_bytes.max(1);
                let tier = ratio.checked_ilog(fanout as u64).unwrap_or(0);
                tiers.entry(tier).or_default().push(at);
            }
        }
        tiers
            .into_values()
            .filter(|tier| tier.len() >= fanout)
            .find_map(|mut tier| {
                tier.sort_by_key(|&at| segments[at].live_bytes());
                let mut total = 0;
                tier.retain(|&at| {
                    total += segments[at].live_bytes();
                    total <= self.max_bytes
                });
                (tier.len() > 1).then_some(tier)
            })
    }
}
