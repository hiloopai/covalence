//! Whole-value reads, size queries and single-range reads.

use std::{
    cell::Cell,
    io::{Read, Write},
    sync::Mutex,
};

use covalence_lib_data::Bytes;
use covalence_lib_error::snafu::{OptionExt, ResultExt};
use rusty_s3::S3Action;

use crate::{
    ChangedSnafu, EXPIRY, Error, IoSnafu, MAX_ERROR, MissingFieldSnafu, MissingLengthSnafu,
    RangeResponseSnafu, S3Kv, body_with, error::object_failure, exact_etag, timeout,
};

// Many streamed objects fit in a single range. Reuse their buffers across
// keys on the same store, but never wait for one or lock across I/O. Skip
// tiny responses and retain at most 2 MiB of idle payload per store.
const MIN_BUFFER: usize = 16 * 1024;
const MAX_BUFFER: usize = 512 * 1024;
const SLOTS: usize = 4;

#[derive(Default)]
pub(super) struct Buffers(Mutex<Vec<Vec<u8>>>);

impl Buffers {
    fn take(&self, announced: usize) -> Vec<u8> {
        if !(MIN_BUFFER..=MAX_BUFFER).contains(&announced) {
            return Vec::new();
        }
        let mut buffer = self
            .0
            .try_lock()
            .ok()
            .and_then(|mut idle| idle.pop())
            .unwrap_or_default();
        // Don't double a smaller spare beyond the part or retention limit.
        buffer.reserve_exact(announced);
        buffer
    }

    fn offer(&self, mut buffer: Vec<u8>) {
        if buffer.len() >= MIN_BUFFER
            && buffer.capacity() <= MAX_BUFFER
            && let Ok(mut idle) = self.0.try_lock()
            && idle.len() < SLOTS
        {
            buffer.clear();
            idle.push(buffer);
        }
    }
}

/// The reply to a ranged GET.
enum Reply {
    /// The requested bytes, the size of the value and its ETag.
    Partial {
        body: Vec<u8>,
        size: u64,
        etag: Option<String>,
    },
    /// The server ignored the range and sent the whole value.
    Whole(Vec<u8>),
    /// The range starts at or past the end of the value.
    Unsatisfiable,
    /// There is no value.
    Missing,
}

impl S3Kv {
    /// Read one small object and the ETag for those exact bytes.
    ///
    /// Returns `None` on a 404 identifying `NoSuchKey`.
    /// A successful response must have a strong ETag.
    /// If the body exceeds `limit` bytes, returns [`Error::ReadLimit`].
    pub fn read_versioned(&self, key: &[u8], limit: u64) -> Result<Option<(Bytes, String)>, Error> {
        let object = self.object(key)?;
        let credentials = self.credentials()?;
        let (status, (value, headers)) = self.send(|| {
            let action = self.bucket.get_object(Some(&credentials), &object);
            let mut response = self.agent.get(action.sign(EXPIRY).as_str()).call()?;
            let status = response.status().as_u16();
            let bound = if status == 200 {
                // One extra byte distinguishes an oversized body from an exact fit.
                limit.saturating_add(1)
            } else {
                MAX_ERROR
            };
            let mut value = Vec::new();
            response
                .body_mut()
                .as_reader()
                .take(bound)
                .read_to_end(&mut value)?;
            Ok((status, (value, response.into_parts().0.headers)))
        })?;
        match status {
            200 if value.len() as u64 > limit => Err(Error::ReadLimit { limit }),
            200 => Ok(Some((
                value.into(),
                headers
                    .get("etag")
                    .and_then(|value| value.to_str().ok())
                    .filter(|value| exact_etag(value))
                    .context(MissingFieldSnafu { field: "ETag" })?
                    .to_owned(),
            ))),
            // At the cap, apparent XML may be only a prefix of an error body.
            status if value.len() as u64 == MAX_ERROR => Err(Error::Status { status, code: None }),
            status => object_failure(status, &headers, &value).map(|()| None),
        }
    }

    /// The value under `key`, or `None` if missing.
    pub(crate) fn read(&self, key: &[u8]) -> Result<Option<Bytes>, Error> {
        let mut value = Vec::new();
        let size = self.read_parts(
            key,
            None,
            || false,
            |body| {
                if value.is_empty() {
                    // The first range often holds the entire value.
                    value = std::mem::take(body);
                } else {
                    value.extend_from_slice(body);
                }
                Ok(())
            },
        )?;
        Ok(size.map(|_| value.into()))
    }

    /// Write the value under `key` to `writer`, returning its size, or
    /// `None` if missing.
    pub(crate) fn read_to(&self, key: &[u8], writer: &mut dyn Write) -> Result<Option<u64>, Error> {
        self.get_to_serial_while(key, writer, || false)
    }

    /// Stream a value one range at a time until `serial` first returns false.
    ///
    /// Then use the store's configured concurrency for the remaining ranges.
    /// Each range must have the same size and ETag for the whole value.
    /// Returns `None` if the first range is missing.
    pub fn get_to_serial_while(
        &self,
        key: &[u8],
        writer: &mut dyn Write,
        serial: impl Fn() -> bool,
    ) -> Result<Option<u64>, Error> {
        self.read_parts(key, Some(&self.read_buffers), serial, |body| {
            writer.write_all(body).context(IoSnafu)
        })
    }

    // The sink can take the allocation. Otherwise lend it to the next GET
    // only after the sink has accepted all the bytes. The coordinator issues
    // one replacement per delivered range, so one spare suffices.
    fn read_parts(
        &self,
        key: &[u8],
        idle: Option<&Buffers>,
        serial: impl Fn() -> bool,
        mut sink: impl FnMut(&mut Vec<u8>) -> Result<(), Error>,
    ) -> Result<Option<u64>, Error> {
        let object = self.object(key)?;
        let part = self.part;
        let first = self.fetch(&object, (0, part - 1), part, &|len| {
            idle.map_or_else(Vec::new, |pool| pool.take(len))
        })?;
        let (mut body, size, etag) = match first {
            Reply::Missing => return Ok(None),
            Reply::Unsatisfiable => return Ok(Some(0)),
            Reply::Whole(body) => {
                let size = body.len() as u64;
                (body, size, None)
            }
            Reply::Partial { body, size, etag } => (body, size, etag),
        };
        if body.len() as u64 == size {
            sink(&mut body)?;
            if let Some(pool) = idle {
                pool.offer(body);
            }
            return Ok(Some(size));
        }
        // Without an ETag, two values of one size look alike.
        let etag = etag.context(MissingFieldSnafu { field: "ETag" })?;
        sink(&mut body)?;
        let spare = Cell::new(body);
        let mut deliver = |mut body: Vec<u8>| {
            sink(&mut body)?;
            spare.set(body);
            Ok(())
        };
        // The first range was a whole part, so there are fewer ranges left
        // than bytes in the value.
        let count = (size - part).div_ceil(part);
        let mut ranges = (1..=count).map(|index| {
            let start = index * part;
            let mut buffer = spare.take();
            buffer.clear();
            // Allocate any additional slots here, not in worker arenas.
            buffer.reserve_exact(usize::try_from(part.min(size - start)).unwrap_or(0));
            Ok((start, buffer))
        });
        let range = |(start, buffer): (u64, Vec<u8>)| {
            let end = start.saturating_add(part - 1);
            let buffer = Cell::new(buffer);
            match self.fetch(&object, (start, end), part, &|_| buffer.take())? {
                Reply::Partial {
                    body,
                    size: other,
                    etag: Some(other_etag),
                } if other == size && other_etag == etag => Ok(body),
                _ => ChangedSnafu.fail(),
            }
        };
        let mut remaining = count;
        while serial() {
            let Some(job) = ranges.next() else {
                return Ok(Some(size));
            };
            deliver(range(job?)?)?;
            remaining -= 1;
        }
        let count = usize::try_from(remaining).unwrap_or(usize::MAX);
        // Ranges wait their turn in memory, so take no more than run at once.
        self.in_order(count, self.concurrency, ranges, range, deliver)?;
        Ok(Some(size))
    }

    pub(crate) fn read_size(&self, key: &[u8]) -> Result<Option<u64>, Error> {
        let object = self.object(key)?;
        let credentials = self.credentials()?;
        let (status, headers) = self.send(|| {
            let url = self
                .bucket
                .head_object(Some(&credentials), &object)
                .sign(EXPIRY);
            let response = self.agent.head(url.as_str()).call()?;
            Ok((response.status().as_u16(), response.into_parts().0.headers))
        })?;
        // AWS HeadObject can return the same bare 404 for a missing key or bucket.
        if status == 404 && !headers.contains_key("x-amz-error-code") {
            return Ok(None);
        }
        if status != 200 {
            return object_failure(status, &headers, &[]).map(|()| None);
        }
        let len = headers
            .get("content-length")
            .and_then(|len| len.to_str().ok()?.parse::<u64>().ok());
        Ok(Some(len.context(MissingLengthSnafu)?))
    }

    pub(crate) fn read_range(
        &self,
        key: &[u8],
        start: u64,
        len: u64,
    ) -> Result<Option<Bytes>, Error> {
        let object = self.object(key)?;
        // S3 sizes fit in i64, and servers reject larger offsets. An empty
        // range, or one past any size, cannot be asked for, so ask whether
        // the key exists.
        const MAX: u64 = i64::MAX as u64;
        if len == 0 || start > MAX {
            return Ok(self.read_size(key)?.map(|_| Bytes::new()));
        }
        let end = start.saturating_add(len - 1).min(MAX);
        let reply = self.fetch(&object, (start, end), len, &|_| Vec::new())?;
        Ok(match reply {
            Reply::Partial { body, .. } => Some(body.into()),
            Reply::Whole(body) => {
                let first = start.min(body.len() as u64) as usize;
                Some(Bytes::from(body).slice(first..))
            }
            Reply::Unsatisfiable => Some(Bytes::new()),
            Reply::Missing => None,
        })
    }

    /// GET bytes `start..=end` of `object`, reading at most `limit` bytes
    /// into a buffer checked out after the response headers on each attempt.
    fn fetch(
        &self,
        object: &str,
        (start, end): (u64, u64),
        limit: u64,
        buffer: &dyn Fn(usize) -> Vec<u8>,
    ) -> Result<Reply, Error> {
        let range = format!("bytes={start}-{end}");
        let credentials = self.credentials()?;
        let (status, (body, headers)) = self.send(|| {
            let mut action = self.bucket.get_object(Some(&credentials), object);
            action.headers_mut().insert("range", &range);
            let url = action.sign(EXPIRY);
            let request = self.agent.get(url.as_str()).config();
            let request = request.timeout_global(Some(timeout(limit))).build();
            let mut response = request.header("Range", &range).call()?;
            let (status, bytes) = body_with(&mut response, limit, buffer)?;
            Ok((status, (bytes, response.into_parts().0.headers)))
        })?;
        match status {
            206 => {
                let range = headers.get("content-range").and_then(|h| h.to_str().ok());
                let size = matches_range(range, start, end, body.len() as u64)
                    .context(RangeResponseSnafu)?;
                let etag = headers
                    .get("etag")
                    .and_then(|h| h.to_str().ok())
                    .map(str::to_owned);
                Ok(Reply::Partial { body, size, etag })
            }
            // A server may ignore Range and return the whole value, which
            // the read limit bounds.
            200 => Ok(Reply::Whole(body)),
            416 => Ok(Reply::Unsatisfiable),
            status => object_failure(status, &headers, &body).map(|()| Reply::Missing),
        }
    }
}

/// The size of the value, if `header` describes a single S3 range that
/// starts at the requested offset and ends at either the requested end or
/// EOF, and the body holds precisely those `len` bytes.
fn matches_range(header: Option<&str>, start: u64, end: u64, len: u64) -> Option<u64> {
    let (range, size) = header?.strip_prefix("bytes ")?.split_once('/')?;
    let (first, last) = range.split_once('-')?;
    let first = first.parse::<u64>().ok()?;
    let last = last.parse::<u64>().ok()?;
    let size = size.parse::<u64>().ok()?;
    (first == start
        && first <= last
        && last < size
        && last == end.min(size - 1)
        && len == last - first + 1)
        .then_some(size)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shorter_response_reuses_storage_not_contents_or_limits() {
        let pool = Buffers::default();
        let first = vec![1; 2 * MIN_BUFFER];
        let address = first.as_ptr();
        pool.offer(first);
        let read = |len| {
            let mut response = ureq::http::Response::builder()
                .status(206)
                .header("content-length", len)
                .body(ureq::Body::builder().data(vec![2; len]))
                .unwrap();
            body_with(&mut response, MIN_BUFFER as u64, |size| pool.take(size))
        };
        let (_, second) = read(MIN_BUFFER).unwrap();
        assert_eq!(address, second.as_ptr());
        assert_eq!(second, vec![2; MIN_BUFFER]);
        pool.offer(second);
        assert!(read(MIN_BUFFER + 1).is_err());
        assert!(pool.0.lock().unwrap().is_empty());
    }

    #[test]
    fn idle_buffers_are_bounded_by_capacity_and_never_required() {
        let pool = Buffers::default();
        let mut oversized = Vec::with_capacity(MAX_BUFFER + 1);
        oversized.resize(MIN_BUFFER, 0);
        pool.offer(oversized);
        pool.offer(vec![0; MIN_BUFFER - 1]);
        assert!(pool.0.lock().unwrap().is_empty());
        for _ in 0..=SLOTS {
            pool.offer(vec![0; MIN_BUFFER]);
        }
        assert_eq!(pool.take(MIN_BUFFER - 1).capacity(), 0);
        assert_eq!(pool.take(MAX_BUFFER + 1).capacity(), 0);
        let busy = pool.0.lock().unwrap();
        assert_eq!(busy.len(), SLOTS);
        let mut independent = pool.take(MIN_BUFFER);
        independent.resize(MIN_BUFFER, 1);
        pool.offer(independent);
        assert_eq!(busy.len(), SLOTS);
    }
}
