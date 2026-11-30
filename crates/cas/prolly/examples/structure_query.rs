//! Generate matched full-walk and native query samples and proof fixtures.
use std::{
    collections::BTreeMap,
    env, fs,
    ops::Bound,
    path::Path,
    sync::{Arc, Mutex},
    time::Instant,
};

use covalence_cas_memory::MemoryCas;
use covalence_cas_prolly::Map;
use covalence_cas_trait::{
    AsyncGet, AsyncPut, Cas, CasFuture, Error as CasError, Get, GetExt, Put, ready,
};
use covalence_lib_cid::{Bdasl, Cid};
use covalence_lib_dasl::Value;
use covalence_lib_data::Bytes;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
type Blocks = BTreeMap<Cid, Bytes>;

struct BlockReader {
    store: Arc<MemoryCas>,
    reads: Option<Mutex<Blocks>>,
}

impl BlockReader {
    fn recording(store: Arc<MemoryCas>) -> Arc<Self> {
        Arc::new(Self {
            store,
            reads: Some(Mutex::default()),
        })
    }
}

impl Get for BlockReader {
    fn get_unchecked(&self, key: &Cid) -> std::result::Result<Option<Bytes>, CasError> {
        let block = self.store.get_unchecked(key)?;
        if let (Some(bytes), Some(reads)) = (&block, &self.reads) {
            reads.lock().unwrap().insert(*key, bytes.clone());
        }
        Ok(block)
    }
}

impl AsyncGet for BlockReader {
    fn aget_unchecked<'a>(&'a self, key: &'a Cid) -> CasFuture<'a, Option<Bytes>> {
        ready(self.get_unchecked(key))
    }
}

impl Put for BlockReader {
    fn put(&self, bytes: Bytes) -> std::result::Result<Cid, CasError> {
        self.store.put(bytes)
    }
}

impl AsyncPut for BlockReader {
    fn aput(&self, bytes: Bytes) -> CasFuture<'_, Cid> {
        ready(self.put(bytes))
    }
}

impl Cas for BlockReader {}

struct Request {
    root: Cid<Bdasl>,
    start: Bytes,
    end: Option<Bytes>,
}

impl Request {
    fn encode(&self) -> Result<Vec<u8>> {
        let op = if self.end.is_some() { "range" } else { "get" };
        let mut fields = vec![
            Value::String(op.into()),
            Value::Link(self.root),
            Value::Bytes(self.start.clone()),
        ];
        if let Some(end) = &self.end {
            fields.push(Value::Bytes(end.clone()));
        }
        Ok(Value::List(fields).encode()?)
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > 4096 {
            return Err("request exceeds the export limit".into());
        }
        let value = Value::decode(bytes)?;
        if value.encode()? != bytes {
            return Err("noncanonical request".into());
        }
        let Value::List(fields) = value else {
            return Err("expected list".into());
        };
        match fields.as_slice() {
            [Value::String(op), Value::Link(root), Value::Bytes(key)] if op == "get" => Ok(Self {
                root: *root,
                start: key.clone(),
                end: None,
            }),
            [
                Value::String(op),
                Value::Link(root),
                Value::Bytes(start),
                Value::Bytes(end),
            ] if op == "range" && start <= end => Ok(Self {
                root: *root,
                start: start.clone(),
                end: Some(end.clone()),
            }),
            _ => Err("invalid query".into()),
        }
    }

    fn matches(&self, key: &Bytes) -> bool {
        match &self.end {
            None => key == &self.start,
            Some(end) => self.start.as_ref() <= key.as_ref() && key < end,
        }
    }
}

fn row(key: Bytes, value: Value) -> Value {
    Value::List(vec![Value::Bytes(key), value])
}

fn native(cas: Arc<dyn Cas>, wire: &[u8]) -> Result<Vec<u8>> {
    let req = Request::decode(wire)?;
    let map = Map::open(cas, req.root);
    let rows = match req.end {
        Some(end) => {
            let mut rows = Vec::new();
            for pair in map.range((Bound::Included(&req.start[..]), Bound::Excluded(&end[..])))? {
                let (key, value) = pair?;
                rows.push(row(key, value));
            }
            rows
        }
        None => map
            .get(&req.start)?
            .map(|value| row(req.start, value))
            .into_iter()
            .collect(),
    };
    let answer = Value::List(rows).encode()?;
    if answer.len() > 1 << 20 {
        return Err("answer exceeds the export limit".into());
    }
    Ok(answer)
}

// Walk the actual node graph without using Map's search, range, or pruning code.
// The fixture was built locally with Map::build. Follow every child in wire order.
fn walk(cas: &dyn Cas, wire: &[u8]) -> Result<Vec<u8>> {
    let req = Request::decode(wire)?;
    let mut stack = vec![req.root];
    let mut rows = Vec::new();
    while let Some(cid) = stack.pop() {
        let fact = cas.get_fact(&cid.into())?.ok_or("missing fixture block")?;
        let Value::Map(mut node) = Value::from_fact(&fact)? else {
            return Err("expected map node".into());
        };
        match node.get("$type") {
            Some(Value::String(kind)) if kind == "vc.cov.prolly.branch" => {
                let Some(Value::List(children)) = node.remove("children") else {
                    return Err("expected branch children".into());
                };
                for child in children.into_iter().rev() {
                    let Value::List(fields) = child else {
                        return Err("expected child".into());
                    };
                    let [_, _, Value::Link(cid)] = fields.as_slice() else {
                        return Err("expected child link".into());
                    };
                    stack.push(*cid);
                }
            }
            Some(Value::String(kind)) if kind == "vc.cov.prolly.leaf" => {
                let Some(Value::List(entries)) = node.remove("entries") else {
                    return Err("expected leaf entries".into());
                };
                for entry in entries {
                    let Value::List(pair) = &entry else {
                        return Err("expected pair".into());
                    };
                    let [Value::Bytes(key), _] = pair.as_slice() else {
                        return Err("expected entry key".into());
                    };
                    if req.matches(key) {
                        rows.push(entry);
                    }
                }
            }
            _ => return Err("unknown node type".into()),
        }
    }
    Ok(Value::List(rows).encode()?)
}

fn key(i: u32) -> Bytes {
    i.to_be_bytes().to_vec().into()
}

fn entries() -> impl Iterator<Item = (Bytes, Value)> {
    // Include a present null value so an absent answer has to be distinguishable.
    (0..1024).map(|i| {
        (
            key(2 * i),
            if i == 0 {
                Value::Null
            } else {
                Value::Integer(i.into())
            },
        )
    })
}

fn cid_hex(cid: &Cid) -> String {
    cid.to_bytes().iter().map(|b| format!("{b:02x}")).collect()
}

// Serve one local request from CID-named block files. Admit the supplied root
// before opening a cold Map over the recorder so validation reads stay separate.
fn serve(request: &Path, blocks: &Path, out: &Path) -> Result<()> {
    let wire = fs::read(request)?;
    let req = Request::decode(&wire)?;
    let store = Arc::new(MemoryCas::default());
    for entry in fs::read_dir(blocks)? {
        let entry = entry?;
        let bytes = fs::read(entry.path())?;
        let cid = Cid::<Bdasl>::of(
            covalence_lib_cid::Codec::Drisl,
            covalence_lib_cid::HashFn::Blake3,
            &bytes,
        );
        if entry.file_name().to_str() != Some(&cid_hex(&cid.into())) {
            return Err("block differs from its file name".into());
        }
        let _: Cid = store.put(bytes.into())?;
    }
    Map::open(store.clone(), req.root).verify()?;
    let recorder = BlockReader::recording(store);
    let answer = native(recorder.clone(), &wire)?;
    fs::create_dir(out)?;
    let proof = out.join("proof");
    fs::create_dir(&proof)?;
    for (cid, bytes) in &*recorder.reads.as_ref().unwrap().lock().unwrap() {
        fs::write(proof.join(cid_hex(cid)), bytes)?;
    }
    fs::write(out.join("answer"), answer)?;
    Ok(())
}

fn sample(out: &Path, samples: usize) -> Result<()> {
    let store = Arc::new(MemoryCas::default());
    let root = Map::build(store.clone(), entries())?.root();
    fs::create_dir(out.join("blocks"))?;
    fs::create_dir(out.join("requests"))?;
    fs::write(out.join("root"), root.to_bytes())?;
    let cases = [
        ("get-first-null", key(0), None),
        ("get-middle", key(1024), None),
        ("get-last", key(2046), None),
        ("absent-before", Bytes::new(), None),
        ("absent-between", key(1025), None),
        ("absent-after", key(2047), None),
        ("range-cross-leaves", key(511), Some(key(1493))),
        ("range-empty", key(1024), Some(key(1024))),
        ("range-gap", key(1025), Some(key(1026))),
        ("range-last", key(2045), Some(key(2048))),
    ];
    // Serve only raw bytes to this client; the Cas default get_fact rehashes
    // each block. Map::open gives each call a fresh decoded-node cache.
    let client = Arc::new(BlockReader {
        store: store.clone(),
        reads: None,
    });
    for (case, start, end) in cases {
        let req = Request { root, start, end };
        let wire = req.encode()?;
        let expected = Value::List(
            entries()
                .filter(|(k, _)| req.matches(k))
                .map(|(k, v)| row(k, v))
                .collect(),
        )
        .encode()?;
        let dir = out.join("requests").join(case);
        fs::create_dir(&dir)?;
        fs::write(dir.join("request"), &wire)?;
        fs::write(dir.join("expected"), &expected)?;
        let proof_recorder = BlockReader::recording(store.clone());
        let walk_recorder = BlockReader::recording(store.clone());
        assert_eq!(native(proof_recorder.clone(), &wire)?, expected);
        assert_eq!(walk(&*walk_recorder, &wire)?, expected);
        {
            let proof = proof_recorder.reads.as_ref().unwrap().lock().unwrap();
            let all = walk_recorder.reads.as_ref().unwrap().lock().unwrap();
            assert!(
                proof.len() < all.len(),
                "expected a proper subset of the store"
            );
            let mut cids = Vec::new();
            for (cid, block) in &*all {
                let name = cid_hex(cid);
                let file = out.join("blocks").join(&name);
                if !file.exists() {
                    fs::write(file, block)?;
                }
                if proof.contains_key(cid) {
                    cids.push(name);
                }
            }
            fs::write(dir.join("proof"), cids.join("\n"))?;
        }

        // Each clock covers one mode and one request, including DRISL decode/encode.
        // The recorder, output files, correctness checks, and fixture setup are outside.
        let mut timings = String::from("iteration,mode,duration_ns\n");
        for i in 0..samples {
            let mut modes = ["full_walk", "block_walk", "vouched"];
            modes.rotate_left(i % 3);
            for mode in modes {
                let before = Instant::now();
                let answer = match mode {
                    "full_walk" => walk(&*store, &wire)?,
                    "block_walk" => native(client.clone(), &wire)?,
                    _ => native(store.clone(), &wire)?,
                };
                let elapsed = before.elapsed().as_nanos();
                assert_eq!(answer, expected);
                timings.push_str(&format!("{i},{mode},{elapsed}\n"));
            }
        }
        fs::write(dir.join("timings.csv"), timings)?;
    }
    Ok(())
}

fn main() -> Result<()> {
    let args: Vec<_> = env::args().skip(1).collect();
    match args.as_slice() {
        [mode, request, blocks, out] if mode == "serve" => {
            serve(Path::new(request), Path::new(blocks), Path::new(out))
        }
        [out, count] => {
            let trials = count.parse()?;
            if trials == 0 {
                return Err("expected at least one trial".into());
            }
            sample(Path::new(out), trials)
        }
        _ => Err("expected OUTPUT TRIALS, or serve REQUEST BLOCKS NEW_OUTPUT".into()),
    }
}
