"""Single-root CARv2 wire compatibility and streaming failure boundaries."""

import os
import subprocess
import sys
from itertools import chain
from pathlib import Path

import pytest
from covalence import ArchiveCodec, Cid, IntegrityError, Value

# Captured from the standalone Python writer with an external root and a
# repeated raw block. The middle section is a DRISL null.
CHUNK = bytes.fromhex(
    "0aa16776657273696f6e02 00000000000000000000000000000000"
    "3300000000000000 b100000000000000 0000000000000000"
    "3aa265726f6f747381d82a58250001551e20"
    "b23b840603e3206dcda52e4d9597ba69194dee2de53a28926fb815db56559c79"
    "6776657273696f6e01"
    "2701551e206437b3ac38465133ffb63b75273a8db548c558465d79db03fd359c6cd5bd9d85616263"
    "2501711e2061a9bf10f0ffedc7dc77589ae2ab4ca80b006c806e6636e41b60410cd8f0bbc4f6"
    "2701551e206437b3ac38465133ffb63b75273a8db548c558465d79db03fd359c6cd5bd9d85616263"
)

# The same payload exported by CarV2Writer with IndexSorted.
INDEX = bytes.fromhex(
    "800801000000280000007800000000000000"
    "61a9bf10f0ffedc7dc77589ae2ab4ca80b006c806e6636e41b60410cd8f0bbc4 6300000000000000"
    "6437b3ac38465133ffb63b75273a8db548c558465d79db03fd359c6cd5bd9d85 3b00000000000000"
    "6437b3ac38465133ffb63b75273a8db548c558465d79db03fd359c6cd5bd9d85 8900000000000000"
)
INDEXED = CHUNK[:11] + b"\x80" + CHUNK[12:43] + b"\xe4" + CHUNK[44:] + INDEX
CHUNK_BYTES = len(CHUNK)
INDEX_BYTES = len(INDEX)
ROOT = Cid.of(b"external")
RAW = Cid.of(b"abc"), b"abc"
BLOCKS = [RAW, (Cid.of(b"\xf6", codec="drisl"), b"\xf6"), RAW]


def read(path, root=ROOT, *, max_bytes=CHUNK_BYTES, max_blocks=3, max_index_bytes=INDEX_BYTES):
    return ArchiveCodec.iter_verified(
        path, root, max_bytes=max_bytes, max_blocks=max_blocks, max_index_bytes=max_index_bytes
    )


def write(path, blocks, *, max_bytes=CHUNK_BYTES, max_blocks=3):
    return ArchiveCodec.write_chunk(
        path, ROOT, iter(blocks), max_bytes=max_bytes, max_blocks=max_blocks
    )


def test_golden_archives(tmp_path):
    path = tmp_path / "chunk.car"
    assert write(path, BLOCKS) == ([cid for cid, _ in BLOCKS], None)
    assert path.read_bytes() == CHUNK
    for archive in (CHUNK, INDEXED, INDEXED[:11] + b"\x01" + INDEXED[12:]):
        path.write_bytes(archive)
        assert list(read(path)) == BLOCKS
        with pytest.raises(ValueError):
            read(path, Cid.of(b"external", codec="drisl"))
        with pytest.raises(ValueError):
            read(path, max_bytes=CHUNK_BYTES - 1)


@pytest.mark.parametrize("limits", [{"max_bytes": CHUNK_BYTES - 1}, {"max_blocks": 2}])
def test_rollover_consumes_only_one_pending_block(tmp_path, limits):
    path = tmp_path / "chunk"
    source = iter([*BLOCKS, RAW])
    cids, pending = write(path, source, **limits)
    assert pending == RAW
    assert cids == [cid for cid, _ in BLOCKS[:2]]
    assert list(read(path)) == BLOCKS[:2]
    assert write(path, chain([pending], source), **limits) == ([RAW[0], RAW[0]], None)
    assert list(read(path)) == [RAW, RAW]


@pytest.mark.parametrize("size,width", [(0, 1), (91, 1), (92, 2), (16348, 3)])
def test_exact_framed_size(tmp_path, size, width):
    path = tmp_path / "chunk"
    data = b"x" * size
    cid = Cid.of(data)
    cap = 110 + width + 36 + size
    assert write(path, [(cid, data)], max_bytes=cap) == ([cid], None)
    assert path.stat().st_size == cap
    with pytest.raises(ValueError, match=str(cid)):
        write(path, [(cid, data)], max_bytes=cap - 1)
    assert list(read(path, max_bytes=cap)) == [(cid, data)]


def test_empty_and_failed_writes_preserve_destination(tmp_path):
    path = tmp_path / "previous"
    path.write_bytes(b"keep")
    assert write(path, []) == ([], None)
    for limit in (0, -1, True, 2**64):
        with pytest.raises(ValueError):
            write(path, [RAW], max_blocks=limit)
    with pytest.raises(IntegrityError, match=str(RAW[0])):
        write(path, [RAW, (RAW[0], b"bad")])
    with pytest.raises(ValueError):
        write(path, [RAW, (Cid.of(b"x" * 200), b"x" * 200)])

    def broken():
        yield RAW
        raise RuntimeError("source failed")

    with pytest.raises(RuntimeError, match="source failed"):
        write(path, broken())
    assert path.read_bytes() == b"keep"
    assert list(tmp_path.iterdir()) == [path]


def test_buffered_sections_and_large_block(tmp_path: Path) -> None:
    path = tmp_path / "chunk"
    small = b"a" * 8192
    large = b"b" * (256 << 10)
    blocks = [(Cid.of(small), small)] * 20 + [(Cid.of(large), large), RAW]
    limits = {"max_bytes": 1 << 20, "max_blocks": len(blocks)}
    assert write(path, blocks, **limits) == ([cid for cid, _ in blocks], None)
    assert list(read(path, **limits)) == blocks

    # The temporary file already contains complete sections when the last one fails.
    previous = path.read_bytes()
    with pytest.raises(IntegrityError):
        write(path, [*blocks[:-1], (RAW[0], b"bad")], **limits)
    assert path.read_bytes() == previous
    assert list(tmp_path.iterdir()) == [path]


@pytest.mark.skipif(sys.platform != "linux", reason="uses Linux file size limits")
def test_failed_final_flush_preserves_destination(tmp_path: Path) -> None:
    path = tmp_path / "chunk"
    path.write_bytes(b"keep")
    # Limit only the child: the section fits in memory but not in the file.
    script = """
import resource
import signal
from covalence import ArchiveCodec, Cid

data = b"x" * 8192
cid = Cid.of(data)
signal.signal(signal.SIGXFSZ, signal.SIG_IGN)
resource.setrlimit(resource.RLIMIT_FSIZE, (4096, 4096))
try:
    ArchiveCodec.write_chunk("chunk", cid, iter([(cid, data)]), max_bytes=65536, max_blocks=1)
except OSError:
    pass
else:
    raise AssertionError("expected a write error")
"""
    subprocess.run([sys.executable, "-I", "-c", script], cwd=tmp_path, check=True)
    assert path.read_bytes() == b"keep"
    assert list(tmp_path.iterdir()) == [path]


@pytest.mark.parametrize("cid", [Cid.of(b"abc", hash="sha256"), Cid.of(b"abc", codec="git-raw")])
def test_unsupported_cids(tmp_path, cid):
    path = tmp_path / "chunk"
    with pytest.raises(ValueError):
        write(path, [(cid, b"abc")])
    path.write_bytes(CHUNK[:111] + bytes(cid) + CHUNK[147:])
    with pytest.raises(ValueError):
        next(read(path))
    with pytest.raises(ValueError):
        read(path, cid)


@pytest.mark.parametrize(
    "archive",
    [
        CHUNK[51:],
        CHUNK[:50],
        CHUNK[:-1],
        CHUNK + b"x",
        CHUNK[:27] + b"\xff" * 8 + CHUNK[35:],  # Envelope overflow.
        INDEXED[:43] + b"\xe3" + INDEXED[44:],  # Index overlaps data.
        INDEXED[:CHUNK_BYTES],  # Index points to EOF.
        CHUNK[:51] + b"\xff" * 10 + CHUNK[61:],  # Header length overflow.
        CHUNK[:110] + b"\xa7\0" + CHUNK[112:],  # Nonminimal varint.
        CHUNK[:110] + b"\x7f" + CHUNK[111:],  # Section beyond data.
        CHUNK[:110] + b"\x23" + CHUNK[111:],  # Incomplete CID.
    ],
)
def test_bad_framing_before_first_block(tmp_path, archive):
    path = tmp_path / "chunk"
    path.write_bytes(archive)
    with pytest.raises(ValueError):
        next(read(path))


def test_header_must_be_exact(tmp_path):
    path = tmp_path / "chunk"
    for fields in (
        {"roots": [ROOT, ROOT], "version": 1},
        {"roots": [ROOT], "version": 1, "extra": 0},
    ):
        header = Value(fields).encode()
        payload = bytes([len(header)]) + header
        path.write_bytes(CHUNK[:35] + len(payload).to_bytes(8, "little") + CHUNK[43:51] + payload)
        with pytest.raises(ValueError):
            read(path)


@pytest.mark.parametrize(
    "archive,limits,verified,error",
    [
        (CHUNK[:-1] + b"!", {}, 2, IntegrityError),
        (CHUNK, {"max_blocks": 2}, 2, ValueError),
        (INDEXED[:-1], {}, 3, ValueError),
        (INDEXED + b"x", {"max_index_bytes": 2**64 - 1}, 3, ValueError),
        (INDEXED[:-8] + b"\x8a" + INDEXED[-7:], {}, 3, ValueError),
        (INDEXED, {"max_index_bytes": INDEX_BYTES - 1}, 3, ValueError),
    ],
)
def test_late_error_ends_iteration(tmp_path, archive, limits, verified, error):
    path = tmp_path / "chunk"
    path.write_bytes(archive)
    reader = read(path, **limits)
    assert [next(reader) for _ in range(verified)] == BLOCKS[:verified]
    with pytest.raises(error):
        next(reader)
    assert next(reader, None) is None


def test_count_boundary_defers_oversized_pending_block(tmp_path):
    path = tmp_path / "chunk"
    data = b"x" * CHUNK_BYTES
    too_big = Cid.of(data), data
    cids, pending = write(path, [RAW, too_big], max_blocks=1)
    assert cids == [RAW[0]] and pending == too_big
    with pytest.raises(ValueError, match=str(too_big[0])):
        write(path, [pending], max_blocks=1)
    assert list(read(path)) == [RAW]


@pytest.mark.parametrize(
    "hash_name,limits",
    [("sha512", {"max_blocks": 1}), ("sha256", {"max_bytes": 150})],
)
def test_full_chunk_defers_unsupported_cid_until_resume(tmp_path, hash_name, limits):
    path = tmp_path / "chunk"
    unsupported = Cid.of(b"abc", hash=hash_name), b"abc"
    source = iter([RAW, unsupported, RAW])
    cids, pending = write(path, source, **limits)
    assert cids == [RAW[0]] and pending == unsupported
    with pytest.raises(ValueError, match=str(unsupported[0])):
        write(path, chain([pending], source), **limits)
    assert next(source) == RAW
    assert list(read(path)) == [RAW]


@pytest.mark.parametrize("mutation", ["append", "truncate", "overwrite"])
def test_indexed_file_must_stay_unchanged_through_exhaustion(tmp_path, mutation):
    path = tmp_path / "chunk"
    path.write_bytes(INDEXED)
    reader = read(path, max_index_bytes=2**64 - 1)
    assert [next(reader) for _ in BLOCKS] == BLOCKS
    # The whole index may already be in the reader's buffer.
    with path.open("r+b") as stream:
        if mutation == "append":
            stream.seek(0, os.SEEK_END)
            stream.write(b"x")
        elif mutation == "truncate":
            stream.truncate(len(INDEXED) - 1)
        else:
            stream.write(b"x")
    if mutation == "overwrite":
        os.utime(path, (1, 1))  # Also exercise coarse filesystem timestamps.
    with pytest.raises(ValueError):
        next(reader)
    assert next(reader, None) is None


def test_paths_and_iterator_contract(tmp_path, monkeypatch):
    monkeypatch.chdir(tmp_path)
    with pytest.raises(FileNotFoundError):
        read("missing")
    with pytest.raises(FileNotFoundError):
        write("missing/chunk", [RAW])
    with pytest.raises(TypeError):
        ArchiveCodec.write_chunk("chunk", ROOT, BLOCKS, max_bytes=CHUNK_BYTES, max_blocks=3)
    assert write("chunk", [RAW]) == ([RAW[0]], None)
    assert list(read("chunk", max_index_bytes=0)) == [RAW]


def test_header_only_and_padded_delta(tmp_path):
    path = tmp_path / "chunk"
    path.write_bytes(CHUNK[:35] + b"\x3b" + CHUNK[36:110])
    assert list(read(path, max_blocks=0)) == []
    path.write_bytes(CHUNK[:27] + b"\x34" + CHUNK[28:51] + b"\0" + CHUNK[51:])
    assert list(read(path, max_bytes=CHUNK_BYTES + 1)) == BLOCKS
    with pytest.raises(ValueError):
        read(path)
