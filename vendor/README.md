# Vendored inputs

One directory per input: its files, its `LICENSE`, and a `SOURCE.toml` with
`repo`, `commit`, `path`, `retrieved` (date) and `license` (SPDX id).

`fuser` is a source dependency, not a workspace member. The mount crate uses
a direct path so downstream builds use the same pinned source and local patch.
See its [import recipe](fuser/VENDORED.md) before updating or patching it.
