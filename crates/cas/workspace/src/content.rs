//! A file's bytes at a layer: its base content, then each layer's writes.

use std::io;

use covalence_cas_trait::Cas;
use covalence_cas_vfs::{Content, Profile, file};

use crate::{
    Error,
    journal::{Extent, Node},
};

/// Read `buf.len()` bytes of a layer's spool at an offset.
pub(crate) type SpoolRead<'a> = dyn FnMut(u64, u64, &mut [u8]) -> io::Result<()> + 'a;

/// A file's state through some layer: its base content and, oldest first,
/// each later layer's row with that layer's writes in revision order.
pub(crate) struct FileState {
    pub base: Option<Content>,
    pub layers: Vec<(Node, Vec<Extent>)>,
}

impl FileState {
    /// The file's length at the newest layer.
    pub(crate) fn size(&self) -> u64 {
        match self.layers.last() {
            Some((node, _)) => node.size,
            None => self.base.map_or(0, |base| base.size),
        }
    }

    fn base_size(&self) -> u64 {
        self.base.map_or(0, |base| base.size)
    }

    /// Offsets below this may read the base: the base length, lowered by
    /// every layer's floor.
    fn base_limit(&self) -> u64 {
        self.layers
            .iter()
            .map(|(node, _)| node.floor)
            .fold(self.base_size(), u64::min)
    }

    /// Whether the layers change the base's bytes or length.
    pub(crate) fn changed(&self) -> bool {
        self.base.is_none()
            || self.size() != self.base_size()
            || self.base_limit() < self.base_size()
            || self.layers.iter().any(|(_, extents)| !extents.is_empty())
    }

    /// The bytes in `[offset, offset + len)`, clipped at the file's length.
    ///
    /// Reads the base only where no write covers an offset below the base
    /// limit, so a range that writes cover reads no block.
    pub(crate) fn read(
        &self,
        cas: &dyn Cas,
        profile: Profile,
        offset: u64,
        len: u64,
        spool: &mut SpoolRead<'_>,
    ) -> Result<Vec<u8>, Error> {
        let end = offset.saturating_add(len).min(self.size());
        if offset >= end {
            return Ok(Vec::new());
        }
        let mut buf = vec![0; (end - offset) as usize];
        // The base, where nothing covers it.
        let covered = merge(
            self.layers
                .iter()
                .flat_map(|(_, extents)| extents)
                .map(|extent| (extent.offset, extent.offset + extent.len)),
        );
        if let Some(base) = self.base {
            let limit = self.base_limit().min(end);
            let mut at = offset;
            let mut gaps = Vec::new();
            for &(start, stop) in &covered {
                if stop <= at {
                    continue;
                }
                if start >= limit {
                    break;
                }
                if start > at {
                    gaps.push((at, start.min(limit)));
                }
                at = at.max(stop);
            }
            if at < limit {
                gaps.push((at, limit));
            }
            for (start, stop) in gaps {
                let bytes = file::read(cas, profile, base, start, stop - start)?;
                if bytes.len() as u64 != stop - start {
                    return Err(Error::Corrupt {
                        reason: "a base file is shorter than its recorded length".into(),
                    });
                }
                buf[(start - offset) as usize..(stop - offset) as usize].copy_from_slice(&bytes);
            }
        }
        // Each layer: zero at and past its floor, then its writes in order.
        for (node, extents) in &self.layers {
            if node.floor < end {
                let from = node.floor.max(offset);
                buf[(from - offset) as usize..].fill(0);
            }
            for extent in extents {
                let start = extent.offset.max(offset);
                let stop = (extent.offset + extent.len).min(end);
                if start >= stop {
                    continue;
                }
                let target = &mut buf[(start - offset) as usize..(stop - offset) as usize];
                spool(extent.layer, extent.spool + (start - extent.offset), target)?;
            }
        }
        Ok(buf)
    }

    /// Store the file's content at its newest layer and return it, reusing
    /// what is unchanged.
    ///
    /// The base is cut at the base limit, then [`file::edit`] extends it to
    /// the new length with zeros and writes each region the layers' writes
    /// cover. Only the chunks those touch, and the index nodes above them,
    /// are read and stored; the bytes of a covered region are composed from
    /// the spool without reading the base.
    pub(crate) fn store(
        &self,
        cas: &dyn Cas,
        profile: Profile,
        spool: &mut SpoolRead<'_>,
    ) -> Result<Content, Error> {
        let limit = self.base_limit();
        let mut content = match self.base {
            Some(base) if !self.changed() => return Ok(base),
            // Nothing of the base survives a truncate to zero: start empty,
            // without reading it.
            Some(base) if limit > 0 => base,
            _ => file::store(cas, profile, &[])?,
        };
        if limit < content.size {
            content = file::edit(cas, profile, content, limit, &[])?;
        }
        let size = self.size();
        let regions = merge(
            self.layers
                .iter()
                .flat_map(|(_, extents)| extents)
                .map(|extent| {
                    (
                        extent.offset.min(size),
                        (extent.offset + extent.len).min(size),
                    )
                }),
        );
        // Patch in batches, to bound the bytes held in memory.
        let mut batch: Vec<(u64, Vec<u8>)> = Vec::new();
        let mut held = 0;
        let mut regions = regions.into_iter().peekable();
        loop {
            let next = regions.next();
            if let Some((start, stop)) = next {
                let bytes = self.read(cas, profile, start, stop - start, spool)?;
                held += bytes.len();
                batch.push((start, bytes));
            }
            if next.is_none() || held >= PATCH_BATCH || regions.peek().is_none() {
                let patches: Vec<(u64, &[u8])> =
                    batch.iter().map(|(at, bytes)| (*at, &bytes[..])).collect();
                content = file::edit(cas, profile, content, size, &patches)?;
                batch.clear();
                held = 0;
            }
            if next.is_none() || regions.peek().is_none() {
                break;
            }
        }
        Ok(content)
    }
}

/// The most written bytes one [`file::edit`] call is given.
const PATCH_BATCH: usize = 64 << 20;

/// The union of half-open intervals, sorted and merged.
fn merge(intervals: impl Iterator<Item = (u64, u64)>) -> Vec<(u64, u64)> {
    let mut intervals: Vec<_> = intervals.filter(|(start, stop)| start < stop).collect();
    intervals.sort_unstable();
    let mut merged: Vec<(u64, u64)> = Vec::new();
    for (start, stop) in intervals {
        match merged.last_mut() {
            Some(last) if start <= last.1 => last.1 = last.1.max(stop),
            _ => merged.push((start, stop)),
        }
    }
    merged
}
