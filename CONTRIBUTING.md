# Contributing

Covalence is pre-alpha: APIs may change without notice.

- **Setup**: [README.md](README.md#getting-started) covers the Nix shell and the
  `glu` commands. `./bin/glu ci` must pass before a pull request is reviewed.
- **Pull requests**: small and focused, each saying what changes and why. Add
  tests for behaviour, not for re-exports.
- **Docs**: every public item is documented; [AGENTS.md](AGENTS.md) lists the
  rules (one-line summaries, plain words, claims checked against the code).
- **CI time**: `glu` prints `glu: <step> finished in <time>` for each step
  of `glu ci`, `glu test` and `glu build`; search a job log for `glu: ` to
  see where a run spent its time. For one Cargo step, run it with
  `--timings` (for example `glu cargo test --workspace --no-run --timings`)
  and open the report in `target/cargo-timings`. Pull requests reuse the
  dependency builds cached on `main`. After a `Cargo.lock` change, a run can
  reuse compatible builds until the next cache refresh. A new toolchain or
  Nix pin can require a cold build.
- **Security issues**: see [SECURITY.md](SECURITY.md); do not open a public
  issue.

## License

Covalence is available under `CC0-1.0 OR MIT OR Apache-2.0`. Unless you say
otherwise, a contribution you submit is offered under the same terms.
