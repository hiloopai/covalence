"""Explicit process interoperability against an already-built native peer."""

import gc
import io
import sqlite3
import subprocess
from contextlib import closing
from pathlib import Path

import pytest
from covalence import Cas, Cid, IntegrityError


def run_peer(peer: Path, *args: str | Path, expected_status: int = 0) -> str:
    result = subprocess.run(
        [str(peer), *(str(arg) for arg in args)],
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert result.returncode == expected_status, result.stderr
    return result.stdout


pytestmark = pytest.mark.interop


@pytest.mark.parametrize(
    "data",
    (
        b"",
        b"hello",
        b"\x00\x01\x7f\x80\xfe\xff",
        bytes(range(256)) * 8193,
    ),
    ids=["empty", "text", "binary", "multi-callback"],
)
def test_both_process_directions_preserve_bytes_and_cids(
    tmp_path: Path, storage_peer: Path, data: bytes
) -> None:
    source = tmp_path / "input"
    source.write_bytes(data)
    cid = Cid.of(data)
    printed = run_peer(storage_peer, "write", tmp_path / "rust.sqlite", source)
    assert Cid(printed.strip()) == cid

    rust = Cas.sqlite(tmp_path / "rust.sqlite")
    sink = io.BytesIO()
    assert rust.get_to(
        cid, sink, max_bytes=len(data), expected_length=len(data)
    ) == len(data)
    assert sink.getvalue() == data
    assert not sink.closed

    python = Cas.sqlite(tmp_path / "python.sqlite")
    source_file = io.BytesIO(data)
    assert (
        python.put_fileobj(source_file, max_bytes=len(data), expected_length=len(data))
        == cid
    )
    assert not source_file.closed
    del rust, python
    gc.collect()
    output = tmp_path / "output"
    assert (
        run_peer(storage_peer, "read", tmp_path / "python.sqlite", str(cid), output)
        == ""
    )
    assert output.read_bytes() == data


def test_corruption_fails_in_both_readers_without_replacing_output(
    tmp_path: Path, storage_peer: Path
) -> None:
    source = tmp_path / "input"
    source.write_bytes(b"hello")
    database = tmp_path / "cas.sqlite"
    cid = Cid(run_peer(storage_peer, "write", database, source).strip())
    with closing(sqlite3.connect(database)) as connection:
        with connection:
            changed = connection.execute("UPDATE blobs SET data = ?", (b"wrong",))
            assert changed.rowcount == 1
    cas = Cas.sqlite(database)
    assert cas.has(cid)
    with pytest.raises(IntegrityError):
        cas.get(cid)
    output = tmp_path / "output"
    output.write_bytes(b"keep output")
    with pytest.raises(IntegrityError):
        cas.get_file(cid, output)
    assert output.read_bytes() == b"keep output"
    run_peer(storage_peer, "read", database, str(cid), output, expected_status=3)
    assert output.read_bytes() == b"keep output"


def test_missing_and_other_failures_have_distinct_exit_codes(
    tmp_path: Path, storage_peer: Path
) -> None:
    database = tmp_path / "cas.sqlite"
    cas = Cas.sqlite(database)
    missing = Cid.of(b"missing")
    assert cas.get(missing) is None
    output = tmp_path / "output"
    run_peer(storage_peer, "read", database, str(missing), output, expected_status=2)
    assert not output.exists()
    run_peer(storage_peer, "read", database, "invalid CID", output, expected_status=1)
    assert not output.exists()
