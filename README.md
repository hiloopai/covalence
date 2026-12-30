# Covalence

Shared libraries for content-addressed data, in Rust with Python and
JavaScript bindings.

- Content identifiers (CIDs) and DASL values, encoded as DRISL.
- Content-addressed stores in memory, in local SQLite or redb, and over
  key-value stores such as S3.
- Blobs: bytes read whole or by range, measured in one pass or checked
  against a CID.
- Prolly maps stored in a content-addressed store, strict Git object parsing,
  and OCI digests and manifests.

Status: pre-alpha. APIs may change without notice.

See the [changelog](CHANGELOG.md) for release notes.

## Getting started

Install [Nix](https://nixos.org/download/) with flakes enabled, then:

```sh
nix develop --no-update-lock-file
rustup toolchain install 1.98.1 --profile minimal --target wasm32-wasip2,wasm32-unknown-unknown
glu ci
```

For automatic shell activation, install [direnv](https://direnv.net/), enable
its shell hook, and run `direnv allow` in this checkout. The development shell
adds `bin/` to `PATH`; outside it, invoke `./bin/glu`.

Alternatively, use **Reopen in Container** in VS Code with Docker and the Dev
Containers extension. Initial setup installs Nix and builds the project. Open
a new terminal after setup to activate the development environment.

`flake.lock` pins the tools used locally, in the container, and in Linux CI.
Without Nix, install the Rust version in `rust-toolchain.toml` and a native
linker; ordinary `cargo build` works with `python3` on `PATH` or `PYO3_PYTHON`
set. `glu test` prepares the proof components before running `cargo test`.
The proof components require the `wasm32-wasip2` Rust target. The JavaScript
package and browser proof generator require `wasm32-unknown-unknown` and
Node.js for the JavaScript tests. The Nix shell checks that
its Rust version matches. macOS and ARM shells are defined but not yet tested
in CI.

## Commands

| Command | Purpose |
| --- | --- |
| `glu build [--release] [rust\|python\|js\|proofs...]` | Build all project artifacts, or only the named families |
| `glu test` | Run all project tests |
| `glu bench` | Run the [benchmarks](docs/benchmarking.md) and write one report |
| `glu check` | Check the changelog format, formatting and Clippy |
| `glu fmt` | Format Rust sources |
| `glu doc` | Build the Rust documentation, denying rustdoc warnings |
| `glu package` | Verify crates.io tarballs against workspace dependencies, without uploading |
| `glu ci` | Check, document, package, build, and test |
| `glu ci --plan <file> --job <job> [--shard <name>]` | Run one job of a CI plan |
| `glu cargo <arguments...>` | Run Cargo from the checkout root |

Cargo owns Rust compilation and caching. `bin/glu` compiles only the Rust
dispatcher and its dependencies on launch. `glu build` builds the Rust workspace,
the Python wheel, the JavaScript package in `target/glu/js`, and the
[proof components and bindings](crates/proof/wasm/README.md). It installs
the `wasm-bindgen` command at the version `Cargo.lock` pins under
`target/glu/tools` on first use. `glu build --release js` builds only the
JavaScript package, as its packaging workflow does for pushes to `main`
and for pull requests that change that workflow.

`glu test` and `glu ci` also test `covalence-cas-kv` with its codec features
disabled and with each codec family enabled separately, and
`covalence-blob-verify` without its Tokio feature. They run every
`crates/js/tests/*.test.mjs` file with Node.js against the built JavaScript
package. `glu ci` then builds the release package, runs the same tests against
it, and uses `npm pack --dry-run --ignore-scripts` to check that the tarball
contains exactly `package.json` and its `files` entries. `glu check`
lints `covalence-js`, and `glu doc` documents it, for `wasm32-unknown-unknown`.
`glu check` also lints `covalence-kv-object-store` with its `integration`
feature.

`glu check` (also run by `glu ci`) checks the changelog's
[Keep a Changelog 2.0.0](https://keepachangelog.com/en/2.0.0/) conventions:
release headings, dates, order, change categories and release/comparison links.
For a quick check, run `python3 -I -B tools/glu/check_changelog.py`.
The check runs offline; human review still needs to verify release coverage,
accuracy and the significance of each entry.

On a pull request to `main`, CI runs `glu ci` as parallel jobs, and only the
jobs and tests the change can affect. To see the plan for your branch, run
`python3 -I -B tools/glu/plan.py plan --base origin/main`. A change to a
package's files tests that package and every package that depends on it.
The Lake, kernel-checker, independent-client and mounted-filesystem jobs run
when the change reaches a package they build or a file their steps read.
A change to a manifest, `Cargo.lock`, the toolchain or Nix pins, CI, `glu`,
`vendor/`, or to any path the planner does not know runs everything, as do
deletions, renames, mode changes, and changes to symlinks or submodules.
Public `main` pushes and manual runs always run everything. The private
mirror syncs the same commit to the public repository and runs CI and the
wheel builds daily on `main` to refresh its pull request caches.
Lint, documentation, packaging and the build always cover the whole
workspace. Each Rust test shard builds
with `glu ci`'s workspace package selection and features, so it compiles the same test binaries, and
runs only its own. The `check` job passes only when every planned job passed.
The comments in [`tools/glu/plan.py`](tools/glu/plan.py) list the rules and
the Rust test shards.

## Tree API

On Unix, hash a directory locally or copy it to a SQLite store:

```sh
cov tree hash ./source-dir
cov tree copy ./source-dir --to sqlite:./store.db --request-id import-1
```

The commands report the capture guarantee and payload writes. An ordinary
scan is not point-in-time. `--point-in-time` refuses a host scan unless the
caller asserts `--quiescent` for the entire capture. See the
[tree API](crates/python/README.md#tree-capture-and-transfer-on-unix).

## Layout

Content addressing:

- [`crates/lib/cid`](crates/lib/cid/README.md): content identifiers.
- [`crates/lib/dasl`](crates/lib/dasl/README.md): DASL values and the DRISL codec.
- `crates/blob/trait`: the blob trait: bytes read by range.
- [`crates/blob/verify`](crates/blob/verify/README.md): measure byte streams
  or check them against an expected size and digest, in constant memory.
- [Checked ranges and streaming](docs/checked-range-streaming.md): a proposed
  design for authenticating parts of a blob.

Stores:

- [`crates/git/gix`](crates/git/gix/README.md): a native Git object-store reader.
- `crates/cas/trait`: the content-addressed storage traits.
- [`crates/cas/client`](crates/cas/client/README.md): verified block clients,
  chunked file streams and bounded walks over linked records.
- `crates/lib/cache`: a cache trait and a thread-safe, weighted LRU with
  optional expiration.
- [`crates/cas/checked`](crates/cas/checked/README.md): experimental scoped I/O,
  checked ranges and streams.
- `crates/cas/memory`: an in-memory store.
- [`crates/cas/refs`](crates/cas/refs/README.md): names for current roots, moved
  by compare-and-swap in memory, SQLite or S3.
- [`crates/cas/repo`](crates/cas/repo/README.md): repositories of records, with
  AT Protocol names, conditional writes and set digests.
- [`crates/cas/sqlite`](crates/cas/sqlite/README.md): simple and compressed SQLite
  stores, with read-only access to Fossil repositories.
- [`crates/cas/redb`](crates/cas/redb/README.md): a local persistent cache.
- `crates/cas/kv`: a content-addressed store over a key-value store.
- [`crates/cas/search`](crates/cas/search/README.md): full-text search over
  immutable segments, not yet usable. See the [design](docs/search-segments.md).
- [`crates/cas/search`](crates/cas/search/README.md): full-text search over
  immutable segments, in Rust and Python. Experimental.
- `crates/cas/prolly`: Prolly maps on a CAS. The [experimental WASM query verifier](experiments/structure-query/README.md) replays lookups and ordered ranges from proof blocks.
- [`crates/cas/fs`](crates/cas/fs/README.md): immutable filesystem trees by
  CID. Unpublished.
- [`crates/cas/vfs`](crates/cas/vfs/README.md): filesystem trees, chunked files
  and deltas between trees, on a CAS. Experimental format.
- [`crates/cas/workspace`](crates/cas/workspace/README.md): writable
  workspaces over those trees, with a local journal and snapshots.
  Experimental.
- `crates/kv/trait`: the key-value store trait.
- `crates/kv/memory`: an in-memory key-value store.
- [`crates/kv/s3`](crates/kv/s3/README.md): a key-value store on S3, using
  the shared `object_store` adapter for async I/O.
- [`crates/kv/object-store`](crates/kv/object-store/README.md): a key-value
  adapter for Apache Arrow's `object_store` backends.

Formats:

- [`crates/cas/history`](crates/cas/history/README.md): build and verify
  searchable history indexes from pinned source data.
- [`crates/cas/checker`](crates/cas/checker/README.md) defines records and a
  runner contract for checks on named CAS inputs, also available in Python.
- [`crates/cas/car`](crates/cas/car/README.md): CARv1 and CARv2 archive I/O.
- [`crates/lean`](crates/lean/README.md): Lean artifact readers, export graphs, checker adapters,
  graph analyses, Python APIs and language-to-Lean compilers.

- `crates/lib/git`: strict Git object parsing.
- `crates/git/object`: the Git object model: formats, IDs and read access by ID.
- `crates/git/pack`: Git packfiles and pack indexes, read in place.
- `crates/oci/spec`: OCI digests, descriptors, manifests and repository names.
- [`crates/oci/build`](crates/oci/build/README.md): builds each OCI recipe once,
  with BuildKit or your own builder. See the [design](docs/spec/oci-build.md).
- [`crates/cas/oci`](crates/cas/oci/README.md): exact OCI image storage and
  layered filesystem projections.

- [`crates/sqlite/cas`](crates/sqlite/cas/README.md): read-only SQLite queries over CAS blobs.

Agent infrastructure

- [`crates/lib/wasm`](crates/lib/wasm/README.md) runs import-free WebAssembly modules with per-call budgets.
- [`crates/lib/webtransport`](crates/lib/webtransport/README.md) frames bounded text streams and selects WebTransport or WebSocket before data is sent.
- [`crates/lib/process`](crates/lib/process/README.md) supervises process groups and provides portable commands and pipes.
- [`crates/lib/telemetry`](crates/lib/telemetry/README.md) gives store and sandbox operations the same `tracing` spans in Rust and Python.
- [`crates/app/sandbox`](crates/app/sandbox/README.md) launches one portable sandbox spec with Docker, an HTTP gateway or your own provider.
- [`crates/app/tasks`](crates/app/tasks/README.md) tracks task lifecycles and turns using the verified event index.
- [`crates/app/relay`](crates/app/relay/README.md) relays agent streams to processes, sandbox providers and authenticated tunnels.
- [`crates/app/acp`](crates/app/acp/README.md) connects Agent Client Protocol clients to supervised processes, WebTransport and WebSocket. Its session helpers start and restore any agent that implements `Harness`, with presets for Codex, Claude Code, Pi and OpenCode.

Bindings:

- [`crates/python`](crates/python/README.md): the `covalence` Python package.
- [`crates/js`](crates/js/README.md): the `@hiloopai/covalence-js` package, a
  CAS over host-provided storage built with wasm-bindgen. Releases attach it;
  it is not on npm yet.

Configuration:

- [`crates/lib/config`](crates/lib/config/README.md): application directories and typed TOML configuration.

- [`crates/lib/sqlite`](crates/lib/sqlite/README.md): owned SQLite statements and bundled SQLite.

Internal facades, which re-export other crates for the workspace's own use:

- [`crates/lib/object`](crates/lib/object/README.md): object file tooling facade and initial ELF conventions.
- `crates/lib/error`: SNAFU and miette facade and `BoxError`; terminal rendering is opt-in.
- `crates/lib/cli`: Clap facade.
- `crates/lib/data`: shared byte buffers and containers.
- `crates/lib/python`: PyO3 facade.
- `crates/lib/rand`: rand facade.
- `crates/lib/serde`: serialization traits and derives.

Tools:

- [`crates/lean/cache`](crates/lean/cache/README.md): record successful Lake
  builds and share artifacts through S3, preserving Lake's hash validation.
- `crates/app/cli`: the `cov` command-line tool, an early skeleton (`cog` is short for `cov git`).
- `tools/glu`: Rust development command dispatcher.
- `.context/`: local design notes, ignored by Git.

## License

Covalence is available under [CC0 1.0](LICENSE-CC0), the [MIT License](LICENSE-MIT)
or the [Apache License 2.0](LICENSE-APACHE), at your option
(`CC0-1.0 OR MIT OR Apache-2.0`).

Code under `vendor/` and in directories with their own license or notice
files keeps its own terms, including [fuser](vendor/fuser/LICENSE) under MIT
and the [OCI reference fixtures](crates/cas/oci/tests/reference/LICENSE.containerd)
under Apache-2.0.

Imported Lean components are available under MIT OR Apache-2.0. See [their provenance inventory](crates/lean/PORT.md).
