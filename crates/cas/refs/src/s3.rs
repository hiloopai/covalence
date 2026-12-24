//! Refs in S3, one object each, moved by conditional writes.

use std::{num::NonZeroUsize, thread, time::Duration};

use covalence_kv_s3::{ListOptions, ObjectInfo, S3Kv};
use covalence_kv_trait::{Kv as _, Op, parallel};
use covalence_lib_dasl::Value;

use crate::{
    Error, Head, Refs, Version, backend,
    cell::{Cell, Write, writes},
    check_name,
};

/// Names are stored in hexadecimal: any name is then a valid key, prefixes
/// stay prefixes, and S3 lists keys in the order of the names.
const HEX: &[u8; 16] = b"0123456789abcdef";
/// The largest object read. A record is smaller.
const MAX_RECORD: u64 = 4096;
/// How many of the last writes a record names, in 9 bytes or less each. S3
/// takes at least two round trips for a write. At 20 ms each, others make less
/// than 90 while one waits 3.5 seconds for its last attempt.
const WRITES: usize = 128;
/// How often a write starts again when S3 refuses it although its condition
/// still holds, because it is busy with another one.
const ATTEMPTS: u32 = 8;
/// The most objects that S3 lists at once.
const PAGE: usize = 1000;

/// Refs in an S3 bucket, shared by everyone who can write to it.
///
/// Give the store a prefix that nothing else writes to. The bucket needs
/// conditional writes (`If-Match` and `If-None-Match`), as Amazon S3 has.
/// Directory buckets do not list in order, so they do not work.
///
/// - Each ref is one small object. A deleted ref keeps its object, so that no
///   version is used twice. **Do not remove these objects**, for example with
///   a lifecycle rule, while anyone can hold a version of the ref.
/// - A key has two characters for each byte of the name. Servers that limit a
///   key without `/` to 255 bytes, such as MinIO, hold names of up to 127
///   bytes and refuse longer ones with [`Error::Backend`].
/// - `list` sends one request for a page of names and one for each ref in it,
///   also for deleted ones. It reads as many refs at once as
///   [`S3Kv::concurrency`] says. To list many thousands, raise it together
///   with [`S3Kv::max_idle_connections`].
/// - A write reads the ref and then replaces it, so **one ref moves at most
///   once in two round trips**, however many writers it has. Wait a random time
///   after a conflict if there are many.
/// - When a reply is lost, the store reads the ref again to find out if its
///   write was applied. It fails with [`Error::Backend`] only if S3 does not
///   answer, or if 128 other writes hide the answer.
///
/// ```
/// use covalence_cas_refs::{Error, Refs, s3::S3Refs};
/// use covalence_kv_s3::{Credentials, S3Kv};
///
/// let location = "s3://bucket/refs/".parse()?;
/// let credentials = Credentials::new("key", "secret");
/// let refs = S3Refs::new(S3Kv::new("http://127.0.0.1:9000", "us-east-1", location, credentials)?);
/// assert!(matches!(refs.get(""), Err(Error::Name)));
/// # Ok::<(), covalence_kv_s3::Error>(())
/// ```
pub struct S3Refs(S3Kv);

impl S3Refs {
    /// The refs under the bucket and prefix of `store`.
    pub fn new(store: S3Kv) -> Self {
        Self(store)
    }

    fn read(&self, key: &str) -> Result<Option<(Record, String)>, Error> {
        self.0
            .read_versioned(key.as_bytes(), MAX_RECORD)
            .map_err(backend)?
            .map(|(bytes, etag)| Ok((Record::decode(&bytes)?, etag)))
            .transpose()
    }

    /// Whether S3 stored `record` in place of the object with `etag`, or of
    /// none.
    fn store(&self, key: &str, etag: Option<&str>, record: &Record) -> Result<bool, Error> {
        let bytes = record.encode()?.into();
        let Some(etag) = etag else {
            return self.0.put_new(key.as_bytes(), bytes).or_else(|error| {
                // S3 answers 409 when another write to the key is in progress.
                if busy(&error) {
                    Ok(false)
                } else {
                    Err(backend(error))
                }
            });
        };
        let stored = self.0.replace_versioned(key.as_bytes(), bytes, etag);
        stored.map_err(backend)
    }

    fn write(&self, name: &str, write: Write) -> Result<Cell, Error> {
        check_name(name)?;
        let key = encode(name);
        let (epoch, id) = covalence_lib_rand::random::<(u64, i64)>();
        let mut tried: Option<Cell> = None;
        for attempt in 0..ATTEMPTS {
            let (record, etag) = self.read(&key)?.unzip();
            let record = record.unwrap_or_else(|| Record {
                cell: Cell::missing(epoch),
                writes: Vec::new(),
            });
            if let Some(next) = tried
                && record.has(id, next.version.generation)?
            {
                return Ok(next);
            }
            let next = write.apply(record.cell)?;
            if self.store(&key, etag.as_deref(), &record.then(next, id))? {
                return Ok(next);
            }
            // Either another write came first, or an earlier attempt of this
            // request was stored and its reply lost. The next read tells.
            tried = Some(next);
            let pause = covalence_lib_rand::random_range(0..5 << attempt);
            thread::sleep(Duration::from_millis(pause));
        }
        Err(backend("S3 kept refusing a write whose condition holds"))
    }
}

impl Refs for S3Refs {
    fn get(&self, name: &str) -> Result<Option<Head>, Error> {
        check_name(name)?;
        let found = self.read(&encode(name))?;
        Ok(found.and_then(|(record, _)| record.cell.head()))
    }

    writes!();

    fn list(
        &self,
        prefix: &str,
        after: &str,
        limit: NonZeroUsize,
    ) -> Result<Vec<(String, Head)>, Error> {
        let (prefix, after) = (encode(prefix), encode(after));
        let read = |object: &ObjectInfo| {
            let name = decode(&object.key)
                .ok_or_else(|| backend("an object under the prefix is not a ref"))?;
            let head = self
                .read(&object.key)?
                .and_then(|(record, _)| record.cell.head());
            Ok(head.map(|head| (name, head)))
        };
        let mut heads = Vec::new();
        let mut continuation = None;
        let mut wanted = limit.get().min(PAGE);
        loop {
            let options = ListOptions {
                continuation: continuation.as_deref(),
                start_after: Some(after.as_str()).filter(|after| !after.is_empty()),
                max_keys: Some(wanted as u16),
            };
            let page = self.0.list_with(&prefix, &options).map_err(backend)?;
            let found = parallel(&page.objects, self.0.parallelism(Op::Get), read)?;
            let missing = limit.get() - heads.len();
            heads.extend(found.into_iter().flatten().take(missing));
            continuation = page.next;
            if continuation.is_none() || heads.len() == limit.get() {
                return Ok(heads);
            }
            // Deleted refs left the page short. Look further each time, so
            // that a small limit does not mean a request for each of them.
            wanted = (wanted * 2).min(PAGE);
        }
    }
}

fn busy(error: &covalence_kv_trait::Error) -> bool {
    let covalence_kv_trait::Error::Backend { source } = error else {
        return false;
    };
    matches!(
        source.downcast_ref(),
        Some(covalence_kv_s3::Error::Status { status: 409, .. })
    )
}

fn encode(name: &str) -> String {
    name.bytes()
        .flat_map(|byte| [byte >> 4, byte & 15])
        .map(|digit| HEX[usize::from(digit)] as char)
        .collect()
}

fn decode(key: &str) -> Option<String> {
    let digit = |byte: &u8| HEX.iter().position(|digit| digit == byte);
    let bytes = key.as_bytes().chunks(2).map(|pair| match pair {
        [high, low] => Some((digit(high)? << 4 | digit(low)?) as u8),
        _ => None,
    });
    String::from_utf8(bytes.collect::<Option<_>>()?).ok()
}

/// What an object holds: a cell, and the random IDs of the last writes that
/// led to it, newest first.
struct Record {
    cell: Cell,
    writes: Vec<i64>,
}

impl Record {
    fn then(&self, cell: Cell, id: i64) -> Self {
        let earlier = self.writes.iter().copied().take(WRITES - 1);
        Self {
            cell,
            writes: std::iter::once(id).chain(earlier).collect(),
        }
    }

    /// Whether write `id` gave the name this `generation`. An error if too
    /// many writes came after it to tell.
    fn has(&self, id: i64, generation: u64) -> Result<bool, Error> {
        let Some(age) = self.cell.version.generation.checked_sub(generation) else {
            return Ok(false);
        };
        let write = usize::try_from(age)
            .ok()
            .and_then(|age| self.writes.get(age));
        match write {
            Some(write) => Ok(*write == id),
            None => Err(backend(
                "too many later writes to tell if this one was applied",
            )),
        }
    }

    fn encode(&self) -> Result<Vec<u8>, Error> {
        let Version { epoch, generation } = self.cell.version;
        let writes = self.writes.iter().copied().map(Value::Integer).collect();
        Value::Map(
            [
                ("epoch", Value::Integer(epoch as i64)),
                ("generation", Value::Integer(generation as i64)),
                ("root", self.cell.root.map_or(Value::Null, Value::Link)),
                ("writes", Value::List(writes)),
            ]
            .map(|(name, value)| (name.to_owned(), value))
            .into(),
        )
        .encode()
        .map_err(backend)
    }

    fn decode(bytes: &[u8]) -> Result<Self, Error> {
        let invalid = || backend("an object under the prefix is not a ref");
        let integer = |value: &Value| match value {
            Value::Integer(value) => Some(*value),
            _ => None,
        };
        let value = Value::decode(bytes).map_err(backend)?;
        let Value::Map(fields) = value else {
            return Err(invalid());
        };
        let parse = || {
            let generation = integer(fields.get("generation")?)?;
            let version = Version {
                epoch: integer(fields.get("epoch")?)? as u64,
                generation: generation.try_into().ok()?,
            };
            let root = match fields.get("root")? {
                Value::Null => None,
                Value::Link(root) => Some(*root),
                _ => return None,
            };
            let Value::List(writes) = fields.get("writes")? else {
                return None;
            };
            Some(Self {
                cell: Cell { root, version },
                writes: writes.iter().map(integer).collect::<Option<_>>()?,
            })
        };
        parse().ok_or_else(invalid)
    }
}
