# SQLite append-log experiment

Build on Unix with `cargo build --locked --release -p covalence-experiments-sqlite-append-log`.
The driver compares a retained append log with a SQLite WAL control on raw BLAKE3 blocks. The control uses a dedicated single-writer block table and a small read pool.

`segment-full` retains the append log. One writer accepts a bounded queue of 256 requests, coalesced into groups of up to 128 blocks and 4 MiB of payload. Submission blocks when the queue is full. An individual batch is never split. The writer appends a 4 KiB-aligned frame with a length, its complement, and the previous frame's checksum in the header. Each record carries its length and digest; the footer checksums the whole frame before the footer. The writer syncs the data first, writes and syncs a new commit file containing the committed length and last frame checksum, then atomically replaces that file and syncs the directory. Only then does it insert all new locations into the derived index under one lock and acknowledge requests. Rebuilding verifies the committed chain and each block. Checked reads use positioned I/O and check the requested digest again.

Use a new file in a private, trusted directory on a local filesystem. The data file and its `.append-commit` sibling are a pair; `.append-commit.tmp` is reserved for staging. Do not alias the data path or replace or write these files behind a live handle. Processes cooperate through an exclusive lock on the data file. This format does not open nonempty logs from the previous experiment; start with a fresh path.

- Recovery refuses invalid or missing committed bytes without truncating the log. After validating the entire committed prefix, it may remove at most one incomplete append: bytes beyond the commit boundary, even if the uncommitted frame was fully written.
- A data write or sync error leaves the old commit file in place. The writer attempts to truncate the uncommitted bytes once, does not retry the failed sync, and refuses further puts until reopen. The failed group stays absent even if truncation failed; already indexed blocks remain readable.
- If the directory sync fails after replacing the commit file, the writer reports an unknown commit outcome and refuses further puts. Reopen validates the boundary that survived. This is distinct from a failed data sync, which cannot reach the commit-file replacement.

This is not a device power-loss qualification or a stable file format. The index grows in memory and rebuild scans the committed log; there is no pruning or segment rotation.

`sqlite-full` uses a WAL sync on each commit and normal automatic checkpoints; `sqlite-full-retain` disables the automatic checkpoints during writes. `sqlite-normal` keeps the default `NORMAL` sync level, which is not a durable per-commit ACK. The driver records SQLite commit wall time (not only the sync syscall), retained log bytes before an explicit truncating checkpoint, and the checkpoint wall time. The segment sync metric counts only the data-file `sync_all` once per group; put latency also includes the commit-file and directory syncs. Retained segment bytes count only the log, not the small commit file. Neither footprint is write amplification at the block device.

Use the same verified read workload and commit policy on both backends when comparing performance. The experiment's tests check torn-tail recovery, corruption refusal and all-or-none batch visibility.
