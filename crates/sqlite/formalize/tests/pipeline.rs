use std::{
    io::{BufRead, BufReader, Write},
    net::{TcpListener, TcpStream},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

use covalence_cas_memory::MemoryCas;
use covalence_cas_object_index::{ObjectId, ObjectIndex, assembly::AssemblyClaim};
use covalence_cas_prolly::Map;
use covalence_cas_trait::{Cas, Get, GetExt};
use covalence_lib_cid::{Cid, Format, O256};
use covalence_lib_dasl::Value;
use covalence_lib_object::object::{self, write};
use covalence_sqlite_cas::{Database, Options, fetch::Exact, verify::Verification};
use covalence_sqlite_formalize::{
    FormalizePipeline,
    c3_http::{C3HttpRangeCas, MAX_IDENTITY_BLOCK_BYTES},
};
use covalence_wasm_analyzer::{
    BlockId, MemoIndex, PoolConfig, WasmRuntime,
    wit::{RangeVerifiedBlobSource, WitCasBlobHandle},
};
use data_encoding::BASE32_NOPAD;

fn elf(marker: u8, relocatable: bool) -> Vec<u8> {
    let mut elf = write::Object::new(
        object::BinaryFormat::Elf,
        object::Architecture::X86_64,
        object::Endianness::Little,
    );
    let text = elf.section_id(write::StandardSection::Text);
    let n = 128;
    let callee_at = n * 8;
    for index in 0..n {
        let operand = if relocatable {
            0
        } else {
            callee_at - (index * 8 + 5)
        };
        let mut code = [0xe8, 0, 0, 0, 0, marker, 0x90, 0xc3];
        code[1..5].copy_from_slice(&(operand as i32).to_le_bytes());
        elf.append_section_data(text, &code, 1);
        symbol(&mut elf, text, &format!("caller_{index:03}"), index * 8, 8);
    }
    elf.append_section_data(text, &[0xc3], 1);
    let callee = symbol(&mut elf, text, "callee", callee_at, 1);
    symbol(&mut elf, text, "empty_extent", callee_at + 1, 0);
    if relocatable {
        for index in 0..n {
            elf.add_relocation(
                text,
                write::Relocation {
                    offset: index * 8 + 1,
                    symbol: callee,
                    addend: -4,
                    flags: object::RelocationFlags::Elf {
                        r_type: object::elf::R_X86_64_PLT32,
                    },
                },
            )
            .unwrap();
        }
    }
    let mut bytes = elf.write().unwrap();
    if !relocatable {
        // The reader only needs the linked ELF header and sections. The
        // fixture has no loadable program headers and is never executed.
        bytes[16..18].copy_from_slice(&object::elf::ET_EXEC.0.to_le_bytes());
    }
    bytes
}

fn symbol(
    elf: &mut write::Object<'_>,
    section: write::SectionId,
    name: &str,
    value: u64,
    size: u64,
) -> write::SymbolId {
    elf.add_symbol(write::Symbol {
        name: name.as_bytes().to_vec(),
        value,
        size,
        kind: object::SymbolKind::Text,
        scope: object::SymbolScope::Linkage,
        weak: false,
        section: write::SymbolSection::Section(section),
        flags: object::SymbolFlags::None,
    })
}

fn put(cas: &dyn Cas, bytes: Vec<u8>) -> BlockId {
    cas.put(bytes.into()).unwrap().try_into().unwrap()
}

struct Server {
    base: String,
    tamper: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Server {
    fn start(cas: Arc<dyn Cas>) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let tamper = Arc::new(AtomicBool::new(false));
        let flag = tamper.clone();
        let worker = thread::spawn(move || {
            for socket in listener.incoming() {
                if !serve(socket.unwrap(), &*cas, flag.load(Ordering::Relaxed)) {
                    break;
                }
            }
        });
        Self {
            base: format!("http://{addr}"),
            tamper,
            worker: Some(worker),
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        drop(TcpStream::connect(self.base.trim_start_matches("http://")));
        self.worker.take().unwrap().join().unwrap();
    }
}

fn serve(mut socket: TcpStream, cas: &dyn Cas, tamper: bool) -> bool {
    socket
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut reader = BufReader::new(&mut socket);
    let mut line = String::new();
    if reader.read_line(&mut line).unwrap_or(0) == 0 {
        return false;
    }
    let mut request = line.split_ascii_whitespace();
    let head = request.next() == Some("HEAD");
    let path = request.next().unwrap();
    let digest = path
        .strip_prefix("/blake3/")
        .unwrap()
        .strip_suffix("/bytes")
        .unwrap();
    assert_eq!(digest.len(), 52);
    assert_eq!(digest, digest.to_ascii_lowercase());
    let digest = BASE32_NOPAD
        .decode(digest.to_ascii_uppercase().as_bytes())
        .unwrap();
    let key = Cid::new(Format::BLAKE3, &digest).unwrap();
    let mut range = None;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
            break;
        }
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("range: bytes=") {
            let (start, end) = value.trim().split_once('-').unwrap();
            range = Some((
                start.parse::<usize>().unwrap(),
                end.parse::<usize>().unwrap(),
            ));
        }
    }
    if digest == [0; 32] {
        let _ = write!(
            socket,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            MAX_IDENTITY_BLOCK_BYTES + 1
        );
    } else if let Some(bytes) = cas.get(&key).unwrap() {
        match range {
            Some((start, end)) if end < bytes.len() && start <= end => {
                let mut chunk = bytes[start..=end].to_vec();
                if tamper {
                    chunk[0] ^= 1;
                }
                let _ = write!(
                    socket,
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                    bytes.len(),
                    chunk.len()
                );
                let _ = socket.write_all(&chunk);
            }
            Some(_) => {
                let _ = write!(
                    socket,
                    "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
            }
            None => {
                let _ = write!(
                    socket,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                    bytes.len()
                );
                if !head {
                    let _ = socket.write_all(&bytes);
                }
            }
        }
    } else {
        let _ = write!(
            socket,
            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
    }
    true
}

fn raw_value(cas: &dyn Cas, cid: BlockId) -> Value {
    Value::decode(cas.get_fact(&cid.into()).unwrap().unwrap().bytes()).unwrap()
}

#[test]
fn formalizes_two_elfs_and_verifies_sqlite_over_http() {
    let cas = MemoryCas::default().into_dyn();
    let tree = Map::build(
        cas.clone(),
        [
            ("linked".into(), Value::Link(put(&*cas, elf(0x90, false)))),
            ("reloc.o".into(), Value::Link(put(&*cas, elf(0x90, true)))),
        ],
    )
    .unwrap();
    let new_pipeline = || {
        FormalizePipeline::new(
            cas.clone(),
            Arc::new(WasmRuntime::pooled(PoolConfig::default(), Arc::default()).unwrap()),
            Arc::new(MemoIndex::new(cas.clone()).unwrap()),
        )
        .unwrap()
    };
    let pipeline = new_pipeline();
    let first = pipeline.formalize_tree(tree.root()).unwrap();
    assert_eq!(first.wasm_executions, 260);
    assert_eq!(first.summary_counts.functions, 260);
    assert_eq!(first.summary_counts.call_edges, 256);
    assert_eq!(first.summary_counts.refuted, 2);
    assert_eq!(
        pipeline
            .formalize_tree(tree.root())
            .unwrap()
            .wasm_executions,
        0
    );

    let independent = new_pipeline().formalize_tree(tree.root()).unwrap();
    assert_eq!(first.database_cid, independent.database_cid);
    assert_eq!(first.status, independent.status);
    assert_eq!(first.object_index_cid, independent.object_index_cid);
    assert_eq!(first.assembly_claim_cid, independent.assembly_claim_cid);

    let edited = tree
        .insert("reloc.o".into(), Value::Link(put(&*cas, elf(0x91, true))))
        .unwrap();
    assert_eq!(
        pipeline
            .formalize_tree(edited.root())
            .unwrap()
            .wasm_executions,
        130
    );
    let index = ObjectIndex::open(cas.clone(), first.object_index_cid).unwrap();
    let id = |bytes: &[u8]| ObjectId(O256::from_array(*blake3::hash(bytes).as_bytes()));
    let source = id(&tree.root().to_bytes());
    for (schema, cid) in [
        (
            covalence_wasm_analyzer::CALL_GRAPH_SCHEMA,
            first.status.call_graph,
        ),
        (
            covalence_wasm_analyzer::TASK_GRAPH_SCHEMA,
            first.status.task_graph,
        ),
    ] {
        assert_eq!(
            index.relation(source, id(schema.as_bytes())).unwrap(),
            Some(raw_value(&*cas, cid))
        );
    }
    let claim = AssemblyClaim::from_value(raw_value(&*cas, first.assembly_claim_cid)).unwrap();
    assert_eq!(claim.context_cut, tree.root());
    assert_eq!(
        claim.evidence,
        [
            first.status.call_graph,
            first.status.task_graph,
            first.chunk_manifest_cid,
            first.object_index_cid,
        ]
    );
    let Value::Map(assembly) = raw_value(&*cas, claim.assembly_root) else {
        panic!("expected assembly record");
    };
    assert_eq!(assembly.len(), 5);
    assert_eq!(
        assembly["$type"],
        Value::String("vc.cov.sqlite.assembly.v1".into())
    );
    assert_eq!(assembly["tree"], Value::Link(tree.root()));
    assert_eq!(assembly["chunks"], Value::Link(first.chunk_manifest_cid));
    assert!(matches!(&assembly["artifacts"], Value::List(artifacts) if artifacts.len() == 2));
    assert_eq!(
        assembly["database"],
        Value::List(vec![Value::Link(first.database_cid)])
    );
    for (cid, schema, source_key, source_cid, key) in [
        (
            first.status.call_graph,
            covalence_wasm_analyzer::CALL_GRAPH_SCHEMA,
            "sqlite",
            first.database_cid,
            "functions",
        ),
        (
            first.status.task_graph,
            covalence_wasm_analyzer::TASK_GRAPH_SCHEMA,
            "callgraph",
            first.status.call_graph,
            "tasks",
        ),
    ] {
        let Value::Map(fields) = raw_value(&*cas, cid) else {
            panic!("expected graph record")
        };
        assert_eq!(fields.len(), 5);
        assert_eq!(fields["$type"], Value::String(schema.into()));
        assert_eq!(fields["tree"], Value::Link(tree.root()));
        assert_eq!(fields["assembly"], Value::Link(claim.assembly_root));
        assert_eq!(fields[source_key], Value::Link(source_cid));
        let Value::Link(root) = fields[key] else {
            panic!("expected graph index")
        };
        assert_eq!(Map::open(cas.clone(), root).len().unwrap(), 260);
    }

    if let Some(directory) = std::env::var_os("COVALENCE_FORMALIZE_FIXTURE") {
        export_fixture(&*cas, &first, std::path::Path::new(&directory));
    }

    let manifest = covalence_sqlite_formalize::load_chunk_manifest(
        cas.clone(),
        first.chunk_manifest_cid,
        first.database_cid,
    )
    .unwrap();
    assert_eq!(manifest, first.chunk_manifest);
    assert!(
        covalence_sqlite_formalize::load_chunk_manifest(
            cas.clone(),
            first.chunk_manifest_cid,
            first.status.call_graph,
        )
        .is_err()
    );
    let server = Server::start(cas.clone());
    let http = Arc::new(C3HttpRangeCas::new(&server.base));
    let open = || {
        Database::open(
            http.clone(),
            &first.database_cid.into(),
            Options::new()
                .fetch(Exact)
                .verification(Verification::manifest(first.chunk_manifest.clone())),
        )
        .unwrap()
    };
    let db = open();
    let conn = db.connect().unwrap();
    assert_eq!(
        conn.query_row_with("SELECT symbol FROM functions WHERE fn_id=1", (), |row| {
            row.column::<String>(0)
        })
        .unwrap()
        .as_deref(),
        Some("caller_000")
    );
    let metrics = http.metrics();
    assert!(metrics.range_requests > 0);
    assert_eq!(metrics.full_requests, 0);
    assert!(metrics.bytes_received < first.chunk_manifest.size());
    println!(
        "point query: {} verified bytes of {} via {} HTTP 206 responses",
        metrics.bytes_received,
        first.chunk_manifest.size(),
        metrics.range_requests
    );
    for (table, expected) in [
        ("meta", 2),
        ("artifacts", 2),
        ("functions", 260),
        ("call_edges", 256),
        ("tasks", 260),
    ] {
        assert_eq!(
            conn.query_row_with(&format!("SELECT count(*) FROM {table}"), (), |row| row
                .column::<i64>(0))
                .unwrap(),
            Some(expected)
        );
    }
    assert_eq!(
        conn.query_row_with("PRAGMA integrity_check", (), |row| row.column::<String>(0))
            .unwrap()
            .as_deref(),
        Some("ok")
    );

    let source = http
        .as_ref()
        .clone()
        .with_manifest(first.database_cid, &first.chunk_manifest)
        .unwrap();
    let blob = source.open(first.database_cid).unwrap();
    assert_eq!(blob.len(), first.chunk_manifest.size());
    assert_eq!(blob.read(0, 16).unwrap().as_ref(), b"SQLite format 3\0");

    let module = put(
        &*cas,
        wat::parse_str(include_str!("../src/extent.wat")).unwrap(),
    );
    let size = first.chunk_manifest.size();
    let mut descriptor = Vec::new();
    for field in [size, 0, size, size, 0, 1] {
        descriptor.extend(field.to_le_bytes());
    }
    let database = first.database_cid.to_bytes();
    descriptor.extend((database.len() as u32).to_le_bytes());
    descriptor.extend(database);
    let descriptor = put(&*cas, descriptor);
    let runtime = WasmRuntime::pooled(PoolConfig::default(), Arc::default()).unwrap();
    let execute = || {
        runtime.execute_with_source(
            cas.clone(),
            source.clone(),
            module,
            descriptor,
            Default::default(),
        )
    };
    assert!(matches!(
        execute(),
        covalence_wasm_analyzer::ExecOutcome::Success { output_bytes, witness, .. }
            if output_bytes.as_ref() == [1] && witness.read_blobs == [first.database_cid]
    ));
    server.tamper.store(true, Ordering::Relaxed);
    assert!(matches!(
        execute(),
        covalence_wasm_analyzer::ExecOutcome::CorruptBlob { cid } if cid == first.database_cid
    ));
    assert!(matches!(
        blob.read(0, 16),
        Err(covalence_wasm_analyzer::ExecOutcome::CorruptBlob { .. })
    ));
    assert!(matches!(
        open().connect(),
        Err(covalence_sqlite_cas::Error::Corrupt { .. })
    ));

    let oversized = Cid::new(Format::BLAKE3, &[0; 32]).unwrap();
    assert!(
        http.get(&oversized)
            .unwrap_err()
            .to_string()
            .contains("32 MiB")
    );
}

fn export_fixture(
    cas: &dyn Cas,
    report: &covalence_sqlite_formalize::FormalizeReport,
    directory: &std::path::Path,
) {
    fn links(value: &Value, next: &mut Vec<BlockId>) {
        match value {
            Value::Link(cid) => next.push(*cid),
            Value::List(items) => items.iter().for_each(|value| links(value, next)),
            Value::Map(fields) => fields.values().for_each(|value| links(value, next)),
            _ => {}
        }
    }

    std::fs::create_dir_all(directory).unwrap();
    let mut next = vec![
        report.status.call_graph,
        report.status.task_graph,
        report.object_index_cid,
        report.assembly_claim_cid,
    ];
    std::fs::write(
        directory.join("roots"),
        next.iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();
    let mut seen = std::collections::HashSet::new();
    while let Some(cid) = next.pop() {
        let digest = BASE32_NOPAD.encode(cid.digest()).to_ascii_lowercase();
        if !seen.insert(cid) {
            continue;
        }
        let fact = cas.get_fact(&cid.into()).unwrap().unwrap();
        std::fs::write(directory.join(digest), fact.bytes()).unwrap();
        if cid.format() == Format::DRISL_BLAKE3 {
            links(&Value::decode(fact.bytes()).unwrap(), &mut next);
        }
    }
}
