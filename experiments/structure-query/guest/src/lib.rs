//! Reference query and root-validation exports for Covalence Prolly maps.
#![deny(missing_docs)]

use std::{cell::RefCell, ops::Bound, sync::Arc};

use covalence_cas_memory::MemoryCas;
use covalence_cas_prolly::{Error as TreeError, Map};
use covalence_cas_trait::Put;
use covalence_lib_cid::{Bdasl, Cid, Format};
use covalence_lib_dasl::Value;

const MAX_REQUEST: usize = 4096;
const MAX_INPUT: usize = 4 << 20;
const MAX_BLOCKS: usize = 4096;
const MAX_OUTPUT: usize = 1 << 20;

#[repr(u32)]
enum Failure {
    InvalidRequest = 1,
    InvalidRoot = 2,
    Corrupt = 3,
    IncompleteProof = 4,
    BudgetExceeded = 5,
}

impl From<TreeError> for Failure {
    fn from(value: TreeError) -> Self {
        match value {
            TreeError::Missing { .. } => Self::IncompleteProof,
            TreeError::Cas { .. } | TreeError::Rekeyed { .. } => Self::Corrupt,
            _ => Self::InvalidRoot,
        }
    }
}

thread_local! {
    static INPUT: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    static OUTPUT: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// Resize the request buffer and return its address, or null if it is too large.
pub fn input(size: usize) -> *mut u8 {
    if size > MAX_INPUT {
        return std::ptr::null_mut();
    }
    INPUT.with_borrow_mut(|buffer| {
        buffer.resize(size, 0);
        buffer.as_mut_ptr()
    })
}

/// Return the address of the reply buffer.
pub fn output() -> *const u8 {
    OUTPUT.with_borrow(|buffer| buffer.as_ptr())
}

/// Return the length of the reply in bytes.
pub fn output_len() -> usize {
    OUTPUT.with_borrow(Vec::len)
}

fn take<'a>(input: &mut &'a [u8], n: usize) -> Result<&'a [u8], Failure> {
    input.split_off(..n).ok_or(Failure::InvalidRequest)
}

fn field<'a>(input: &mut &'a [u8]) -> Result<&'a [u8], Failure> {
    let len = take(input, 4)?.try_into().expect("four length bytes");
    take(input, u32::from_le_bytes(len) as usize)
}

fn node_cid(bytes: &[u8]) -> Result<Cid<Bdasl>, Failure> {
    Cid::<Bdasl>::from_bytes(bytes)
        .ok()
        .filter(|cid| cid.format() == Format::DRISL_BLAKE3 && cid.to_bytes() == bytes)
        .ok_or(Failure::InvalidRoot)
}

fn proof(mut input: &[u8]) -> Result<Arc<MemoryCas>, Failure> {
    let cas = Arc::new(MemoryCas::default());
    let mut count = 0;
    while !input.is_empty() {
        count += 1;
        if count > MAX_BLOCKS {
            return Err(Failure::BudgetExceeded);
        }
        let cid = node_cid(take(&mut input, 36)?).map_err(|_| Failure::Corrupt)?;
        let chunk = field(&mut input)?;
        let got: Cid = cas
            .put(chunk.to_vec().into())
            .map_err(|_| Failure::Corrupt)?;
        if !got.same_multihash(&cid.into()) {
            return Err(Failure::Corrupt);
        }
    }
    Ok(cas)
}

fn run(validate: bool) -> Result<Vec<u8>, Failure> {
    INPUT.with_borrow(|buffer| {
        let mut rest = buffer.as_slice();
        let args = field(&mut rest)?;
        if args.len() > MAX_REQUEST {
            return Err(Failure::BudgetExceeded);
        }
        let store = proof(rest)?;
        if validate {
            let root = node_cid(args)?;
            Map::open(store, root).verify()?;
            return Ok(root.to_bytes());
        }
        let request = Value::decode(args).map_err(|_| Failure::InvalidRequest)?;
        if request.encode().map_err(|_| Failure::InvalidRequest)? != args {
            return Err(Failure::InvalidRequest);
        }
        let Value::List(fields) = request else {
            return Err(Failure::InvalidRequest);
        };
        let [Value::String(op), Value::Link(root), tail @ ..] = fields.as_slice() else {
            return Err(Failure::InvalidRequest);
        };
        if root.format() != Format::DRISL_BLAKE3 {
            return Err(Failure::InvalidRoot);
        }
        let map = Map::open(store, *root);
        let mut rows = Vec::new();
        match (op.as_str(), tail) {
            ("get", [Value::Bytes(key)]) => {
                if let Some(value) = map.get(key)? {
                    rows.push(Value::List(vec![Value::Bytes(key.clone()), value]));
                }
            }
            ("range", [Value::Bytes(lo), Value::Bytes(hi)]) if lo <= hi => {
                let bounds = (Bound::Included(lo.as_ref()), Bound::Excluded(hi.as_ref()));
                for row in map.range(bounds)? {
                    let (key, value) = row?;
                    rows.push(Value::List(vec![Value::Bytes(key), value]));
                }
            }
            _ => return Err(Failure::InvalidRequest),
        }
        let answer = Value::List(rows)
            .encode()
            .map_err(|_| Failure::BudgetExceeded)?;
        if answer.len() > MAX_OUTPUT {
            return Err(Failure::BudgetExceeded);
        }
        let mut result = root.to_bytes();
        result.extend(answer);
        Ok(result)
    })
}

fn execute(validate: bool) -> u32 {
    OUTPUT.with_borrow_mut(|out| {
        out.clear();
        match run(validate) {
            Ok(result) => {
                *out = result;
                0
            }
            Err(error) => error as u32,
        }
    })
}

/// Validate the supplied root and return a numeric status.
pub fn valid() -> u32 {
    execute(true)
}

/// Run a query against the supplied proof and return a numeric status.
pub fn query() -> u32 {
    execute(false)
}
