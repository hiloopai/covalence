# Covalence literature CLI

`covalence-lit` manages a content-addressed literature arena through SQLite or
CARv2 files. Build it with `cargo build -p covalence-app-lit-cli`. Run
`covalence-lit --help` to see the available commands.

## Local store

```sh
covalence-lit --store library.db init
covalence-lit --store library.db apply -f manifest.yaml --dry-run
covalence-lit --store library.db --json apply -f manifest.yaml
covalence-lit --store library.db show '#1'
covalence-lit --store library.db verify --full-artifacts
```

The CLI records the current commit in `library.db.head`. It holds a local
file lock while an invocation uses the store and publishes the head after
the mutation and any requested CAR export succeed. The ingestion manifest and
selector formats are described in the [arena README](../lit/README.md).

## CARv2 exchange

```sh
covalence-lit --store library.db export-car --out incoming.car
covalence-lit --car-in incoming.car --head "$HEAD_CID" --car-out outgoing.car \
  --json apply -f manifest.yaml
covalence-lit --store restored.db import-car --in outgoing.car
```

`--car-out` writes the resulting head and its complete linked closure,
including parent cuts, citation cuts, and artifact blocks. When an input
archive has one root, the CLI can select that root implicitly. With JSON
enabled, each successful invocation writes one JSON value to stdout.
Diagnostics go to stderr.

`import-moria --dir papers` and `export-moria --dir exported-papers` transfer
Moria work records, collections, guides, notes, and archived files.
