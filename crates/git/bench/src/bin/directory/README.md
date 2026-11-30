# Directory construction benchmark

From the workspace root on Linux, run the release binary once per construction method, each in a
fresh process with an empty store. Use an existing **disk-backed** scratch
directory with 32 GiB free, not a RAM disk:

```sh
cargo build --release --locked -p covalence-git-bench --bin directory
python3 crates/git/bench/directory.py target/release/directory /path/to/scratch
```

Add `--entries 10000` for a pilot. The maximum is one million. The runner
limits each process to 4 GB of virtual address space, 32 GiB per file and
30 minutes of wall time. A limit or failed check produces a nonzero exit,
not an extrapolated result. Progress goes to standard error.

- Both methods stream the same sorted names, `file-0000000` onward. Each
  value is a filesystem entry for the same empty regular file. Only directory
  map nodes are stored, not file contents or enclosing filesystem objects.
- Bulk calls `Map::build` once. Incremental starts with `Map::empty` and calls
  `Map::insert` once per name, retaining all intermediate blocks, without GC.
- The benchmark store appends each distinct BLAKE3-addressed block to an
  uncompressed temporary file, indexing its offset and length in RAM. The
  file is removed automatically. `blocks` and `bytes` count unique stored
  nodes and encoded payload bytes (including obsolete nodes), not cumulative
  write traffic, index overhead or filesystem allocation.
- Each JSON line reports build time through the final buffer flush (not
  `fsync`), and separate check time on a newly opened map. The check compares
  `rank` and `nth` at **every** position against the fixed-width sorted name
  sequence, checks the values, length and endpoints. The runner also requires
  both canonical roots to match.
- RSS is Linux `VmHWM` in KiB, after construction and after checking. It is a
  process high-water mark, not the machine's memory usage or the file cache.
  These are local append-order measurements, not random-insert, SQLite or
  crash-durability benchmarks.
