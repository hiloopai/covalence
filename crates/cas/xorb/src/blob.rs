use std::io::{self, Read, Write};
use std::num::NonZeroUsize;
use std::ops::Range;
use std::sync::Arc;

use covalence_cas_trait::{Cas, GetExt, PutDrisl};
use covalence_lib_cid::{Blake3, Cid, Fact, Format};
use covalence_lib_dasl::{DecodeProfile, Value};
use covalence_lib_data::Bytes;

use crate::{
    ChunkerConfig, CompressionScheme, Error, MAX_CHUNK_SIZE, MAX_XORB_BYTES, MAX_XORB_CHUNKS,
    XorbBuilder, XorbReader, chunk_reader,
};

/// A half-open range of physical chunks contributing bytes to a blob.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XorbSlice {
    /// Raw BLAKE3 CID of the serialized Xorb.
    pub xorb_cid: Cid,
    /// Index of the first contributing chunk.
    pub chunk_start: u32,
    /// Index after the last contributing chunk.
    pub chunk_end: u32,
    /// Number of decoded bytes contributed by the slice.
    pub uncompressed_len: u64,
}

/// An ordered, validated reconstruction plan for a large blob.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlobManifest {
    blob_cid: Blake3,
    total_bytes: u64,
    index: Arc<SliceIndex>,
}

#[derive(Debug, PartialEq, Eq)]
struct SliceIndex {
    slices: Vec<XorbSlice>,
    ends: Vec<u64>,
}

/// A bounded run of bytes from one manifest slice.
#[derive(Debug)]
pub struct XorbWindow {
    slice: XorbSlice,
    range: Range<usize>,
}

impl XorbWindow {
    /// Return the raw BLAKE3 CID of the pack needed for this window.
    pub fn xorb_cid(&self) -> Blake3 {
        self.slice
            .xorb_cid
            .raw_blake3()
            .expect("validated BLAKE3 CID")
    }

    fn pack_range(&self, pack: &XorbReader) -> Result<Range<usize>, Error> {
        let slice = &self.slice;
        let span = pack.chunk_span(slice.chunk_start as usize..slice.chunk_end as usize)?;
        if span.len() as u64 != slice.uncompressed_len {
            return Err(Error::Integrity {
                what: "manifest slice length",
            });
        }
        Ok(span.start + self.range.start..span.start + self.range.end)
    }

    /// Check the full slice length and decode only chunks touching this window.
    ///
    /// The caller must verify the pack bytes against [`Self::xorb_cid`]
    /// and open them with [`XorbReader::open_indexed`].
    pub fn read(&self, pack: &XorbReader) -> Result<Bytes, Error> {
        let range = self.pack_range(pack)?;
        let bytes = pack.read_byte_range(range.start, range.len())?;
        if bytes.len() != range.len() {
            return Err(Error::Integrity {
                what: "window length",
            });
        }
        Ok(bytes)
    }
}

impl BlobManifest {
    /// Construct a manifest, checking slice formats, lengths and total size.
    pub fn new(blob_cid: Blake3, total_bytes: u64, slices: Vec<XorbSlice>) -> Result<Self, Error> {
        let invalid = || Error::Invalid {
            field: "blob manifest slice or total length",
        };
        let mut ends = Vec::with_capacity(slices.len());
        let mut end = 0u64;
        for slice in &slices {
            let count = u64::from(slice.chunk_end.saturating_sub(slice.chunk_start));
            if slice.xorb_cid.format() != Format::BLAKE3
                || slice.xorb_cid.digest().len() != 32
                || slice.chunk_end as usize > MAX_XORB_CHUNKS
                || count == 0
                || slice.uncompressed_len < count
                || slice.uncompressed_len
                    > (count * MAX_CHUNK_SIZE as u64).min(MAX_XORB_BYTES as u64)
            {
                return Err(invalid());
            }
            end = end
                .checked_add(slice.uncompressed_len)
                .ok_or_else(invalid)?;
            ends.push(end);
        }
        if end != total_bytes {
            return Err(invalid());
        }
        Ok(Self {
            blob_cid,
            total_bytes,
            index: Arc::new(SliceIndex { slices, ends }),
        })
    }

    /// Return the raw BLAKE3 CID of the complete decoded blob.
    pub fn blob_cid(&self) -> Blake3 {
        self.blob_cid
    }

    /// Return the length of the complete decoded blob.
    pub fn total_bytes(&self) -> u64 {
        self.total_bytes
    }

    /// Return the physical chunk slices in logical blob order.
    pub fn slices(&self) -> &[XorbSlice] {
        &self.index.slices
    }

    /// Iterate in blob order over windows of at most `max_bytes` decoded bytes.
    ///
    /// The range is clipped at EOF. Empty or reversed ranges yield no windows.
    /// The iterator shares the slice index, seeks once and performs no I/O.
    /// Fetch each pack by [`XorbWindow::xorb_cid`] and call [`XorbWindow::read`].
    /// Reading windows does not verify the whole-blob digest.
    pub fn windows(
        &self,
        mut range: Range<u64>,
        max_bytes: NonZeroUsize,
    ) -> impl Iterator<Item = XorbWindow> + use<> {
        let index = Arc::clone(&self.index);
        range.end = range.end.min(self.total_bytes);
        let mut i = index.ends.partition_point(|&end| end <= range.start);
        std::iter::from_fn(move || {
            if range.is_empty() {
                return None;
            }
            let slice = &index.slices[i];
            let end = index.ends[i];
            let offset = (range.start - (end - slice.uncompressed_len)) as usize;
            let len = (range.end.min(end) - range.start).min(max_bytes.get() as u64) as usize;
            range.start += len as u64;
            if range.start == end {
                i += 1;
            }
            Some(XorbWindow {
                slice: slice.clone(),
                range: offset..offset + len,
            })
        })
    }

    /// Encode the versioned manifest as canonical DRISL in the BDASL profile.
    pub fn encode(&self) -> Result<Bytes, Error> {
        let slices = self
            .slices()
            .iter()
            .map(|slice| {
                let cid = slice.xorb_cid.raw_blake3().expect("validated BLAKE3 CID");
                Value::List(vec![
                    Value::Link(cid.into()),
                    Value::Integer(i64::from(slice.chunk_start)),
                    Value::Integer(i64::from(slice.chunk_end)),
                    Value::Integer(slice.uncompressed_len as i64),
                ])
            })
            .collect();
        let value = Value::List(vec![
            Value::Integer(1),
            Value::Bytes(Bytes::copy_from_slice(self.blob_cid.digest())),
            Value::Bytes(Bytes::copy_from_slice(&self.total_bytes.to_le_bytes())),
            Value::List(slices),
        ]);
        Ok(value.encode()?.into())
    }

    /// Decode and validate a canonical version 1 manifest.
    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        let invalid = || Error::Invalid {
            field: "blob manifest schema",
        };
        let Value::List(fields) = Value::decode_with_profile(bytes, DecodeProfile::Bdasl)? else {
            return Err(invalid());
        };
        let [
            Value::Integer(1),
            Value::Bytes(digest),
            Value::Bytes(total),
            Value::List(records),
        ] = fields.as_slice()
        else {
            return Err(invalid());
        };
        let blob_cid = Blake3::new(Format::BLAKE3, digest).map_err(|_| invalid())?;
        let total_bytes = u64::from_le_bytes(total.as_ref().try_into().map_err(|_| invalid())?);
        let slices = records
            .iter()
            .map(|record| {
                let Value::List(fields) = record else {
                    return Err(invalid());
                };
                let [
                    Value::Link(cid),
                    Value::Integer(start),
                    Value::Integer(end),
                    Value::Integer(len),
                ] = fields.as_slice()
                else {
                    return Err(invalid());
                };
                Ok(XorbSlice {
                    xorb_cid: (*cid).into(),
                    chunk_start: u32::try_from(*start).map_err(|_| invalid())?,
                    chunk_end: u32::try_from(*end).map_err(|_| invalid())?,
                    uncompressed_len: u64::try_from(*len).map_err(|_| invalid())?,
                })
            })
            .collect::<Result<Vec<_>, Error>>()?;
        Self::new(blob_cid, total_bytes, slices)
    }
}

/// FastCDC sizes and compression used to pack a large blob.
#[derive(Debug, Clone, Copy, Default)]
pub struct XorbPackOptions {
    /// Sizes of content-defined chunks.
    pub chunker: ChunkerConfig,
    /// Compression preference for new physical chunks.
    pub compression: CompressionScheme,
}

/// Stream a blob into Xorb packs and return its manifest and manifest CID.
///
/// A failed write may leave packs in the store. Successful writes verify that
/// the store reports the expected BLAKE3 multihash for each block.
pub fn put_large_blob(
    store: &dyn Cas,
    reader: impl Read,
    options: &XorbPackOptions,
) -> Result<(BlobManifest, Cid), Error> {
    let mut builder = XorbBuilder::new(options.compression);
    let mut slices = Vec::new();
    let mut pending = Vec::new();
    let mut logical_pack_len = 0usize;
    let mut hasher = blake3::Hasher::new();
    let mut total_bytes = 0u64;
    for chunk in chunk_reader(reader, options.chunker) {
        let chunk = chunk?;
        total_bytes = total_bytes
            .checked_add(chunk.len() as u64)
            .ok_or(Error::Limit {
                what: "blob length",
            })?;
        hasher.update(&chunk);
        let index = if logical_pack_len + chunk.len() > MAX_XORB_BYTES {
            None
        } else {
            builder.push_chunk(&chunk)?
        };
        let index = match index {
            Some(index) => index,
            None => {
                let next = XorbBuilder::new(options.compression);
                flush(
                    store,
                    std::mem::replace(&mut builder, next),
                    &mut pending,
                    &mut slices,
                )?;
                logical_pack_len = 0;
                builder
                    .push_chunk(&chunk)?
                    .expect("a single valid chunk fits an empty pack")
            }
        };
        logical_pack_len += chunk.len();
        if let Some((_, end, len)) = pending.last_mut()
            && *end == index
        {
            *end += 1;
            *len += chunk.len() as u64;
        } else {
            pending.push((index, index + 1, chunk.len() as u64));
        }
    }
    if !pending.is_empty() {
        flush(store, builder, &mut pending, &mut slices)?;
    }
    let blob_cid =
        Blake3::new(Format::BLAKE3, hasher.finalize().as_bytes()).expect("BLAKE3 digest");
    let manifest = BlobManifest::new(blob_cid, total_bytes, slices)?;
    let cid = store.put_bdasl(manifest.encode()?)?;
    Ok((manifest, cid.into()))
}

fn flush(
    store: &dyn Cas,
    builder: XorbBuilder,
    pending: &mut Vec<(u32, u32, u64)>,
    slices: &mut Vec<XorbSlice>,
) -> Result<(), Error> {
    let fact = Fact::<Blake3>::of(builder.finish().to_bytes());
    let cid = Cid::from(*fact.claim());
    if !store.put_fact(fact.widen())?.same_multihash(&cid) {
        return Err(Error::Integrity {
            what: "stored Xorb CID",
        });
    }
    slices.extend(
        pending
            .drain(..)
            .map(|(chunk_start, chunk_end, uncompressed_len)| XorbSlice {
                xorb_cid: cid,
                chunk_start,
                chunk_end,
                uncompressed_len,
            }),
    );
    Ok(())
}

/// Pack a byte slice and return its manifest and manifest CID.
pub fn put_large_blob_bytes(
    store: &dyn Cas,
    data: &[u8],
    options: &XorbPackOptions,
) -> Result<(BlobManifest, Cid), Error> {
    put_large_blob(store, data, options)
}

/// A CAS-backed blob with a verified, indexed manifest.
pub struct XorbStore<'a> {
    store: &'a dyn Cas,
    manifest: BlobManifest,
}

impl<'a> XorbStore<'a> {
    /// Fetch and verify a manifest once for subsequent reads.
    pub fn open(store: &'a dyn Cas, manifest_cid: &Cid) -> Result<Self, Error> {
        if manifest_cid.format() != Format::DRISL_BLAKE3 || manifest_cid.digest().len() != 32 {
            return Err(Error::Invalid {
                field: "manifest CID format",
            });
        }
        let bytes = get_block(store, manifest_cid)?;
        Ok(Self {
            store,
            manifest: BlobManifest::decode(&bytes)?,
        })
    }

    /// Return the validated reconstruction plan.
    pub fn manifest(&self) -> &BlobManifest {
        &self.manifest
    }

    /// Stream the blob to a writer and verify its whole-blob digest.
    ///
    /// The writer may receive bytes before an error is returned.
    pub fn write_to(&self, writer: &mut impl Write) -> Result<u64, Error> {
        struct HashWriter<'a, W> {
            output: &'a mut W,
            hasher: blake3::Hasher,
        }
        impl<W: Write> Write for HashWriter<'_, W> {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                let n = self.output.write(data)?;
                self.hasher.update(&data[..n]);
                Ok(n)
            }

            fn flush(&mut self) -> io::Result<()> {
                self.output.flush()
            }
        }
        let mut output = HashWriter {
            output: writer,
            hasher: blake3::Hasher::new(),
        };
        self.write_range(0..self.manifest.total_bytes, &mut output)?;
        if output.hasher.finalize().as_bytes() != self.manifest.blob_cid.digest() {
            return Err(Error::Integrity {
                what: "whole blob digest",
            });
        }
        Ok(self.manifest.total_bytes)
    }

    /// Read up to `len` bytes using binary search over the manifest and each Xorb index.
    ///
    /// Fetches only intersecting packs. Offsets at or beyond EOF return empty bytes.
    pub fn read_range(&self, offset: u64, len: u64) -> Result<Bytes, Error> {
        let start = offset.min(self.manifest.total_bytes);
        let end = offset.saturating_add(len).min(self.manifest.total_bytes);
        let mut out = Vec::new();
        out.try_reserve_exact(usize::try_from(end - start).map_err(|_| Error::Limit {
            what: "range output",
        })?)
        .map_err(|_| Error::Limit {
            what: "range output",
        })?;
        self.write_range(start..end, &mut out)?;
        Ok(out.into())
    }

    fn write_range(&self, range: Range<u64>, out: &mut impl Write) -> Result<(), Error> {
        let mut current: Option<(Cid, XorbReader)> = None;
        for window in self.manifest.windows(range, NonZeroUsize::MAX) {
            let cid = window.slice.xorb_cid;
            if current.as_ref().is_none_or(|(loaded, _)| *loaded != cid) {
                let bytes = get_block(self.store, &cid)?;
                current = Some((cid, XorbReader::open_indexed(bytes)?));
            }
            let (_, reader) = current.as_ref().expect("a pack is loaded");
            reader.write_range(window.pack_range(reader)?, out)?;
        }
        Ok(())
    }
}

fn get_block(store: &dyn Cas, cid: &Cid) -> Result<Bytes, Error> {
    let fact = store.get_fact(cid)?.ok_or(Error::Missing { cid: *cid })?;
    Ok(fact.bytes().clone())
}

/// Stream a stored blob to a writer and verify its whole-blob CID.
pub fn get_large_blob(
    store: &dyn Cas,
    manifest_cid: &Cid,
    writer: &mut impl Write,
) -> Result<u64, Error> {
    XorbStore::open(store, manifest_cid)?.write_to(writer)
}

/// Read a complete stored blob into memory and verify its whole-blob CID.
pub fn get_large_blob_bytes(store: &dyn Cas, manifest_cid: &Cid) -> Result<Bytes, Error> {
    let mut bytes = Vec::new();
    get_large_blob(store, manifest_cid, &mut bytes)?;
    Ok(bytes.into())
}

/// Read a clipped range from a stored blob, verifying the manifest and touched packs.
pub fn read_large_blob_range(
    store: &dyn Cas,
    manifest_cid: &Cid,
    offset: u64,
    len: u64,
) -> Result<Bytes, Error> {
    XorbStore::open(store, manifest_cid)?.read_range(offset, len)
}
