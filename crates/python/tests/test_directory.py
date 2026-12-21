"""The portable v1 directory codec and checked walks over linked directories."""

import os
from pathlib import Path

import pytest
from covalence import Cas, Cid, DeniedError, IntegrityError, StoreError, Tree, Value
from covalence.cas import export_snapshot, import_snapshot, walk_blocks


class RawStore:
    """Address each block by its full raw CID and record read order."""

    def __init__(self) -> None:
        self.blocks: dict[Cid, bytes] = {}
        self.reads: list[Cid] = []

    def put(self, data: bytes) -> Cid:
        cid = Cid.of(data)
        self.blocks[cid] = data
        return cid

    def get(self, cid: Cid) -> bytes | None:
        assert cid.codec.name == "raw"
        self.reads.append(cid)
        return self.blocks.get(cid)


def test_rust_v1_wire_vector_and_exact_byte_lookup() -> None:
    # Fixed independently in crates/cas/fs/tests/filesystem.rs.
    wire = (
        b"\x83\x73covalence.fs.dir.v1\x00\x82"
        b"\x83\x41a\x00\xd8\x2a\x58\x25\x00\x01\x55\x12\x20aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        b"\x83\x41\xff\x01\xd8\x2a\x58\x25\x00\x01\x71\x1e\x20bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
    )
    cid = Cid("bafyr4ifecknqvtfbk4k2dl2tcw6ksdrpgspgd7f7dvwfnx4idxl3mnoz6y")
    leaf = Cid.from_parts("raw", "sha256", b"a" * 32)
    sub = Cid.from_parts("drisl", "blake3", b"b" * 32)
    tree = Tree([(b"\xff", "directory", sub), (b"a", "leaf", leaf)])
    assert tree.mode == "bytes"
    assert tree.children == ((b"a", "leaf", leaf), (b"\xff", "directory", sub))
    assert tree.child(b"\xff") == tree.children[1]
    assert tree.child(b"\xff/x") is None
    assert tree == Tree(iter(tree.children)) == Tree.decode(wire) == Tree.from_block(cid, wire)
    assert tree.cid() == cid
    assert tree.encode() == wire
    with pytest.raises(AttributeError):
        setattr(tree, "mode", "dasl")

    store = RawStore()
    assert tree.store(store) == cid
    assert store.blocks == {cid.to_raw(): wire}
    assert store.reads == [cid.to_raw()]
    assert Tree.load(store, cid) == tree


def test_walk_counts_paths_and_respects_declared_kind_and_local_mode() -> None:
    cas = RawStore()
    empty = Tree([]).store(cas)
    sub = Tree(
        [(b"b", "leaf", empty), (b"a", "directory", empty)],
        mode="dasl",
    ).store(cas)
    leaf = Cid.of(b"absent")
    tree = Tree([(b"z", "leaf", leaf), (b"x", "directory", sub), (b"y", "directory", sub)])
    cas.reads.clear()
    walk = tree.walk(cas, max_entries=7)
    assert cas.reads == []
    assert next(walk) == (b"x", "directory", sub)
    assert cas.reads == [sub.to_raw()]
    assert list(walk) == [
        (b"x/a", "directory", empty),
        (b"x/b", "leaf", empty),
        (b"y", "directory", sub),
        (b"y/a", "directory", empty),
        (b"y/b", "leaf", empty),
        (b"z", "leaf", leaf),
    ]
    assert cas.reads == [sub.to_raw(), empty.to_raw()] * 2
    with pytest.raises(ValueError, match="max_entries"):
        list(tree.walk(cas, max_entries=6))
    assert list(Tree([]).walk(cas, max_entries=0)) == []
    with pytest.raises(ValueError):
        tree.walk(cas, max_entries=-1)


def test_walk_fails_before_yielding_a_bad_directory() -> None:
    cas = RawStore()
    sub = Tree([]).cid()
    tree = Tree([(b"d", "directory", sub)])
    assert Tree.load(cas, sub) is None
    with pytest.raises(StoreError):
        next(tree.walk(cas, max_entries=1))
    cas.blocks[sub.to_raw()] = Tree([], mode="dasl").encode()
    walk = tree.walk(cas, max_entries=1)
    with pytest.raises(IntegrityError):
        next(walk)
    assert list(walk) == []
    # Correct digest and codec, wrong schema.
    value = Value(None)
    cas.put(value.encode())
    tree = Tree([(b"d", "directory", value.cid())])
    with pytest.raises(IntegrityError):
        next(tree.walk(cas, max_entries=1))


def test_shallow_construction_enforces_format_rules() -> None:
    raw = Cid.of(b"")
    drisl = Tree([]).cid()
    for name in (b"", b".", b"..", b"a/b", b"a\0b"):
        with pytest.raises(ValueError):
            Tree([(name, "leaf", raw)])
    names = [b"x" * 256, b"a:b\\c", "é".encode(), "e\u0301".encode()]
    tree = Tree((name, "leaf", raw) for name in names)
    assert [name for name, _, _ in tree.children] == sorted(names)
    with pytest.raises(ValueError, match="duplicate"):
        Tree([(b"x", "leaf", raw), (b"x", "directory", drisl)])
    with pytest.raises(ValueError):
        Tree([(b"x", "leaf", drisl)])
    with pytest.raises(ValueError):
        Tree([(b"x", "leaf", raw)], mode="dasl")
    sha = Value(None).cid("sha256")
    tree = Tree([(b"x", "leaf", sha)], mode="dasl")
    assert tree == Tree.decode(tree.encode())
    assert tree.mode == "dasl"
    cas = RawStore()
    for invalid in (raw, sha, Cid.of(b"", "sha1")):
        with pytest.raises(ValueError):
            Tree([(b"x", "directory", invalid)])
        with pytest.raises(IntegrityError):
            Tree.load(cas, invalid)
    assert cas.reads == []
    with pytest.raises(ValueError):
        Tree([], mode="other")  # type: ignore[arg-type]
    with pytest.raises(ValueError):
        Tree([(b"x", "other", raw)])  # type: ignore[list-item]
    with pytest.raises(TypeError):
        Tree([("x", "leaf", raw)])  # type: ignore[list-item]


def test_malformed_tagged_records_are_never_accepted_as_other_blocks() -> None:
    raw = Cid.of(b"")
    tag = "covalence.fs.dir.v1"
    cas = Cas.memory()
    for wire in (
        b"\x98\x03\x73covalence.fs.dir.v1\x00\x80",  # Noncanonical list header.
        Value([tag]).encode(),
        Value([tag, True, []]).encode(),
        Value([tag, 0, [[b"f", 2, raw]]]).encode(),
        Value([tag, 0, [[b"f", 1, raw]]]).encode(),
        Value([tag, 0, [[b"z", 0, raw], [b"a", 0, raw]]]).encode(),
    ):
        cid = Cid.of(wire, codec="drisl")
        cas.put(wire)
        with pytest.raises(IntegrityError):
            Tree.decode(wire)
        with pytest.raises(IntegrityError):
            Tree.from_block(cid, wire)
        with pytest.raises(IntegrityError):
            Tree.load(cas, cid)


def test_block_recognition_checks_codec_and_digest_before_classifying() -> None:
    tree = Tree([])
    data = tree.encode()
    assert Tree.from_block(tree.cid().to_raw(), data) is None
    for value in (Value({"files": {}}), Value(["other"])):
        assert Tree.from_block(value.cid(), value.encode()) is None
        with pytest.raises(IntegrityError):
            Tree.decode(value.encode())
    for bad in (Cid.of(b"wrong"), Value(None).cid(), Cid.of(data, "sha256", "drisl")):
        with pytest.raises(IntegrityError):
            Tree.from_block(bad, data)


@pytest.mark.parametrize("fault", ["codec", "digest", "missing", "corrupt"])
def test_write_checks_exact_receipt_and_readback(fault: str) -> None:
    class Faulty(RawStore):
        def put(self, data: bytes) -> Cid:
            cid = super().put(data)
            if fault == "codec":
                return Cid.of(data, codec="drisl")
            if fault == "digest":
                return Cid.of(b"wrong")
            if fault == "missing":
                self.blocks.clear()
            else:
                self.blocks[cid] = b"corruption"
            return cid

    cas = Faulty()
    with pytest.raises(IntegrityError):
        Tree([]).store(cas)
    assert len(cas.reads) == int(fault in ("missing", "corrupt"))


def test_client_errors_propagate() -> None:
    error = DeniedError("refused")

    class Denied(RawStore):
        def get(self, cid: Cid) -> bytes | None:
            raise error

    cas = Denied()
    with pytest.raises(DeniedError) as exc:
        Tree([]).store(cas)
    assert exc.value is error


@pytest.mark.skipif(os.name != "posix", reason="Unix directory operations")
def test_constructed_tree_matches_import_and_survives_copy_to_a_cold_store(tmp_path: Path) -> None:
    cas = Cas.memory()
    record = Value({"message": "hello"})
    leaf = cas.put(record.encode())
    empty = Tree([]).store(cas)
    inputs = {b"file": record.cid(), b"d": empty}
    directories = {
        cid
        for cid, data in walk_blocks(cas, inputs.values(), max_blocks=2, max_bytes=1024)
        if Tree.from_block(cid, data) is not None
    }
    tree = Tree(
        (name, "directory", cid) if cid in directories else (name, "leaf", cid.to_raw())
        for name, cid in inputs.items()
    )
    root = tree.store(cas)
    manual = Value(["covalence.fs.dir.v1", 0, [[b"d", 1, empty], [b"file", 0, leaf]]])
    assert root == manual.cid()
    assert tree.encode() == manual.encode()

    path = tmp_path / "store.db"
    fresh = Cas.sqlite_simple(path)
    for cid, data in walk_blocks(cas, [root], max_blocks=3, max_bytes=1024):
        assert fresh.put(data) == cid.to_raw()
    del fresh
    cold = Cas.sqlite_simple(path, read_only=True)
    assert Tree.load(cold, root) == tree
    dest = tmp_path / "output"
    export_snapshot(cold, root, dest)
    assert (dest / "file").read_bytes() == record.encode()
    assert (dest / "d").is_dir()
    assert import_snapshot(cas, dest) == root
