PRAGMA page_size = 4096;
PRAGMA journal_mode = DELETE;
CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE artifacts(
    artifact_id INTEGER PRIMARY KEY, path TEXT UNIQUE NOT NULL,
    elf_cid TEXT NOT NULL, arch TEXT NOT NULL, size_bytes INTEGER NOT NULL, fn_count INTEGER NOT NULL
);
CREATE TABLE functions(
    fn_id INTEGER PRIMARY KEY, artifact_id INTEGER NOT NULL, symbol TEXT NOT NULL,
    section TEXT NOT NULL, vaddr INTEGER NOT NULL, file_offset INTEGER NOT NULL,
    size_bytes INTEGER NOT NULL, ir_cid TEXT NOT NULL, text_cid TEXT NOT NULL, text_blake3 TEXT NOT NULL
);
CREATE TABLE call_edges(
    edge_id INTEGER PRIMARY KEY, caller_fn_id INTEGER NOT NULL, callee_symbol TEXT NOT NULL,
    callee_fn_id INTEGER, call_site_offset INTEGER NOT NULL, kind TEXT NOT NULL
);
CREATE TABLE tasks(
    task_id INTEGER PRIMARY KEY, task_key TEXT UNIQUE NOT NULL, fn_id INTEGER NOT NULL,
    status TEXT NOT NULL, wasm_output_cid TEXT, wasm_witness_cid TEXT,
    smt_obligation_cid TEXT, smt_verdict_cid TEXT, fuel_consumed INTEGER NOT NULL
);
CREATE INDEX functions_symbol ON functions(symbol);
CREATE INDEX functions_artifact ON functions(artifact_id);
CREATE INDEX call_edges_caller ON call_edges(caller_fn_id);
CREATE INDEX call_edges_callee ON call_edges(callee_fn_id);
CREATE INDEX tasks_status ON tasks(status);
CREATE INDEX tasks_function ON tasks(fn_id);
