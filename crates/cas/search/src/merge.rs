use crate::{Deleted, Manifest, Segment};

/// A finished merge that no root has yet.
///
/// It can wait while the index changes. [`SegmentStore::apply`](crate::SegmentStore::apply)
/// puts it into whatever root is current, with the deletes that came after it.
#[derive(Clone, Debug)]
pub struct Merge {
    pub(crate) inputs: Vec<Segment>,
    /// `None` if nothing in the inputs was alive.
    pub(crate) output: Option<Segment>,
}

impl Merge {
    /// The segments it replaces, as they were when it began.
    pub fn inputs(&self) -> &[Segment] {
        &self.inputs
    }

    /// Replace the inputs in a newer state of the index, or return `None` if
    /// another merge has taken one of them.
    ///
    /// This is `Rebased` in `formal/SearchSegments.tla`. Only merges remove
    /// segments and deletes only grow, so an input is still there unless a merge
    /// took it. It is found by content: a segment with the same blob and at
    /// least the deletes that the merge has already dropped.
    pub(crate) fn rebase(&self, mut manifest: Manifest) -> Option<Manifest> {
        let mut taken = vec![false; manifest.segments.len()];
        let mut late = Deleted::default();
        let mut start = 0;
        for input in &self.inputs {
            let at = manifest
                .segments
                .iter()
                .enumerate()
                .position(|(at, segment)| {
                    !taken[at]
                        && segment.blob == input.blob
                        && input.deleted.is_subset(&segment.deleted)
                })?;
            taken[at] = true;
            let newer = manifest.segments[at].deleted.iter();
            late.extend(
                newer
                    .filter(|&number| !input.deleted.contains(number))
                    .map(|number| start + input.deleted.rank(number)),
            );
            start += input.live();
        }
        let mut taken = taken.into_iter();
        manifest.segments.retain(|_| !taken.next().unwrap_or(false));
        manifest
            .segments
            .extend(self.output.clone().map(|output| Segment {
                deleted: late,
                ..output
            }));
        manifest.segments.retain(|segment| segment.live() > 0);
        Some(manifest)
    }
}
