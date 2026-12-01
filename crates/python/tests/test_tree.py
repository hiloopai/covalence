"""The tree API preserves capture provenance and commits verified copy receipts."""

import json
import os
import sqlite3
import stat
import subprocess
import sys
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
from pathlib import Path

import pytest

from covalence import Cas, Cid, IntegrityError, StoreError, UnsupportedError, Vfs

tree = pytest.importorskip("covalence.tree")
VECTORS = json.loads(
    (Path(__file__).resolve().parents[3] / "prototypes/cas-provider-laws/vectors/tree-api.json")
    .read_text(encoding="utf-8")
)
COPY_IN_CHILD = """
import json, sys
from covalence import Cas, tree
r = tree.copy_to(Cas.sqlite(sys.argv[1]), sys.argv[2], sys.argv[3])
print(json.dumps([str(r.root), r.consistency, r.blocks, r.bytes, r.durability]))
"""


def child_copy(db: Path, source: Path, request_id: str) -> list:
    return json.loads(subprocess.check_output(
        [sys.executable, "-c", COPY_IN_CHILD, str(db), str(source), request_id], timeout=30
    ))


def inventory(root: Path) -> dict:
    entries = {}

    def visit(directory: bytes) -> None:
        for entry in os.scandir(directory):
            path = entry.path
            mode = entry.stat(follow_symlinks=False).st_mode
            if stat.S_ISLNK(mode):
                payload = os.readlink(path)
            elif stat.S_ISDIR(mode):
                visit(path)
                payload = None
            else:
                with open(path, "rb") as stream:
                    payload = stream.read()
            entries[os.path.relpath(path, os.fsencode(root))] = (mode, payload)

    visit(os.fsencode(root))
    entries[b"."] = (root.stat().st_mode, None)
    return entries


def test_tree_roundtrip_and_replay(tmp_path):
    source = tmp_path / "tree"
    source.mkdir(mode=0o755)
    source.chmod(0o755)
    (source / "empty").mkdir()
    (source / "empty").chmod(0o755)
    # macOS filesystems can require UTF-8 for a filename. Keep the opaque
    # byte name in the Linux test and still test a non-ASCII name on macOS.
    name = "name-é".encode() if sys.platform == "darwin" else b"raw-\xff"
    raw_file = os.fsencode(source) + b"/" + name
    with open(raw_file, "wb") as f:
        f.write(b"raw name, real bytes")
    os.chmod(raw_file, 0o644)
    (source / "run").write_bytes(b"hello")
    (source / "run").chmod(0o755)
    os.symlink(name, os.fsencode(source) + b"/link")
    expected = inventory(source)

    before = tree.hash(source)
    assert before == tree.hash(source)
    assert before.kind == "tree-root"
    assert before.consistency.startswith("NOT point-in-time")
    assert tree.hash(source / "run").cid == Cid.of(b"hello")
    immutable = Vfs.import_dir(Cas.memory(), source)
    assert before.cid == immutable.root

    scan = tree.snapshot(source, require="scan")
    for name, strict, accepted in VECTORS["capture"]:
        item = {"host": source, "asserted": source, "immutable": immutable, "captured-scan": scan}[name]
        kwargs = dict(require="point-in-time" if strict else "scan", quiescent=name == "asserted")
        if accepted:
            cut = tree.snapshot(item, **kwargs)
            assert cut.root == before.cid
            assert cut.consistency == tree.capabilities(item, quiescent=name == "asserted")
        else:
            with pytest.raises(UnsupportedError):
                tree.snapshot(item, **kwargs)

    a = tmp_path / "a.db"
    b = tmp_path / "b.db"
    first = tree.copy_to(Cas.sqlite(a), source, "lost-response")
    assert first.root == before.cid and first.bytes > 0
    assert first.durability == "local-sqlite-wal-full"
    (source / "run").write_bytes(b"changed after reply was lost")
    source.rename(tmp_path / "moved")

    def payload(db):
        with closing(sqlite3.connect(db)) as conn:
            return conn.execute("SELECT count(*), sum(length(data)) FROM blobs").fetchone()

    old_payload = payload(a)
    for repoint in (False, True):
        if repoint:
            # The current selector now makes the destination look nested.
            source.symlink_to(tmp_path, target_is_directory=True)
        # A new process has no in-memory state and must not recapture the path.
        replay = child_copy(a, source, "lost-response")
        assert (replay == [str(first.root), *first[1:]]) == VECTORS["replay_same_receipt"]
        assert payload(a)[0] - old_payload[0] == VECTORS["replay_puts"]
        assert payload(a) == old_payload
    with pytest.raises(UnsupportedError, match="inside the source"):
        tree.copy_to(Cas.sqlite(a), source, "fresh-id")
    with pytest.raises(ValueError):
        tree.copy_to(Cas.sqlite(a), scan, "lost-response")
    assert not VECTORS["changed_binding_succeeds"]

    other = tree.copy_to(Cas.sqlite(b), Vfs(Cas.sqlite(a), first.root), "to-b", require="point-in-time")
    assert other.consistency == "point-in-time (immutable CAS root)"
    assert other.root == first.root and other.bytes > 0
    reuse = tree.copy_to(Cas.sqlite(b), Vfs(Cas.sqlite(a), first.root), "reuse")
    assert reuse.blocks == VECTORS["complete_puts"] and reuse.bytes == 0
    a.unlink()
    dest = tmp_path / "restored"
    tree.restore(Vfs(Cas.sqlite(b), other.root), dest)
    assert inventory(dest) == expected
    assert tree.hash(dest).cid == before.cid


def test_competing_processes_get_one_decision(tmp_path):
    source = tmp_path / "tree"
    source.mkdir()
    data = b"payload for concurrent publishers"
    (source / "file").write_bytes(data)
    db = tmp_path / "store.db"
    store = Cas.sqlite(db)
    with ThreadPoolExecutor(max_workers=2) as pool:
        a = pool.submit(child_copy, db, source, "race")
        b = pool.submit(child_copy, db, source, "race")
        first, second = a.result(), b.result()
    assert (first == second) == VECTORS["replay_same_receipt"]
    assert first[0] == str(tree.hash(source).cid) and first[3] > len(data)
    assert store.get(Cid.of(data)) == data
    with closing(sqlite3.connect(db)) as conn:
        assert conn.execute("SELECT request_id FROM tree_copy_v1").fetchall() == [("race",)]


def test_manifest_hash_is_not_flat_identity(tmp_path):
    path = tmp_path / "large"
    path.write_bytes(b"x" * ((1 << 20) + 1))
    flat = tree.hash(path)
    layout = tree.hash(path, layout=True)
    assert flat.kind == "file-bytes" and layout.kind == "layout-manifest"
    assert flat.cid != layout.cid


def test_volatile_sqlite_cannot_supply_a_receipt(tmp_path, monkeypatch):
    monkeypatch.chdir(tmp_path)
    source = tmp_path / "tree"
    source.mkdir()
    with pytest.raises(UnsupportedError, match="file-backed"):
        tree.copy_to(Cas.sqlite(":memory:"), source, "volatile")
    assert not (tmp_path / ":memory:").exists()


def test_read_only_sqlite_cannot_supply_a_copy_receipt(tmp_path):
    source = tmp_path / "tree"
    source.mkdir()
    (source / "payload").write_bytes(b"read-only destination")
    path = tmp_path / "cas.db"
    Cas.sqlite(path)
    before = path.read_bytes()

    with pytest.raises(UnsupportedError, match="writable file-backed"):
        tree.copy_to(Cas.sqlite(path, read_only=True), source, "read-only")

    assert path.read_bytes() == before


def test_missing_saved_payload_refuses_replay_without_recapture(tmp_path):
    source = tmp_path / "tree"
    source.mkdir()
    data = b"payload required by the saved receipt"
    (source / "file").write_bytes(data)
    db = tmp_path / "store.db"
    first = tree.copy_to(Cas.sqlite(db), source, "first")
    with closing(sqlite3.connect(db)) as conn, conn:
        row = conn.execute("SELECT * FROM tree_copy_v1").fetchone()
        assert conn.execute("DELETE FROM blobs WHERE data=?", (data,)).rowcount == 1

    # A retry must not overwrite the journal or silently recapture new bytes.
    (source / "file").write_bytes(b"replacement")
    assert not VECTORS["unverified_replay_succeeds"]
    with pytest.raises(StoreError, match=str(Cid.of(data))):
        tree.copy_to(Cas.sqlite(db), source, "first")
    with closing(sqlite3.connect(db)) as conn:
        assert conn.execute("SELECT * FROM tree_copy_v1").fetchall() == [row]
        assert conn.execute("SELECT count(*) FROM blobs").fetchone() == (first.blocks - 1,)


def test_present_but_corrupted_payload_cannot_get_a_receipt(tmp_path):
    source = tmp_path / "tree"
    source.mkdir()
    (source / "file").write_bytes(b"good")
    db = tmp_path / "store.db"
    first = tree.copy_to(Cas.sqlite(db), source, "first")
    with closing(sqlite3.connect(db)) as conn, conn:
        assert conn.execute("UPDATE blobs SET data=? WHERE data=?", (b"evil", b"good")).rowcount == 1
    with pytest.raises(IntegrityError):
        tree.copy_to(Cas.sqlite(db), source, "first")
    with pytest.raises(IntegrityError):
        tree.copy_to(Cas.sqlite(db), source, "corrupt")
    with closing(sqlite3.connect(db)) as conn:
        assert conn.execute("SELECT request_id FROM tree_copy_v1").fetchall() == [("first",)]
    assert first.blocks > 0
