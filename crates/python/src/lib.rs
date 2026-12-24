mod archive;
mod cache;
mod checker;
mod clients;
mod config;
mod digest;
mod directory;
mod errors;
mod events;
mod exchange;
mod files;
mod history;
mod lean;
mod lean_graph;
mod maps;
#[cfg(unix)]
mod oci;
mod refs;
mod repo;
mod sandbox;
#[cfg(unix)]
mod snapshot;
mod sqlite;
mod streams;
mod tasks;
mod telemetry;
#[cfg(unix)]
mod tree;
mod vfs;

use std::{
    collections::{BTreeMap, hash_map::DefaultHasher},
    fs::{File, Permissions},
    hash::{Hash, Hasher},
    io::{self, BufReader, Seek},
    path::{Path, PathBuf},
    sync::Arc,
};

use covalence_blob_trait::{Blob, BlobExt, Slice};
use covalence_cas_kv::{Compression, KvCas};
use covalence_cas_memory::MemoryCas;
use covalence_cas_sqlite::{FossilCas, SimpleSqliteCas};
use covalence_cas_trait::{Cas, CasExt, GetExt};
use covalence_kv_memory::MemoryKv;
use covalence_kv_s3::{AwsOptions, S3Kv, S3Location};
use covalence_kv_trait::Kv;
use covalence_lib_cid::{Bdasl, Blake3, Cid, Cid64, Codec, Fact, Format, HashFn, Multicodec};
use covalence_lib_dasl::{Builder, DecodeProfile, Error, Event, Value};
use covalence_lib_data::Bytes;
use covalence_lib_python::pyo3;
use covalence_lib_telemetry::{Operation, operation};
use pyo3::{
    exceptions::{PyTypeError, PyValueError},
    intern,
    prelude::*,
    pybacked::{PyBackedBytes, PyBackedStr},
    types::{
        PyBool, PyBytes, PyDict, PyFloat, PyInt, PyIterator, PyList, PyMapping, PyString, PyTuple,
    },
};

use crate::{
    errors::{Class, raise, raise_as},
    telemetry::run,
};

/// Bad input, as `ValueError`.
fn fail(error: impl std::fmt::Display) -> PyErr {
    PyValueError::new_err(error.to_string())
}

/// Accept a nonnegative integer bound, excluding booleans.
fn count<T: TryFrom<u64>>(obj: &Bound<'_, PyAny>) -> PyResult<T> {
    obj.cast_exact::<PyInt>().map_err(fail)?;
    T::try_from(obj.extract::<u64>().map_err(fail)?).map_err(|_| fail("size too large"))
}

/// A code that fits in a CID.
fn code(code: u64) -> PyResult<Multicodec> {
    if code < 1 << 63 {
        Ok(Multicodec(code))
    } else {
        Err(fail(format!("code {code:#x} is too large")))
    }
}

/// Defines a Python class wrapping a [`Multicodec`], named by `$names`, the
/// first of each being the canonical name.
macro_rules! code_class {
    ($(#[$doc:meta])* $rust:ident, $py:literal, $arg:ident, $kind:literal, { $($code:expr => [$($name:literal),+]),+ $(,)? }) => {
        $(#[$doc])*
        #[pyclass(skip_from_py_object, frozen, eq, hash, name = $py, module = "covalence")]
        #[pyo3(crate = "covalence_lib_python::pyo3")]
        #[derive(Clone, Copy, PartialEq, Eq, Hash)]
        struct $rust(Multicodec);

        impl $rust {
            fn named(name: &str) -> Option<Self> {
                match name {
                    $($($name)|+ => Some(Self($code)),)+
                    _ => None,
                }
            }

            fn name(&self) -> Option<&'static str> {
                match self.0 {
                    $(code if code == $code => Some([$($name),+][0]),)+
                    _ => None,
                }
            }
        }

        #[pymethods]
        #[pyo3(crate = "covalence_lib_python::pyo3")]
        impl $rust {
            #[new]
            fn new(name: &str) -> PyResult<Self> {
                Self::named(name).ok_or_else(|| fail(format!(concat!("unknown ", $kind, " {:?}"), name)))
            }

            #[doc = concat!("The ", $kind, " with multicodec code `code`, named or not.\n\n- A code from 2**63 to 2**64 - 1 raises ValueError.\n- A negative code, or one of 2**64 or more, raises OverflowError.")]
            #[staticmethod]
            fn from_code(code: u64) -> PyResult<Self> {
                Ok(Self(crate::code(code)?))
            }

            #[doc = concat!("The ", $kind, "'s name, or None if Covalence has none for it.")]
            #[getter(name)]
            fn py_name(&self) -> Option<&'static str> {
                self.name()
            }

            /// The multicodec code.
            #[getter]
            fn code(&self) -> u64 {
                self.0 .0
            }

            fn __str__(&self) -> String {
                self.name().map_or_else(|| format!("{:#x}", self.0 .0), str::to_owned)
            }

            fn __repr__(&self) -> String {
                match self.name() {
                    Some(name) => format!(concat!($py, "('{}')"), name),
                    None => format!(concat!($py, ".from_code({:#x})"), self.0 .0),
                }
            }
        }

        /// A `str` name or the class itself.
        #[derive(FromPyObject)]
        #[pyo3(crate = "covalence_lib_python::pyo3")]
        enum $arg<'py> {
            Object(PyRef<'py, $rust>),
            Name(PyBackedStr),
        }

        impl $arg<'_> {
            fn code(&self) -> PyResult<Multicodec> {
                match self {
                    $arg::Object(object) => Ok(object.0),
                    $arg::Name(name) => Ok($rust::new(name)?.0),
                }
            }
        }
    };
}

code_class!(
    /// A CID's codec, which says how its bytes are encoded.
    ///
    /// `Codec(name)` takes "raw", "dag-cbor" (or "drisl") or "git-raw"; other
    /// names raise ValueError. `from_code` takes any multicodec code. Codecs
    /// compare and hash by code.
    ///
    /// >>> from covalence import Codec
    /// >>> Codec('drisl')
    /// Codec('dag-cbor')
    /// >>> Codec('raw').code
    /// 85
    /// >>> Codec.from_code(0x99).name is None
    /// True
    PyCodec, "Codec", CodecArg, "codec", {
    Multicodec::RAW => ["raw"],
    Multicodec::DAG_CBOR => ["dag-cbor", "drisl"],
    Multicodec::GIT_RAW => ["git-raw"],
});

code_class!(
    /// A CID's hash function.
    ///
    /// `Hash(name)` takes a multicodec name ("sha1", "sha2-256", "sha2-512",
    /// "sha3-256", "blake3") or a `hashlib` name ("sha256", "sha512",
    /// "sha3_256"); other names raise ValueError. `from_code` takes any
    /// multicodec code. Hashes compare and hash by code.
    ///
    /// >>> from covalence import Hash
    /// >>> Hash('sha2-256')
    /// Hash('sha256')
    /// >>> Hash('blake3').code
    /// 30
    PyHash, "Hash", HashArg, "hash", {
    Multicodec::SHA1 => ["sha1"],
    Multicodec::SHA2_256 => ["sha256", "sha2-256"],
    Multicodec::SHA2_512 => ["sha512", "sha2-512"],
    Multicodec::SHA3_256 => ["sha3_256", "sha3-256"],
    Multicodec::BLAKE3 => ["blake3"],
});

/// A binary or text CID.
#[derive(FromPyObject)]
#[pyo3(crate = "covalence_lib_python::pyo3")]
enum CidArg {
    Text(PyBackedStr),
    Bytes(PyBackedBytes),
}

/// A content identifier: a CIDv1 with a digest of at most 64 bytes.
///
/// `Cid(cid)` parses text or binary, as `from_text` or `from_bytes` does.
/// `str` gives the text and `bytes` the binary form. CIDs compare and hash
/// by value, and match as `Cid(codec, hash, digest)`.
///
/// >>> from covalence import Cid
/// >>> cid = Cid.of(b'hello', 'sha256')
/// >>> Cid(str(cid)) == Cid(bytes(cid)) == cid
/// True
/// >>> cid.codec, cid.hash
/// (Codec('raw'), Hash('sha256'))
#[pyclass(
    skip_from_py_object,
    frozen,
    eq,
    hash,
    name = "Cid",
    module = "covalence"
)]
#[pyo3(crate = "covalence_lib_python::pyo3")]
#[derive(Clone, PartialEq, Eq, Hash)]
struct PyCid {
    inner: Cid64,
}

impl PyCid {
    fn new_cid(codec: Multicodec, hash: Multicodec, digest: &[u8]) -> PyResult<Self> {
        Ok(Self {
            inner: Cid64::new(Format { codec, hash }, digest).map_err(raise)?,
        })
    }
}

impl PyCid {
    /// The DASL CID, or `ValueError`.
    fn dasl(&self) -> PyResult<Cid<Bdasl>> {
        Cid::try_from(self.inner).map_err(|_| fail(format!("{} is not a DASL CID", self.inner)))
    }
}

impl PyCid {
    /// The CID as a store key, or `ValueError`.
    fn key(&self) -> PyResult<Cid> {
        Cid::try_from(self.inner)
            .map_err(|_| fail(format!("{} has a digest over 32 bytes", self.inner)))
    }

    /// The raw BLAKE3 CID with this digest, or `ValueError` for another hash.
    fn blake3(&self) -> PyResult<Blake3> {
        self.key()?
            .raw_blake3()
            .ok_or_else(|| fail(format!("{} is not a BLAKE3 CID", self.inner)))
    }
}

impl From<Cid<Bdasl>> for PyCid {
    fn from(cid: Cid<Bdasl>) -> Self {
        PyCid { inner: cid.into() }
    }
}

#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl PyCid {
    #[classattr]
    fn __match_args__() -> (&'static str, &'static str, &'static str) {
        ("codec", "hash", "digest")
    }

    #[new]
    fn new(cid: CidArg) -> PyResult<Self> {
        match cid {
            CidArg::Text(text) => Self::from_text(&text),
            CidArg::Bytes(bytes) => Self::from_bytes(bytes),
        }
    }

    /// Parse a CID's text: lowercase base32 with a `b` prefix.
    ///
    /// Invalid text raises ValueError.
    #[staticmethod]
    fn from_text(text: &str) -> PyResult<Self> {
        Ok(Self {
            inner: text.parse().map_err(raise)?,
        })
    }

    /// Parse a CID's binary form.
    ///
    /// Invalid bytes raise ValueError.
    #[staticmethod]
    fn from_bytes(data: PyBackedBytes) -> PyResult<Self> {
        Ok(Self {
            inner: Cid64::from_bytes(&data).map_err(raise)?,
        })
    }

    /// The CID made of `codec`, `hash` and `digest`.
    ///
    /// The codec and hash may be objects or names. The digest is not checked
    /// against the hash; one over 64 bytes raises ValueError.
    #[staticmethod]
    fn from_parts(codec: CodecArg<'_>, hash: HashArg<'_>, digest: PyBackedBytes) -> PyResult<Self> {
        Self::new_cid(codec.code()?, hash.code()?, &digest)
    }

    /// The CID of `data`, hashed with `hash` and labelled with `codec`.
    ///
    /// The defaults are BLAKE3 and raw. Covalence computes SHA-1, SHA-256,
    /// SHA-512, SHA3-256 and BLAKE3; another hash raises UnsupportedError.
    #[staticmethod]
    #[pyo3(signature = (data, hash = None, codec = None))]
    fn of(
        py: Python<'_>,
        data: PyBackedBytes,
        hash: Option<HashArg<'_>>,
        codec: Option<CodecArg<'_>>,
    ) -> PyResult<Self> {
        let hash = hash.map_or(Ok(Multicodec::BLAKE3), |hash| hash.code())?;
        let codec = codec.map_or(Ok(Multicodec::RAW), |codec| codec.code())?;
        let digest = py
            .detach(|| hash.digest(&data))
            .ok_or_else(|| raise_as(Class::Unsupported, format!("cannot hash with {hash:?}")))?;
        Self::new_cid(codec, hash, &digest)
    }

    /// The raw BLAKE3 CID of the file at `path`, as `Cas.put_file` stores it.
    ///
    /// Reads the file without holding it in memory.
    #[staticmethod]
    fn of_file(py: Python<'_>, path: PathBuf) -> PyResult<Self> {
        let (_, cid, _) = py.detach(|| hash_file(&path))?;
        Ok(Self { inner: cid.into() })
    }

    /// The raw BLAKE3 CID of a seekable binary file object, without storing it.
    ///
    /// - Reads once from offset zero, requesting at most 1 MiB at once,
    ///   without holding the complete file in memory.
    /// - `max_bytes` bounds the accepted source length. If given,
    ///   `expected_length` must not exceed it and must match the source exactly.
    ///   A length violation raises ValueError. Reads at most one extra byte
    ///   to check the end.
    /// - Calls `seek(0)` and `read(n)`. `seek` must return zero; `read` must
    ///   return bytes or bytearray, at most `n` bytes. Short reads are allowed;
    ///   empty bytes end the source. Source exceptions propagate unchanged.
    /// - Never closes the source. On success its position is at EOF.
    ///   The caller must keep it unchanged and exclusively owned until this
    ///   returns. This does not create a filesystem snapshot.
    #[staticmethod]
    #[pyo3(signature = (file, *, max_bytes, expected_length = None))]
    fn of_fileobj(
        py: Python<'_>,
        file: Py<PyAny>,
        max_bytes: u64,
        expected_length: Option<u64>,
    ) -> PyResult<Self> {
        let cid = streams::hash_fileobj(py, file, max_bytes, expected_length)?;
        Ok(Self { inner: cid.into() })
    }

    /// The CID with the same hash and digest and the raw codec.
    fn to_raw(&self) -> Self {
        Self::new_cid(Multicodec::RAW, self.inner.hash(), self.inner.digest())
            .expect("only the codec changed")
    }

    fn __str__(&self) -> String {
        self.inner.to_string()
    }

    fn __repr__(&self) -> String {
        format!("Cid('{}')", self.inner)
    }

    /// The binary form.
    fn __bytes__<'py>(&self, py: Python<'py>) -> Bound<'py, PyBytes> {
        PyBytes::new(py, &self.inner.to_bytes())
    }

    /// The codec.
    #[getter]
    fn codec(&self) -> PyCodec {
        PyCodec(self.inner.codec())
    }

    /// The hash function.
    #[getter]
    fn hash(&self) -> PyHash {
        PyHash(self.inner.hash())
    }

    /// The digest.
    #[getter]
    fn digest<'py>(&self, py: Python<'py>) -> Bound<'py, PyBytes> {
        PyBytes::new(py, self.inner.digest())
    }
}

// Nesting past `MAX_DEPTH` fails before recursing, which also stops cyclic input.
fn feed(builder: &mut Builder, obj: &Bound<'_, PyAny>) -> PyResult<()> {
    let mut push = |event| builder.push(event).map_err(raise);
    if let Ok(value) = obj.extract::<PyRef<'_, PyValue>>() {
        return value.inner.events().try_for_each(push);
    }
    if obj.is_none() {
        return push(Event::Null);
    }
    if obj.is_instance_of::<PyBool>() {
        return push(Event::Bool(obj.extract()?));
    }
    if obj.is_instance_of::<PyInt>() {
        let value = obj
            .extract()
            .map_err(|_| fail(format!("integer {obj} is outside i64")))?;
        return push(Event::Integer(value));
    }
    if obj.is_instance_of::<PyFloat>() {
        return Err(raise(Error::Float));
    }
    if let Ok(value) = obj.cast::<PyString>() {
        return push(Event::String(value.to_str()?));
    }
    if let Ok(cid) = obj.extract::<PyRef<'_, PyCid>>() {
        return push(Event::Link(cid.dasl()?));
    }
    let items: Option<Vec<_>> = match obj.cast::<PyList>() {
        Ok(list) => Some(list.iter().collect()),
        Err(_) => obj
            .cast::<PyTuple>()
            .ok()
            .map(|tuple| tuple.iter().collect()),
    };
    if let Some(items) = items {
        push(Event::List(items.len()))?;
        return items.iter().try_for_each(|item| feed(builder, item));
    }
    if let Ok(dict) = obj.cast::<PyDict>() {
        let mut entries = Vec::with_capacity(dict.len());
        for (key, value) in dict.iter() {
            let key = key
                .cast::<PyString>()
                .map_err(|_| PyTypeError::new_err("map keys must be strings"))?
                .to_str()?
                .to_owned();
            entries.push((key, value));
        }
        entries.sort_by(|(a, _), (b, _)| (a.len(), a).cmp(&(b.len(), b)));
        push(Event::Map(entries.len()))?;
        for (key, value) in &entries {
            builder.push(Event::String(key)).map_err(raise)?;
            feed(builder, value)?;
        }
        return Ok(());
    }
    let bytes = obj.extract::<PyBackedBytes>().map_err(|_| {
        let name = obj
            .get_type()
            .name()
            .map_or_else(|_| "?".into(), |name| name.to_string());
        PyTypeError::new_err(format!("{name} cannot be a DASL value"))
    })?;
    push(Event::Bytes(&bytes))
}

fn mapping<'py, T>(
    items: Option<&Bound<'py, PyMapping>>,
    extract: impl Fn(&Bound<'py, PyAny>) -> PyResult<T>,
) -> PyResult<BTreeMap<String, T>> {
    let Some(items) = items else {
        return Ok(BTreeMap::new());
    };
    items
        .items()?
        .iter()
        .map(|pair| {
            let (name, value) = pair.extract::<(String, Bound<'py, PyAny>)>()?;
            Ok((name, extract(&value)?))
        })
        .collect()
}

fn to_native(py: Python<'_>, value: &Value) -> PyResult<Py<PyAny>> {
    Ok(match value {
        Value::Null => py.None(),
        Value::Bool(value) => value.into_pyobject(py)?.to_owned().into_any().unbind(),
        Value::Integer(value) => value.into_pyobject(py)?.into_any().unbind(),
        Value::String(value) => value.into_pyobject(py)?.into_any().unbind(),
        Value::Bytes(value) => PyBytes::new(py, value).into_any().unbind(),
        Value::Link(cid) => Py::new(py, PyCid::from(*cid))?.into_any(),
        Value::List(items) => PyList::new(
            py,
            items
                .iter()
                .map(|item| to_native(py, item))
                .collect::<PyResult<Vec<_>>>()?,
        )?
        .into_any()
        .unbind(),
        Value::Map(map) => {
            let dict = PyDict::new(py);
            for (key, value) in map {
                dict.set_item(key, to_native(py, value)?)?;
            }
            dict.into_any().unbind()
        }
    })
}

/// A DASL value: null, bool, integer, bytes, string, list, map or link.
///
/// Map keys are strings. `Value(value)` takes None, bool, int, str, bytes,
/// `Cid`, `Value`, and lists, tuples and dicts with str keys of them. It
/// checks the same rules as `decode`:
///
/// - Links must be DASL CIDs: raw or DRISL, with a SHA-256 or BLAKE3 digest.
/// - Integers outside i64, floats and nesting deeper than 126 raise
///   ValueError.
///
/// Other types raise TypeError. Values compare and hash by value.
///
/// >>> from covalence import Value
/// >>> value = Value({'a': [1, b'x']})
/// >>> Value.decode(value.encode()) == value
/// True
/// >>> value.to_json()
/// '{"a":[1,{"$bytes":"eA"}]}'
#[pyclass(
    skip_from_py_object,
    frozen,
    eq,
    hash,
    name = "Value",
    module = "covalence"
)]
#[pyo3(crate = "covalence_lib_python::pyo3")]
#[derive(Clone, PartialEq, Eq, Hash)]
struct PyValue {
    inner: Value,
}

#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl PyValue {
    #[new]
    fn new(value: &Bound<'_, PyAny>) -> PyResult<Self> {
        let mut builder = Builder::default();
        feed(&mut builder, value)?;
        Ok(Self {
            inner: builder.finish().map_err(raise)?,
        })
    }

    /// The kind of value, as a string.
    ///
    /// One of "null", "bool", "integer", "bytes", "string", "list", "map" or
    /// "link".
    ///
    /// >>> from covalence import Value
    /// >>> Value([1, 'a']).kind
    /// 'list'
    #[getter]
    fn kind(&self) -> &'static str {
        match self.inner {
            Value::Null => "null",
            Value::Bool(_) => "bool",
            Value::Integer(_) => "integer",
            Value::Bytes(_) => "bytes",
            Value::String(_) => "string",
            Value::List(_) => "list",
            Value::Map(_) => "map",
            Value::Link(_) => "link",
        }
    }

    /// The value as None, bool, int, str, bytes, `Cid`, lists and dicts.
    fn to_native(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        to_native(py, &self.inner)
    }

    /// The DRISL encoding.
    fn encode<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyBytes>> {
        let bytes = py.detach(|| self.inner.encode()).map_err(raise)?;
        Ok(PyBytes::new(py, &bytes))
    }

    /// Decode exactly one DRISL value.
    ///
    /// `profile` is `"lenient"` by default. `"strict"` requires SHA-256 links,
    /// and `"bdasl"` also allows BLAKE3 links. Invalid input raises ValueError.
    #[staticmethod]
    #[pyo3(signature = (data, *, profile="lenient"))]
    fn decode(py: Python<'_>, data: PyBackedBytes, profile: &str) -> PyResult<Self> {
        let profile = match profile {
            "strict" => DecodeProfile::Strict,
            "bdasl" => DecodeProfile::Bdasl,
            "lenient" => DecodeProfile::Lenient,
            _ => return Err(PyValueError::new_err("expected strict, bdasl, or lenient")),
        };
        Ok(Self {
            inner: py
                .detach(|| Value::decode_with_profile(&data, profile))
                .map_err(raise)?,
        })
    }

    /// The value as ATProto JSON.
    ///
    /// Links become `{"$link": "<CID>"}` and bytes `{"$bytes": "<base64>"}`.
    fn to_json(&self, py: Python<'_>) -> PyResult<String> {
        py.detach(|| self.inner.to_json()).map_err(raise)
    }

    /// Parse ATProto JSON, as `to_json` writes it.
    ///
    /// Invalid JSON raises ValueError.
    ///
    /// >>> from covalence import Value
    /// >>> Value.from_json('{"a": {"$bytes": "eA"}}') == Value({'a': b'x'})
    /// True
    #[staticmethod]
    fn from_json(py: Python<'_>, text: &str) -> PyResult<Self> {
        Ok(Self {
            inner: py.detach(|| Value::from_json(text)).map_err(raise)?,
        })
    }

    /// The DRISL CID of this value, hashed with BLAKE3 or SHA-256.
    ///
    /// Pass a Hash or its name. The default is BLAKE3, as in `Cas.put_value`.
    /// Other hashes raise ValueError. The choice leaves embedded links unchanged.
    #[pyo3(signature = (hash = None))]
    fn cid(&self, py: Python<'_>, hash: Option<HashArg<'_>>) -> PyResult<PyCid> {
        let code = hash.map_or(Ok(Multicodec::BLAKE3), |hash| hash.code())?;
        let hash = HashFn::from_code(code).ok_or_else(|| fail("expected a DASL hash"))?;
        let cid = py.detach(|| {
            self.inner
                .encode()
                .map(|bytes| Cid::<Bdasl>::of(Codec::Drisl, hash, &bytes))
        });
        Ok(cid.map_err(raise)?.into())
    }

    /// The CIDs the value links to, in encoding order, with repeats.
    fn links(&self) -> Vec<PyCid> {
        self.inner.links().map(PyCid::from).collect()
    }

    fn __repr__(&self, py: Python<'_>) -> PyResult<String> {
        Ok(format!("Value({})", self.to_native(py)?.bind(py).repr()?))
    }
}

/// A store of byte values under byte keys.
///
/// Build one with `memory` or `s3`. A failure of the storage underneath
/// raises StoreError.
///
/// >>> from covalence import Kv
/// >>> kv = Kv.memory()
/// >>> kv.put(b'key', b'value')
/// >>> kv.get(b'key'), kv.get(b'other'), kv.exists(b'key')
/// (b'value', None, True)
#[pyclass(frozen, name = "Kv", module = "covalence")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
struct PyKv {
    inner: Arc<dyn Kv>,
}

#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl PyKv {
    /// A new, empty store in memory.
    #[staticmethod]
    fn memory() -> Self {
        Self {
            inner: MemoryKv::default().into_dyn(),
        }
    }

    /// A store in S3, configured as the AWS SDKs are.
    ///
    /// `location` is an `s3://bucket/prefix/` URL, or a bucket name with
    /// `prefix`. `region` and `profile` override the SDK configuration.
    /// `concurrency` is how many parts or read ranges of one value move at
    /// once (16 by default; 0 counts as 1). Upload parts start at 8 MiB and
    /// grow when needed to keep to 10,000 parts; read ranges stay at 8 MiB.
    ///
    /// `upload_buffer_bytes` optionally caps aggregate upload payload
    /// reservations across calls sharing this store. An upload reserves the
    /// smaller of its length and its part size times its worker count before
    /// reading its source, allocating parts or sending requests. Insufficient
    /// capacity raises StoreError immediately; zero admits only empty uploads.
    /// Reservations last through retries and cleanup. Caller-owned sources,
    /// read buffers, allocator overhead, HTTP/TLS buffers and metadata are
    /// additional memory; this is not an RSS limit. Already owned values also
    /// reserve their planned payload, though their parts share that allocation.
    ///
    /// - An invalid location, a URL with `prefix` too, or no region raises
    ///   ValueError.
    /// - Keys must be UTF-8 with non-empty `/`-separated segments other than
    ///   `.` and `..`; other keys raise StoreError.
    /// - Credentials are fetched at the first request; missing or failed
    ///   credentials raise StoreError then.
    /// - A 403 without `s3:ListBucket` raises DeniedError. A bare HEAD 404
    ///   counts as a miss even if the bucket itself is missing. GET reports
    ///   absence only for a 404 identifying NoSuchKey.
    #[staticmethod]
    #[pyo3(signature = (location, prefix = None, *, region = None, profile = None, concurrency = None, upload_buffer_bytes = None))]
    fn s3(
        py: Python<'_>,
        location: &str,
        prefix: Option<&str>,
        region: Option<String>,
        profile: Option<String>,
        concurrency: Option<usize>,
        upload_buffer_bytes: Option<u64>,
    ) -> PyResult<Self> {
        let kv = s3_store(py, location, prefix, region, profile)?;
        let kv = match concurrency {
            Some(parts) => kv.concurrency(parts),
            None => kv,
        };
        let kv = match upload_buffer_bytes {
            Some(bytes) => kv.upload_buffer_bytes(bytes),
            None => kv,
        };
        Ok(Self {
            inner: kv.into_dyn(),
        })
    }

    /// The value under `key`, or None if there is none.
    fn get<'py>(
        &self,
        py: Python<'py>,
        key: PyBackedBytes,
    ) -> PyResult<Option<Bound<'py, PyBytes>>> {
        let value = py.detach(|| self.inner.get(&key)).map_err(raise)?;
        Ok(value.map(|value| PyBytes::new(py, &value)))
    }

    /// Store `value` under `key`, replacing any value there.
    fn put(&self, py: Python<'_>, key: PyBackedBytes, value: PyBackedBytes) -> PyResult<()> {
        let value = Bytes::from_owner(value);
        py.detach(|| self.inner.put(&key, value)).map_err(raise)
    }

    /// Whether there is a value under `key`, without reading it.
    fn exists(&self, py: Python<'_>, key: PyBackedBytes) -> PyResult<bool> {
        py.detach(|| self.inner.exists(&key)).map_err(raise)
    }
}

/// The S3 store that `Kv.s3` documents, configured as the AWS SDKs are.
fn s3_store(
    py: Python<'_>,
    location: &str,
    prefix: Option<&str>,
    region: Option<String>,
    profile: Option<String>,
) -> PyResult<S3Kv> {
    let location = match (location.strip_prefix("s3://"), prefix) {
        (None, prefix) => S3Location::new(location, prefix.unwrap_or_default()),
        (Some(_), None) => location.parse(),
        (Some(_), Some(_)) => {
            return Err(fail(
                "pass the prefix in the s3:// URL or with a bucket name",
            ));
        }
    }
    .map_err(raise)?;
    let options = AwsOptions {
        profile,
        region,
        ..AwsOptions::default()
    };
    py.detach(|| S3Kv::from_aws(location, &options))
        .map_err(raise)
}

/// Bytes to snapshot, or a blob whose source to share.
#[derive(FromPyObject)]
#[pyo3(crate = "covalence_lib_python::pyo3")]
enum BlobArg<'py> {
    Blob(PyRef<'py, PyBlob>),
    Bytes(PyBackedBytes),
}

/// Bytes read whole or by range, not checked except by `fact`.
///
/// - `Blob(data)` holds a snapshot of `data` in memory.
/// - `Blob(blob)` shares `blob`'s source.
/// - Copies keep their class and share the source.
///
/// Its methods are not virtual: a Python subclass's overrides change what
/// Python callers see, but `fact` and `slice` read the Rust blob underneath.
///
/// >>> from covalence import Blob
/// >>> blob = Blob(b'hello world')
/// >>> blob.size(), blob.slice(6, 5).read_all()
/// (11, b'world')
#[pyclass(subclass, frozen, name = "Blob", module = "covalence")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
struct PyBlob {
    inner: Arc<dyn Blob>,
}

impl PyBlob {
    /// A blob of `blob`'s class over the same source, with its attributes
    /// copied, or deep copied with `memo`.
    fn copy<'py>(
        blob: &Bound<'py, Self>,
        memo: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let py = blob.py();
        let class = blob.get_type();
        let copy = class.call_method1(intern!(py, "__new__"), (&class, blob))?;
        if let Ok(state) = blob.getattr(intern!(py, "__dict__")) {
            let state = match memo {
                Some(memo) => {
                    memo.set_item(blob.as_ptr() as usize, &copy)?;
                    py.import("copy")?.call_method1("deepcopy", (state, memo))?
                }
                None => state,
            };
            copy.getattr(intern!(py, "__dict__"))?
                .call_method1("update", (state,))?;
        }
        Ok(copy)
    }
}

#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl PyBlob {
    #[new]
    fn new(data: BlobArg<'_>) -> Self {
        let inner = match data {
            BlobArg::Blob(blob) => blob.inner.clone(),
            BlobArg::Bytes(data) => Arc::new(Bytes::from_owner(data)),
        };
        Self { inner }
    }

    /// The size in bytes, as the blob reports it.
    fn size(&self, py: Python<'_>) -> PyResult<u64> {
        py.detach(|| self.inner.size()).map_err(raise)
    }

    /// Up to `length` bytes from `start`; fewer at the end, and none past it.
    ///
    /// >>> from covalence import Blob
    /// >>> blob = Blob(b'hello')
    /// >>> blob.read_range(1, 3)
    /// b'ell'
    /// >>> blob.read_range(4, 10)
    /// b'o'
    /// >>> blob.read_range(5, 1)
    /// b''
    fn read_range<'py>(
        &self,
        py: Python<'py>,
        start: u64,
        length: u64,
    ) -> PyResult<Bound<'py, PyBytes>> {
        let data = py
            .detach(|| self.inner.read_range(start, length))
            .map_err(raise)?;
        if data.len() as u64 > length {
            return Err(raise_as(
                Class::Store,
                "blob returned more bytes than asked",
            ));
        }
        Ok(PyBytes::new(py, &data))
    }

    /// All the bytes.
    fn read_all<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyBytes>> {
        let data = py.detach(|| self.inner.read_all()).map_err(raise)?;
        Ok(PyBytes::new(py, &data))
    }

    /// Up to `length` bytes from `start`, as a blob over the same bytes.
    fn slice(&self, start: u64, length: u64) -> Self {
        Self {
            inner: Arc::new(Slice::new(self.inner.clone(), start, length)),
        }
    }

    /// A checked fact for exactly `cid`, or None if the bytes do not hash to it.
    ///
    /// - A CID with a digest over 32 bytes, such as SHA-512's, raises
    ///   ValueError.
    /// - Covalence checks SHA-1, SHA-256, SHA3-256 and BLAKE3. Another hash,
    ///   or a digest length the hash does not give, raises UnsupportedError.
    ///
    /// >>> from covalence import Blob, Cid
    /// >>> blob = Blob(b'hello')
    /// >>> fact = blob.fact(Cid.of(b'hello', 'sha256'))
    /// >>> fact.cid == Cid.of(b'hello', 'sha256'), fact.data
    /// (True, b'hello')
    /// >>> fact.fact(Cid.of(b'hello', 'sha256', 'drisl')).cid.codec.name
    /// 'dag-cbor'
    /// >>> blob.fact(Cid.of(b'other')) is None
    /// True
    fn fact(&self, py: Python<'_>, cid: PyRef<'_, PyCid>) -> PyResult<Option<Py<PyBlobFact>>> {
        let cid = cid.key()?;
        let fact = py.detach(|| self.inner.fact(&cid)).map_err(raise)?;
        fact.map(|fact| PyBlobFact::new(py, fact)).transpose()
    }

    /// A blob of the same class over the same source.
    fn __copy__<'py>(slf: &Bound<'py, Self>) -> PyResult<Bound<'py, PyAny>> {
        Self::copy(slf, None)
    }

    /// A blob of the same class over the same source: blobs are read-only.
    fn __deepcopy__<'py>(
        slf: &Bound<'py, Self>,
        memo: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        Self::copy(slf, Some(memo))
    }
}

/// Bytes and a CID they hash to: a `Fact`, and a blob of those bytes.
///
/// Facts are equal when their CIDs and bytes are, and hash by CID. This
/// class cannot be subclassed.
///
/// >>> from covalence import BlobFact, Cid
/// >>> fact = BlobFact.of(b'hello')
/// >>> fact.cid == Cid.of(b'hello'), fact.data, fact.value()
/// (True, b'hello', Value(b'hello'))
#[pyclass(frozen, eq, extends = PyBlob, name = "BlobFact", module = "covalence")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
#[derive(PartialEq)]
struct PyBlobFact {
    inner: Fact,
}

impl PyBlobFact {
    /// `inner` as a Python fact, which is a blob of its bytes.
    fn new(py: Python<'_>, inner: Fact) -> PyResult<Py<Self>> {
        Self::over(py, Arc::new(inner.clone()), inner)
    }

    /// `inner` as a Python fact, read through `source`.
    fn over(py: Python<'_>, source: Arc<dyn Blob>, inner: Fact) -> PyResult<Py<Self>> {
        let blob = PyBlob { inner: source };
        Py::new(
            py,
            PyClassInitializer::from(blob).add_subclass(Self { inner }),
        )
    }
}

#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl PyBlobFact {
    /// The fact of `data` and its raw BLAKE3 CID.
    #[staticmethod]
    fn of(py: Python<'_>, data: PyBackedBytes) -> PyResult<Py<Self>> {
        let data = Bytes::from_owner(data);
        let fact = py.detach(|| Fact::<Blake3>::of(data));
        Self::new(py, fact.widen())
    }

    /// The CID the bytes hash to.
    #[getter]
    fn cid(&self) -> PyCid {
        PyCid {
            inner: (*self.inner.claim()).into(),
        }
    }

    /// The bytes.
    #[getter]
    fn data<'py>(&self, py: Python<'py>) -> Bound<'py, PyBytes> {
        PyBytes::new(py, self.inner.bytes())
    }

    /// The bytes decoded as the CID's codec says.
    ///
    /// - DRISL bytes decode to their value; invalid DRISL raises ValueError.
    /// - Raw bytes become a bytes `Value`.
    /// - Another codec raises UnsupportedError.
    fn value(&self, py: Python<'_>) -> PyResult<PyValue> {
        let inner = py.detach(|| Value::from_fact(&self.inner)).map_err(raise)?;
        Ok(PyValue { inner })
    }

    /// Equal facts have equal CIDs, so facts hash by CID.
    fn __hash__(&self) -> u64 {
        let mut hasher = DefaultHasher::new();
        Hash::hash(self.inner.claim(), &mut hasher);
        hasher.finish()
    }

    /// A fact over the same source.
    fn __copy__(slf: &Bound<'_, Self>) -> PyResult<Py<Self>> {
        let source = slf.as_super().get().inner.clone();
        Self::over(slf.py(), source, slf.get().inner.clone())
    }

    /// A fact over the same source: facts are read-only.
    fn __deepcopy__(slf: &Bound<'_, Self>, _memo: &Bound<'_, PyAny>) -> PyResult<Py<Self>> {
        Self::__copy__(slf)
    }

    fn __repr__(&self) -> String {
        let len = self.inner.bytes().len();
        format!("BlobFact(cid={}, len={len})", self.cid().__repr__())
    }
}

/// A content-addressed store, which finds bytes by their CIDs.
///
/// Build one with `memory`, `sqlite_simple`, `fossil`, `fossil_repository`,
/// `http` or `kv`. `sqlite` is an alias for `sqlite_simple`. Writable stores'
/// `put` returns the raw BLAKE3 CID of the bytes, and a BLAKE3 CID with
/// another codec finds the same bytes.
///
/// - A CID with a digest over 32 bytes raises ValueError.
/// - A failed check raises IntegrityError.
/// - A failure of the storage underneath raises StoreError.
///
/// >>> from covalence import Cas, Cid
/// >>> cas = Cas.memory()
/// >>> cid = cas.put(b'hello')
/// >>> cid == Cid.of(b'hello'), cas.get(cid)
/// (True, b'hello')
/// >>> cas.missing([cid, Cid.of(b'other')]) == [Cid.of(b'other')]
/// True
#[pyclass(frozen, name = "Cas", module = "covalence")]
#[pyo3(crate = "covalence_lib_python::pyo3")]
struct PyCas {
    inner: Arc<dyn Cas>,
    #[cfg(unix)]
    sqlite_path: Option<PathBuf>,
}

#[pymethods]
#[pyo3(crate = "covalence_lib_python::pyo3")]
impl PyCas {
    /// Store a Prolly map of strictly increasing byte keys and return its root CID.
    fn put_map(
        &self,
        py: Python<'_>,
        entries: Vec<(PyBackedBytes, PyRef<'_, PyValue>)>,
    ) -> PyResult<PyCid> {
        let entries: Vec<_> = entries
            .into_iter()
            .map(|(k, v)| (Bytes::from_owner(k), v.inner.clone()))
            .collect();
        let put = || {
            py.detach(|| covalence_cas_prolly::Map::build(self.inner.clone(), entries))
                .map(|map| map.root().into())
                .map_err(maps::error)
        };
        run(py, operation!("cas.put_map", CAS), put, |_, _| {})
    }

    /// Read a checked path in a Prolly map, returning None for an absent key.
    fn map_get(&self, py: Python<'_>, root: &PyCid, key: &[u8]) -> PyResult<Option<PyValue>> {
        let map = covalence_cas_prolly::Map::open(self.inner.clone(), root.dasl()?);
        run(
            py,
            operation!("cas.map_get", CAS),
            || maps::get(py, &map, key),
            |span, value| span.hit(value.is_some()),
        )
    }

    /// Read all checked history map rows in key order.
    fn _history_rows<'py>(
        &self,
        py: Python<'py>,
        root: &PyCid,
    ) -> PyResult<Vec<(Bound<'py, PyBytes>, PyValue)>> {
        self.history_rows(py, root).map(|rows| {
            rows.into_iter()
                .map(|(key, inner)| (PyBytes::new(py, &key), PyValue { inner }))
                .collect()
        })
    }

    /// Read one checked map path and return its value, block count and byte count.
    fn _history_lookup(
        &self,
        py: Python<'_>,
        root: &PyCid,
        key: &[u8],
    ) -> PyResult<(Option<PyValue>, u64, u64)> {
        self.history_lookup(py, root, key)
    }

    /// Open a bearer-authenticated HTTP block store.
    ///
    /// Use an HTTPS base URL without credentials, query or fragment. HTTP
    /// is allowed only on 127.0.0.1 for local tests. Redirects are disabled.
    /// Raw and DRISL BLAKE3 CIDs use the same raw CID path under the base.
    /// Each PUT requires a 201 response and a verified GET of the block.
    /// Blocks larger than `max_bytes` (default 32 MiB) raise StoreError.
    /// Set a positive `max_concurrency` to share that many workers and idle
    /// connections across `get_many` and `put_many`. Batches run serially by
    /// default. Single reads and writes run outside the batch pool.
    #[staticmethod]
    #[pyo3(signature = (url, *, bearer, max_bytes = covalence_cas_qr::DEFAULT_BODY_LIMIT, max_concurrency = None))]
    fn http(
        url: &str,
        bearer: &str,
        max_bytes: u64,
        max_concurrency: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Self> {
        let mut store = covalence_cas_qr::HttpCas::bearer(url, bearer, max_bytes).map_err(raise)?;
        if let Some(n) = max_concurrency {
            let width = std::num::NonZeroUsize::new(count(n)?)
                .ok_or_else(|| fail("max_concurrency must be positive"))?;
            store = store.with_read_concurrency(width).map_err(raise)?;
        }
        Ok(Self {
            inner: store.into_dyn(),
            #[cfg(unix)]
            sqlite_path: None,
        })
    }

    /// A new, empty store in memory.
    #[staticmethod]
    fn memory() -> Self {
        Self {
            inner: MemoryCas::default().into_dyn(),
            #[cfg(unix)]
            sqlite_path: None,
        }
    }

    /// A simple SQLite store, as `sqlite_simple(path, read_only=read_only)` makes.
    #[staticmethod]
    #[pyo3(signature = (path = None, *, read_only = false))]
    fn sqlite(py: Python<'_>, path: Option<PathBuf>, read_only: bool) -> PyResult<Self> {
        Self::sqlite_simple(py, path, read_only)
    }

    /// A simple SQLite store at `path`, or in memory without one.
    ///
    /// Keeps uncompressed blobs in the original Covalence SQLite format.
    /// In writable mode, `":memory:"` opens a private in-memory store and an
    /// empty string opens a private temporary database. SQLite interprets
    /// paths starting with `file:` as URIs.
    /// With `read_only=True`, requires an existing path and rejects writes
    /// with UnsupportedError. A missing path raises ValueError; a missing or
    /// invalid file raises StoreError. Read-only opens preserve file settings.
    #[staticmethod]
    #[pyo3(signature = (path = None, *, read_only = false))]
    fn sqlite_simple(py: Python<'_>, path: Option<PathBuf>, read_only: bool) -> PyResult<Self> {
        if read_only && path.is_none() {
            return Err(PyValueError::new_err("read_only requires an existing path"));
        }
        let open_path = path.as_deref();
        #[cfg(unix)]
        let sqlite_path = open_path
            .filter(|path| {
                let bytes = path.as_os_str().as_encoded_bytes();
                !bytes.is_empty() && bytes != b":memory:" && !bytes.starts_with(b"file:")
            })
            .map(std::path::absolute)
            .transpose()?;
        #[cfg(unix)]
        let open_path = sqlite_path.as_deref().or(open_path);

        let store = py
            .detach(|| match open_path {
                Some(path) if read_only => SimpleSqliteCas::open_read_only(path),
                Some(path) => SimpleSqliteCas::open(path),
                None => SimpleSqliteCas::open_in_memory(),
            })
            .map_err(raise)?;
        Ok(Self {
            inner: store.into_dyn(),
            #[cfg(unix)]
            sqlite_path: sqlite_path.filter(|_| !read_only),
        })
    }

    /// A compressed SQLite store at `path`, or in memory without one.
    ///
    /// Uses Fossil's blob encoding in a Covalence database. It is not a
    /// complete Fossil repository. Open an existing Fossil repository with
    /// `fossil_repository`.
    /// Blobs above 64 MiB raise StoreError.
    /// With `read_only=True`, requires an existing path and rejects writes
    /// with UnsupportedError. A missing path raises ValueError; a missing or
    /// invalid file raises StoreError. Read-only opens preserve file settings.
    #[staticmethod]
    #[pyo3(signature = (path = None, *, read_only = false))]
    fn fossil(py: Python<'_>, path: Option<PathBuf>, read_only: bool) -> PyResult<Self> {
        if read_only && path.is_none() {
            return Err(PyValueError::new_err("read_only requires an existing path"));
        }
        let store = py
            .detach(|| match path {
                Some(path) if read_only => FossilCas::open_read_only(path),
                Some(path) => FossilCas::open(path),
                None => FossilCas::open_in_memory(),
            })
            .map_err(raise)?;
        Ok(Self {
            inner: store.into_dyn(),
            #[cfg(unix)]
            sqlite_path: None,
        })
    }

    /// Read blobs from an existing Fossil repository at `path`.
    ///
    /// Opens the repository read-only, without changing it. Raw SHA-1 and
    /// SHA3-256 CIDs address Fossil artifacts by their native hashes.
    /// Writes raise UnsupportedError; a missing or invalid repository
    /// raises StoreError.
    /// Decoding above 64 MiB per fulltext or delta program, or beyond 128
    /// delta links, raises StoreError. Ranges decode the complete artifact.
    #[staticmethod]
    fn fossil_repository(py: Python<'_>, path: PathBuf) -> PyResult<Self> {
        let store = py
            .detach(|| FossilCas::open_repository(path))
            .map_err(raise)?;
        Ok(Self {
            inner: store.into_dyn(),
            #[cfg(unix)]
            sqlite_path: None,
        })
    }

    /// A store of blocks in `kv`, with optional compression.
    ///
    /// - `compression="identity"` (the default) and `compression=None` store
    ///   unchanged bytes under `prefix/blake3/<digest>/bytes`; without a prefix,
    ///   the key is `blake3/<digest>/bytes`.
    /// - The digest is the BLAKE3 digest in lowercase unpadded base32.
    /// - A trailing `/` on `prefix` is optional; an invalid prefix raises
    ///   ValueError.
    /// - `compression="zstd"` stores Zstandard frames under `bytes.zst`,
    ///   keeping CIDs of the uncompressed bytes. `level` sets its compression
    ///   level; zero selects the default and other levels clamp to the supported
    ///   range.
    /// - `compression="deflate"` stores RFC 1950 zlib-wrapped DEFLATE under
    ///   `bytes.deflate`, compatible with Python `zlib` and the browser's
    ///   `CompressionStream("deflate")`. This is not raw DEFLATE.
    /// - `compression="gzip"` stores RFC 1952 gzip under `bytes.gz`, compatible
    ///   with Python `gzip` and the browser's `CompressionStream("gzip")`.
    /// - `compression="br"` stores RFC 7932 Brotli under `bytes.br`. Its HTTP
    ///   token is `br`; the Compression Streams API calls it `"brotli"`, where
    ///   supported. Brotli levels clamp to 0 through 11; zero is the fastest.
    /// - Deflate and gzip levels clamp to 0 through 9; zero disables compression
    ///   while retaining the wrapper. `level` defaults to 3 for every codec.
    ///   Other compression names raise ValueError. Each codec has separate keys.
    ///   Python wheels include all codecs; using one disabled in a custom Rust
    ///   build raises UnsupportedError.
    /// - Deflate and gzip reads require one stream or member, validate checksums
    ///   and reject trailing data, following the browser compression profile.
    ///   Brotli reads require one complete stream and reject trailing data.
    /// - Compressed streaming writes stage a complete frame on temporary disk
    ///   before storage. Reads stream through the backend; sizes and ranges
    ///   decode the complete frame, retaining only the requested output.
    /// - Never replaces a block `kv` already holds: on `Kv.s3` each write is
    ///   conditional, so concurrent writers of one block race safely.
    #[staticmethod]
    #[pyo3(signature = (kv, prefix = None, *, compression = "identity", level = 3))]
    fn kv(
        kv: PyRef<'_, PyKv>,
        prefix: Option<&str>,
        compression: Option<&str>,
        level: i32,
    ) -> PyResult<Self> {
        let kv = kv.inner.clone();
        let store = match prefix {
            Some(prefix) => KvCas::with_prefix(kv, prefix).map_err(fail)?,
            None => KvCas::new(kv),
        };
        let compression = match compression {
            None | Some("identity") => Compression::identity(),
            Some("zstd") => Compression::zstd(level),
            Some("deflate") => Compression::deflate(level),
            Some("gzip") => Compression::gzip(level),
            Some("br") => Compression::br(level),
            Some(_) => {
                return Err(fail(
                    "compression must be 'identity', 'gzip', 'deflate', 'zstd', 'br', or None",
                ));
            }
        };
        Ok(Self {
            inner: store.with_compression(compression).into_dyn(),
            #[cfg(unix)]
            sqlite_path: None,
        })
    }

    /// Store `data` and return its raw BLAKE3 CID.
    ///
    /// Checks that the store keeps the data under that CID.
    fn put(&self, py: Python<'_>, data: PyBackedBytes) -> PyResult<PyCid> {
        let span = operation!("cas.put", CAS);
        span.bytes(data.len() as u64);
        let put = || self.store(py, Bytes::from_owner(data));
        let key = run(py, span, put, |_, _| {})?;
        Ok(PyCid { inner: key.into() })
    }

    /// Store each of `values` and return their raw BLAKE3 CIDs, in order.
    ///
    /// Checks that the store keeps each under its CID. SQLite writes the
    /// batch in one transaction. HTTP can store blocks concurrently. On
    /// error, some blocks may be stored.
    fn put_many(&self, py: Python<'_>, values: Vec<PyBackedBytes>) -> PyResult<Vec<PyCid>> {
        let values: Vec<Bytes> = values.into_iter().map(Bytes::from_owner).collect();
        let span = operation!("cas.put_many", CAS);
        if span.is_recording() {
            span.batch(values.len());
            span.bytes(values.iter().map(|value| value.len() as u64).sum());
        }
        let put = || {
            let claims: Vec<Blake3> = py.detach(|| {
                values
                    .iter()
                    .map(|value| *Fact::<Blake3>::of(value.clone()).claim())
                    .collect()
            });
            let keys = py.detach(|| self.inner.put_many(values)).map_err(raise)?;
            keys.into_iter()
                .zip(claims)
                .map(|(key, claim)| {
                    check_key(key, claim)?;
                    Ok(PyCid { inner: key.into() })
                })
                .collect()
        };
        run(py, span, put, |_, _| {})
    }

    /// Store the DRISL encoding of `value` and return its DRISL CID.
    ///
    /// `profile` is `"strict"` by default. Pass `"bdasl"` to allow BLAKE3 links.
    /// The CID is hashed with BLAKE3, so it is `Value(value).cid()`.
    #[pyo3(signature = (value, *, profile="strict"))]
    fn put_value(
        &self,
        py: Python<'_>,
        value: &Bound<'_, PyAny>,
        profile: &str,
    ) -> PyResult<PyCid> {
        let profile = clients::profile_for(profile)?;
        let value = PyValue::new(value)?;
        let data = py
            .detach(|| value.inner.encode_with_profile(profile))
            .map_err(raise)?;
        let span = operation!("cas.put_value", CAS);
        span.bytes(data.len() as u64);
        let key = run(py, span, || self.store(py, data.into()), |_, _| {})?;
        PyCid::new_cid(Multicodec::DAG_CBOR, key.hash(), key.digest())
    }

    /// Store the file at `path` and return its raw BLAKE3 CID.
    ///
    /// Checks that the store keeps the file under that CID.
    ///
    /// - Reads the file twice, to hash it and to store it, and stores only
    ///   the bytes it hashed. If they changed in between it raises
    ///   IntegrityError, and if the file got shorter OSError, storing nothing.
    /// - `Cas.kv` over `Kv.s3` streams the file; other stores read it into
    ///   memory.
    fn put_file(&self, py: Python<'_>, path: PathBuf) -> PyResult<PyCid> {
        let put = || {
            let (mut file, claim, len) = py.detach(|| hash_file(&path))?;
            let key = py
                .detach(|| self.inner.put_from(claim, &mut file, len))
                .map_err(raise)?;
            check_key(key, claim)?;
            Ok((key, len))
        };
        let span = operation!("cas.put_file", CAS);
        let (key, _) = run(py, span, put, |span, (_, len)| span.bytes(*len))?;
        Ok(PyCid { inner: key.into() })
    }

    /// Store a seekable binary file object and return its raw BLAKE3 CID.
    ///
    /// - Reads from offset zero twice, to hash and store the same source.
    ///   The caller must keep the source unchanged and exclusively owned
    ///   until this returns. This does not create a filesystem snapshot.
    /// - `max_bytes` bounds the accepted source length. If given,
    ///   `expected_length` must not exceed it and must match the source exactly.
    ///   A length violation raises ValueError before a new block is published.
    ///   Reads at most one extra byte per pass to check the end.
    /// - Calls `seek(0)` and `read(n)`, requesting at most 1 MiB at once.
    ///   `seek` must return zero; `read` must return bytes or bytearray,
    ///   at most `n` bytes. Short reads are allowed; empty bytes end the source.
    /// - Checks both complete passes, even if the store reuses a block.
    ///   Changed bytes raise IntegrityError. Reusing a block does not verify
    ///   the bytes already stored there; use a checked read when that is needed.
    /// - Never closes the source. On success its position is at EOF.
    ///   Source exceptions propagate unchanged; if storage cleanup also fails,
    ///   raises StoreError with the source exception as its `__cause__`.
    /// - The byte limit does not bound backend memory. `Cas.kv` over `Kv.s3`
    ///   streams with its configured concurrency; other stores may hold the
    ///   complete block in memory.
    #[pyo3(signature = (file, *, max_bytes, expected_length = None))]
    fn put_fileobj(
        &self,
        py: Python<'_>,
        file: Py<PyAny>,
        max_bytes: u64,
        expected_length: Option<u64>,
    ) -> PyResult<PyCid> {
        let store = self.inner.as_ref();
        let put = || streams::upload(py, store, file, max_bytes, expected_length);
        let key = run(py, operation!("cas.put_fileobj", CAS), put, |_, _| {})?;
        Ok(PyCid { inner: key.into() })
    }

    /// Store a block identified by `cid` from `chunks` and return its raw BLAKE3 CID.
    ///
    /// For bytes that arrive in pieces, such as a request body, without
    /// holding them all at once.
    ///
    /// - `cid` must be a BLAKE3 CID of any codec; another hash raises
    ///   ValueError.
    /// - Reads and checks every byte, even if the block already exists, so
    ///   success shows the caller had the bytes, not only the CID.
    /// - `chunks` yields bytes or bytearray. Its bytes must match `length` and
    ///   `cid`, and the iterable must end there.
    /// - A hash mismatch raises IntegrityError; too few or too many bytes
    ///   raises ValueError; a source exception propagates unchanged. These
    ///   failures publish no new block.
    ///   If cleanup also fails, raises StoreError with the source exception
    ///   as its `__cause__` and the cleanup failure in its message.
    /// - `Cas.kv` over `Kv.s3` streams the bytes up in parts, holding about as
    ///   many parts as upload at once; other stores hold them in memory.
    fn put_from(
        &self,
        py: Python<'_>,
        cid: PyRef<'_, PyCid>,
        chunks: &Bound<'_, PyAny>,
        length: u64,
    ) -> PyResult<PyCid> {
        let claim = cid.blake3()?;
        let put = || {
            let mut reader = Chunks {
                iter: chunks.try_iter()?.unbind(),
                chunk: None,
                offset: 0,
                left: length,
                error: None,
            };
            // No read asks past the last byte, so check that nothing follows it here.
            if length == 0 {
                reader.end()?;
            }
            let result = py.detach(|| self.inner.put_from(claim, &mut reader, length));
            if let Some(source) = reader.error.take() {
                return match result {
                    Err(error @ covalence_cas_trait::Error::Backend { .. }) => {
                        let error = raise(error);
                        error.set_cause(py, Some(source));
                        Err(error)
                    }
                    _ => Err(source),
                };
            }
            let key = result.map_err(raise)?;
            check_key(key, claim)?;
            Ok(key)
        };
        let span = operation!("cas.put_from", CAS);
        span.bytes(length);
        let key = run(py, span, put, |_, _| {})?;
        Ok(PyCid { inner: key.into() })
    }

    /// Remove the bytes of blocks from this store for good, whoever stored them.
    ///
    /// For data that must not be kept, such as a record its owner deleted.
    ///
    /// - A block is stored once however many objects link to it, under every
    ///   codec, so erasing it takes it from all of them. Check first that
    ///   nothing live links to it.
    /// - `cids` must be BLAKE3 CIDs; another hash raises ValueError.
    /// - Success means the store no longer holds the bytes. Missing blocks are
    ///   not an error, so a call that failed partway can be repeated.
    /// - `Cas.memory`, `Cas.sqlite` and `Cas.kv` over `Kv.memory` or `Kv.s3`
    ///   support it. Other stores raise UnsupportedError.
    /// - SQLite rewrites its whole file in each call. Erase many blocks at once.
    /// - On S3 this deletes every version of each object and its delete
    ///   markers. It needs the permissions `s3:ListBucketVersions` and
    ///   `s3:DeleteObjectVersion`.
    /// - It reaches this store only, not caches, replicas, backups or readers
    ///   that already have the bytes. A concurrent writer can store them again.
    fn erase(&self, py: Python<'_>, cids: Vec<PyRef<'_, PyCid>>) -> PyResult<()> {
        let keys: Vec<_> = cids
            .iter()
            .map(|cid| cid.blake3())
            .collect::<PyResult<_>>()?;
        let span = operation!("cas.erase", CAS);
        span.batch(keys.len());
        let erase = || py.detach(|| self.inner.erase(&keys)).map_err(raise);
        run(py, span, erase, |_, _| {})
    }

    /// Write the bytes under `cid` to the file at `path` and return their length.
    ///
    /// Returns None if missing.
    ///
    /// - Checks the bytes against `cid` in a temporary file beside `path`,
    ///   which replaces `path` only once the check passes. A missing CID or a
    ///   failure leaves `path` as it was.
    /// - `Cas.kv` over `Kv.s3` streams the bytes; other stores hold them in
    ///   memory.
    fn get_file(
        &self,
        py: Python<'_>,
        cid: PyRef<'_, PyCid>,
        path: PathBuf,
    ) -> PyResult<Option<u64>> {
        let cid = cid.key()?;
        let get = || {
            let (mut temp, permissions) = py.detach(|| temp_beside(&path))?;
            let len = py
                .detach(|| self.inner.get_to(&cid, temp.as_file_mut()))
                .map_err(raise)?;
            if len.is_some() {
                py.detach(|| {
                    temp.as_file().set_permissions(permissions)?;
                    temp.persist(&path).map_err(|error| error.error)
                })?;
            }
            Ok(len)
        };
        run(py, operation!("cas.get_file", CAS), get, size)
    }

    /// Write a block to a binary file object, checking its CID and byte limits.
    ///
    /// Returns the written length, or None if missing.
    ///
    /// - `max_bytes` bounds bytes accepted by `writer.write`. If given,
    ///   `expected_length` must not exceed it and must match the block exactly.
    ///   A length violation raises ValueError.
    /// - Calls `write(bytes)` with at most 1 MiB at once. It must return an
    ///   integer from one to the offered length. Short writes are allowed.
    ///   Never seeks, flushes or closes the writer.
    /// - A successful return checks all bytes against `cid`. On failure the
    ///   writer may contain a partial or unchecked block; use private staging
    ///   and publish it only after success. Writer exceptions propagate unchanged.
    ///   If backend cleanup also fails, raises StoreError with the writer
    ///   exception as its `__cause__`.
    /// - The byte limit bounds output, not backend memory. `Cas.kv` over
    ///   `Kv.s3` streams with its configured concurrency; other stores may
    ///   fetch the complete block before writing any bytes.
    #[pyo3(signature = (cid, writer, *, max_bytes, expected_length = None))]
    fn get_to(
        &self,
        py: Python<'_>,
        cid: PyRef<'_, PyCid>,
        writer: Py<PyAny>,
        max_bytes: u64,
        expected_length: Option<u64>,
    ) -> PyResult<Option<u64>> {
        let cid = cid.key()?;
        let store = self.inner.as_ref();
        let get = || streams::download(py, store, &cid, writer, max_bytes, expected_length);
        run(py, operation!("cas.get_to", CAS), get, size)
    }

    /// The bytes under `cid`, checked against it, or None if missing.
    fn get<'py>(
        &self,
        py: Python<'py>,
        cid: PyRef<'_, PyCid>,
    ) -> PyResult<Option<Bound<'py, PyBytes>>> {
        let cid = cid.key()?;
        let get = || py.detach(|| self.inner.get_fact(&cid)).map_err(raise);
        let fact = run(py, operation!("cas.get", CAS), get, fact_size)?;
        Ok(fact.map(|fact| PyBytes::new(py, fact.bytes())))
    }

    /// Read verified blocks in order, returning None for missing entries.
    ///
    /// Each occurrence counts against `max_bytes`. Exceeding the total raises
    /// OverflowError. A failed read returns no partial batch. HTTP charges the
    /// declared length or each streamed chunk before buffering it. Other stores
    /// can read a whole block before checking the limit.
    #[pyo3(signature = (cids, *, max_bytes))]
    fn get_many<'py>(
        &self,
        py: Python<'py>,
        cids: Vec<PyRef<'_, PyCid>>,
        #[pyo3(from_py_with = count)] max_bytes: u64,
    ) -> PyResult<Vec<Option<Bound<'py, PyBytes>>>> {
        let span = || operation!("cas.get_many", CAS);
        clients::get_many(py, span, cids, None, |keys| {
            self.inner.get_facts(keys, max_bytes)
        })
    }

    /// Whether the store holds bytes for `cid`, without checking their integrity.
    ///
    /// - SQLite stores check their indexes, without reading the bytes.
    /// - `Cas.kv` asks its `Kv` whether the key exists (a HEAD on S3).
    /// - `Cas.memory` looks the bytes up in memory.
    fn has(&self, py: Python<'_>, cid: PyRef<'_, PyCid>) -> PyResult<bool> {
        let cid = cid.key()?;
        let has = || py.detach(|| self.inner.has(&cid)).map_err(raise);
        run(py, operation!("cas.has", CAS), has, |span, hit| {
            span.hit(*hit)
        })
    }

    /// Those of `cids` the store lacks, in order, as `has` finds them.
    fn missing(&self, py: Python<'_>, cids: Vec<PyRef<'_, PyCid>>) -> PyResult<Vec<PyCid>> {
        let keys = cids
            .iter()
            .map(|cid| cid.key())
            .collect::<PyResult<Vec<_>>>()?;
        let span = operation!("cas.missing", CAS);
        span.batch(keys.len());
        let missing = || py.detach(|| self.inner.missing(&keys)).map_err(raise);
        let missing = run(py, span, missing, |_, _| {})?;
        Ok(missing
            .into_iter()
            .map(|key| PyCid { inner: key.into() })
            .collect())
    }

    /// The size in bytes of the value under `cid`, as the store vouches for it.
    ///
    /// None if missing. No store checks sizes yet.
    fn size(&self, py: Python<'_>, cid: PyRef<'_, PyCid>) -> PyResult<Option<u64>> {
        let cid = cid.key()?;
        let get = || py.detach(|| self.inner.size(&cid)).map_err(raise);
        run(py, operation!("cas.size", CAS), get, size)
    }

    /// The unchecked size in bytes of the value under `cid`, or None if missing.
    fn size_unchecked(&self, py: Python<'_>, cid: PyRef<'_, PyCid>) -> PyResult<Option<u64>> {
        let cid = cid.key()?;
        let get = || py.detach(|| self.inner.size_unchecked(&cid)).map_err(raise);
        run(py, operation!("cas.size_unchecked", CAS), get, size)
    }

    /// Up to `length` bytes from `start`, as the store vouches for them.
    ///
    /// None if missing. `Cas.http` verifies the whole block before slicing.
    ///
    /// >>> from covalence import Cas
    /// >>> cas = Cas.memory()
    /// >>> cid = cas.put(b'hello')
    /// >>> cas.size(cid)
    /// 5
    /// >>> cas.get_range(cid, 1, 3)
    /// b'ell'
    /// >>> cas.get_range(cid, 4, 10)
    /// b'o'
    /// >>> cas.get_range(cid, 5, 1)
    /// b''
    fn get_range<'py>(
        &self,
        py: Python<'py>,
        cid: PyRef<'_, PyCid>,
        start: u64,
        length: u64,
    ) -> PyResult<Option<Bound<'py, PyBytes>>> {
        let cid = cid.key()?;
        let get = || {
            py.detach(|| self.inner.get_range(&cid, start, length))
                .map_err(raise)
        };
        let data = run(py, operation!("cas.get_range", CAS), get, |span, data| {
            span.block(data.as_ref().map(|data| data.len() as u64))
        })?;
        Ok(data.map(|data| PyBytes::new(py, &data)))
    }

    /// Up to `length` bytes from `start`, unchecked, or None if missing.
    fn get_range_unchecked<'py>(
        &self,
        py: Python<'py>,
        cid: PyRef<'_, PyCid>,
        start: u64,
        length: u64,
    ) -> PyResult<Option<Bound<'py, PyBytes>>> {
        let cid = cid.key()?;
        let get = || {
            py.detach(|| self.inner.get_range_unchecked(&cid, start, length))
                .map_err(raise)
        };
        let data = run(
            py,
            operation!("cas.get_range_unchecked", CAS),
            get,
            |span, data| span.block(data.as_ref().map(|data| data.len() as u64)),
        )?;
        Ok(data.map(|data| PyBytes::new(py, &data)))
    }

    /// The bytes under `cid` as a checked `BlobFact` for `cid`, or None if missing.
    fn get_fact(&self, py: Python<'_>, cid: PyRef<'_, PyCid>) -> PyResult<Option<Py<PyBlobFact>>> {
        let cid = cid.key()?;
        let get = || py.detach(|| self.inner.get_fact(&cid)).map_err(raise);
        let fact = run(py, operation!("cas.get_fact", CAS), get, fact_size)?;
        fact.map(|fact| PyBlobFact::new(py, fact)).transpose()
    }

    /// What the store says about itself, for debugging: None or a dict.
    fn info(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        to_native(py, &py.detach(|| self.inner.info()).map_err(raise)?)
    }

    /// Whatever the store counts, for debugging: None or a dict.
    fn stats(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        to_native(py, &py.detach(|| self.inner.stats()).map_err(raise)?)
    }

    fn __repr__(&self, py: Python<'_>) -> PyResult<String> {
        Ok(format!("Cas({})", self.info(py)?.bind(py).repr()?))
    }
}

impl PyCas {
    /// Store `data`, checking that the store keeps it under its BLAKE3 hash.
    fn store(&self, py: Python<'_>, data: Bytes) -> PyResult<Cid> {
        let claim = py.detach(|| *Fact::<Blake3>::of(data.clone()).claim());
        let key = py.detach(|| self.inner.put(data)).map_err(raise)?;
        check_key(key, claim)?;
        Ok(key)
    }
}

/// The provider name of [`PyCas`] in its spans.
const CAS: &str = "cas";

/// Record a read that returned only a size.
fn size(span: &Operation, size: &Option<u64>) {
    span.block(*size);
}

/// Record a read of a whole checked block.
fn fact_size(span: &Operation, fact: &Option<Fact>) {
    span.block(fact.as_ref().map(|fact| fact.bytes().len() as u64));
}

/// The bytes of a Python iterable of chunks, read as exactly `left` more
/// bytes. The read handing over the last of them first checks that the
/// iterable ends there, so a store reading it never sees a last byte that
/// more bytes follow. On failure it keeps the Python exception in `error`.
struct Chunks {
    iter: Py<PyIterator>,
    chunk: Option<PyBackedBytes>,
    offset: usize,
    left: u64,
    error: Option<PyErr>,
}

impl Chunks {
    /// The next chunk, skipping empty ones, or None at the end.
    fn next(&self) -> PyResult<Option<PyBackedBytes>> {
        Python::attach(|py| {
            let iter = self.iter.bind(py);
            for item in iter.clone() {
                let chunk: PyBackedBytes = item?.extract()?;
                if !chunk.is_empty() {
                    return Ok(Some(chunk));
                }
            }
            Ok(None)
        })
    }

    /// ValueError unless the iterable has no more bytes.
    fn end(&self) -> PyResult<()> {
        match self.next()? {
            None => Ok(()),
            Some(_) => Err(PyValueError::new_err("chunks hold more bytes than length")),
        }
    }

    /// The next chunk, counted against `left`: ValueError if the iterable
    /// ends early or holds too many bytes.
    fn take(&mut self) -> PyResult<PyBackedBytes> {
        let Some(chunk) = self.next()? else {
            return Err(PyValueError::new_err("chunks hold fewer bytes than length"));
        };
        self.left = self
            .left
            .checked_sub(chunk.len() as u64)
            .ok_or_else(|| PyValueError::new_err("chunks hold more bytes than length"))?;
        if self.left == 0 {
            self.end()?;
        }
        Ok(chunk)
    }
}

impl io::Read for Chunks {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let chunk = match self.chunk.take() {
            Some(chunk) if self.offset < chunk.len() => chunk,
            _ if self.left == 0 => return Ok(0),
            _ => {
                self.offset = 0;
                self.take().map_err(|error| {
                    let message = error.to_string();
                    self.error = Some(error);
                    io::Error::other(message)
                })?
            }
        };
        let read = buf.len().min(chunk.len() - self.offset);
        buf[..read].copy_from_slice(&chunk[self.offset..self.offset + read]);
        self.offset += read;
        self.chunk = Some(chunk);
        Ok(read)
    }
}

/// `IntegrityError` unless the store kept the data under `claim`.
fn check_key(key: Cid, claim: Blake3) -> PyResult<()> {
    if key.same_multihash(&claim.into()) {
        return Ok(());
    }
    let message = format!("the store kept the data under {key}, not {claim}");
    Err(raise_as(Class::Integrity, message))
}

/// The file at `path`, rewound after hashing it, its raw BLAKE3 CID and its
/// length.
fn hash_file(path: &Path) -> io::Result<(File, Blake3, u64)> {
    let mut file = File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    let len = io::copy(&mut BufReader::with_capacity(1 << 20, &file), &mut hasher)?;
    file.rewind()?;
    let digest = hasher.finalize();
    let cid = Blake3::new(Format::BLAKE3, digest.as_bytes()).expect("a BLAKE3 digest");
    Ok((file, cid, len))
}

/// A temporary file in the directory of `path` that only its owner can read,
/// and the permissions to give it before it replaces `path`: those of the
/// file at `path` if there is one, else those the umask gives a new file.
fn temp_beside(path: &Path) -> io::Result<(tempfile::NamedTempFile, Permissions)> {
    let dir = match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    let permissions = match std::fs::metadata(path) {
        Ok(existing) => existing.permissions(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => new_file_permissions(dir)?,
        Err(error) => return Err(error),
    };
    let temp = tempfile::Builder::new()
        .prefix(".covalence-")
        .tempfile_in(dir)?;
    Ok((temp, permissions))
}

/// The permissions the umask gives a new file in `dir`, read from an empty
/// probe file that is removed at once.
fn new_file_permissions(dir: &Path) -> io::Result<Permissions> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(".covalence-");
    #[cfg(unix)]
    builder.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o666));
    Ok(builder
        .tempfile_in(dir)?
        .as_file()
        .metadata()?
        .permissions())
}

#[pymodule]
#[pyo3(crate = "covalence_lib_python::pyo3", gil_used = true)]
fn _native(m: &Bound<'_, PyModule>) -> PyResult<()> {
    lean_graph::register(m)?;
    lean::register(m)?;
    // maturin writes the Cargo version in its PEP 440 form, parsed with
    // pep440_rs (0.1.0-dev.2 is 0.1.0.dev2), so match the installed metadata.
    let version: pep440_rs::Version = env!("CARGO_PKG_VERSION").parse().map_err(fail)?;
    m.add("__version__", version.to_string())?;
    m.add_class::<archive::ArchiveCodec>()?;
    m.add_class::<PyCodec>()?;
    m.add_class::<PyHash>()?;
    m.add_class::<PyCid>()?;
    m.add_class::<PyValue>()?;
    checker::add(m)?;
    events::add(m)?;
    cache::register(m)?;
    clients::register(m)?;
    exchange::register(m)?;
    files::register(m)?;
    m.add_class::<PyKv>()?;
    m.add_class::<PyCas>()?;
    m.add_class::<maps::PyProllyMap>()?;
    m.add_class::<directory::PyTree>()?;
    m.add_class::<vfs::PyVfs>()?;
    m.add_class::<vfs::PyTreeSnapshot>()?;
    #[cfg(unix)]
    tree::register(m)?;
    #[cfg(unix)]
    snapshot::register(m)?;
    m.add_class::<PyBlob>()?;
    m.add_class::<PyBlobFact>()?;
    sqlite::add(m)?;
    refs::add(m)?;
    #[cfg(unix)]
    oci::add(m)?;
    repo::add(m)?;
    sandbox::add(m)?;
    tasks::add(m)?;
    telemetry::add(m)?;
    config::add(m)?;
    digest::add(m)?;
    history::add(m)?;
    errors::add(m)
}

#[cfg(test)]
mod tests {
    use covalence_cas_trait::{AsyncGet, AsyncPut, CasFuture, Error as CasError, Get, Put, ready};

    use super::*;

    /// A store that keeps everything under the CID of no bytes.
    struct Rekeying;

    impl Get for Rekeying {
        fn get_unchecked(&self, _: &Cid) -> Result<Option<Bytes>, CasError> {
            Ok(None)
        }
    }

    impl AsyncGet for Rekeying {
        fn aget_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
            ready(self.get_unchecked(key))
        }
    }

    impl Put for Rekeying {
        fn put(&self, _: Bytes) -> Result<Cid, CasError> {
            Ok((*Fact::<Blake3>::of(Bytes::from_static(b"")).claim()).into())
        }
    }

    impl AsyncPut for Rekeying {
        fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
            ready(self.put(bytes))
        }
    }

    impl Cas for Rekeying {}

    /// Downloads are private from the start, whatever the file will become.
    #[cfg(unix)]
    #[test]
    fn temporary_files_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        let (temp, new) = temp_beside(&target).unwrap();
        assert_eq!(
            temp.as_file().metadata().unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(new.mode() & 0o600, 0o600);
        drop(temp);
        std::fs::write(&target, "old").unwrap();
        std::fs::set_permissions(&target, PermissionsExt::from_mode(0o640)).unwrap();
        let (temp, existing) = temp_beside(&target).unwrap();
        assert_eq!(
            temp.as_file().metadata().unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(existing.mode() & 0o777, 0o640);
        drop(temp);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    /// A blob whose `read_all` answers differently from its ranges.
    struct Overriding;

    impl Blob for Overriding {
        fn size(&self) -> Result<u64, covalence_blob_trait::Error> {
            Ok(5)
        }
        fn read_range(&self, _: u64, _: u64) -> Result<Bytes, covalence_blob_trait::Error> {
            Ok(Bytes::from_static(b"range"))
        }
        fn read_all(&self) -> Result<Bytes, covalence_blob_trait::Error> {
            Ok(Bytes::from_static(b"all"))
        }
    }

    #[test]
    fn copies_share_the_source() {
        Python::initialize();
        Python::attach(|py| {
            let source: Arc<dyn Blob> = Arc::new(Overriding);
            let blob = Bound::new(
                py,
                PyBlob {
                    inner: source.clone(),
                },
            )
            .unwrap();
            let copies = [
                PyBlob::__copy__(&blob).unwrap(),
                PyBlob::__deepcopy__(&blob, PyDict::new(py).as_any()).unwrap(),
            ];
            for copy in copies {
                let copy = copy.cast_into::<PyBlob>().unwrap();
                assert!(Arc::ptr_eq(&copy.get().inner, &source));
                assert_eq!(copy.get().read_all(py).unwrap().as_bytes(), b"all");
            }
            let fact = PyBlobFact::of(py, PyBytes::new(py, b"x").extract().unwrap()).unwrap();
            let fact = fact.bind(py);
            let source = &fact.as_super().get().inner;
            let copies = [
                PyBlobFact::__copy__(fact).unwrap(),
                PyBlobFact::__deepcopy__(fact, PyDict::new(py).as_any()).unwrap(),
            ];
            for copy in copies {
                assert!(Arc::ptr_eq(&copy.bind(py).as_super().get().inner, source));
            }
        });
    }

    #[test]
    fn read_range_rejects_more_bytes_than_asked() {
        Python::initialize();
        Python::attach(|py| {
            let blob = PyBlob {
                inner: Arc::new(Overriding),
            };
            assert_eq!(blob.read_range(py, 0, 5).unwrap().as_bytes(), b"range");
            let error = blob.read_range(py, 0, 4).unwrap_err();
            let store = errors::store_error(py).unwrap();
            assert!(error.value(py).is_instance(&store).unwrap());
        });
    }

    #[test]
    fn sha256_value_cid_reads_a_block_indexed_by_sqlite() {
        use covalence_lib_cid::Sha256;

        let store = SimpleSqliteCas::open_in_memory().unwrap();
        let value = PyValue {
            inner: Value::Link(Sha256::of(b"parent").into()),
        };
        let bytes = value
            .inner
            .encode_with_profile(DecodeProfile::Strict)
            .unwrap();
        let key = Put::<Sha256>::put(&store, bytes.clone().into()).unwrap();

        Python::initialize();
        Python::attach(|py| {
            let cas = PyCas {
                inner: store.into_dyn(),
                #[cfg(unix)]
                sqlite_path: None,
            };
            let hash = PyString::new(py, "sha256").extract().unwrap();
            let cid = value.cid(py, Some(hash)).unwrap();
            assert_eq!(cid.inner.codec(), Multicodec::DAG_CBOR);
            assert_eq!(cid.to_raw().inner, Cid64::from(key));
            let raw = Bound::new(py, cid.to_raw()).unwrap();
            assert_eq!(
                cas.get(py, raw.borrow()).unwrap().unwrap().as_bytes(),
                bytes
            );
        });
    }

    #[test]
    fn put_checks_the_key_the_store_returns() {
        Python::initialize();
        Python::attach(|py| {
            let data = |data: &[u8]| PyBytes::new(py, data).extract::<PyBackedBytes>().unwrap();
            let cas = PyCas {
                inner: Rekeying.into_dyn(),
                #[cfg(unix)]
                sqlite_path: None,
            };
            assert!(cas.put(py, data(b"")).is_ok());
            let error = cas.put(py, data(b"data")).err().unwrap();
            let integrity = errors::integrity_error(py).unwrap();
            assert!(error.value(py).is_instance(&integrity).unwrap());
        });
    }
}
