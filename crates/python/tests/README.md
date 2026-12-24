# Testing the Python bindings

Storage semantics and adapter invariants belong in the owning Rust crates.
These tests exercise the installed Python boundary: conversions, exceptions,
callbacks, caller ownership, packaging, stubs and public examples.

`./bin/glu ci` builds and installs the wheel in a fresh virtual environment,
installs [test requirements](../requirements-test.txt), and runs pytest from
outside the source tree. To test an already installed wheel, use its interpreter:

```sh
python -I -m pip install -r /path/to/covalence/crates/python/requirements-test.txt
python -I -m pytest -c /path/to/covalence/crates/python/pyproject.toml /path/to/covalence/crates/python/tests
```

`glu` also runs each of the [benchmarks](../benchmarks) once, without timing it.

This suite needs no Cargo. The separate [SQLite interop lane](storage/README.md)
requires an explicitly prebuilt native peer; `glu` builds it once before running
`interop/`. Omitting or misnaming that peer fails the requested lane. Normal
collection uses only `tests/`, so wheel smoke jobs need no Rust toolchain.

Use plain assertions, `pytest.raises`/`pytest.warns`, named input parameters,
`tmp_path` and fixtures with teardown. `conftest.py` owns fresh local stores and
loopback HTTP servers; stateful transfer/error sequences stay together. The
HTTP fixtures clear ambient AWS configuration and restore it after each test.
They use run-owned servers and fake credentials. The registered `native` tests
write to real S3 only when `COVALENCE_TEST_S3` explicitly names a scratch prefix;
otherwise both are skipped. The `interop` marker identifies process exchange,
not native-provider qualification. Mypy checks skip if its development tools are absent. The Nix shell and
the hash-locked Python test requirements both provide them.

The setup adapts the relevant patterns from pydantic-ai at
[`a2f30fab734755e41c9f6b72e09f7d93340e6c6b`](https://github.com/pydantic/pydantic-ai/tree/a2f30fab734755e41c9f6b72e09f7d93340e6c6b):
[pytest configuration](https://github.com/pydantic/pydantic-ai/blob/a2f30fab734755e41c9f6b72e09f7d93340e6c6b/pyproject.toml#L593),
[fixtures](https://github.com/pydantic/pydantic-ai/blob/a2f30fab734755e41c9f6b72e09f7d93340e6c6b/tests/conftest.py),
and [parametrized tests](https://github.com/pydantic/pydantic-ai/blob/a2f30fab734755e41c9f6b72e09f7d93340e6c6b/tests/test_messages.py#L128).
We use its [locked pytest 9.1.1 runner](https://github.com/pydantic/pydantic-ai/blob/a2f30fab734755e41c9f6b72e09f7d93340e6c6b/uv.lock), strict expected-failure handling, registered live
markers, warnings as errors and a diagnostic stack timeout. Importlib collection
keeps test imports independent of the working directory. No upstream files are
copied. This synchronous suite needs no async, snapshot, provider, mock or
parallel-execution plugin; standard-library mocks remain sufficient. `glu` and
wheel CI disable unrelated plugin autoloading for reproducible installed tests.
