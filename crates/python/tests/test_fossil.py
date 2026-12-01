import hashlib
import sqlite3
import zlib

import pytest

from covalence import Cas, Cid, StoreError, UnsupportedError


def test_fossil_file_reopens(tmp_path):
    path = tmp_path / "compressed.db"
    data = b"compressible payload\n" * 10000
    cid = Cas.fossil(path).put(data)
    cas = Cas.fossil(str(path))
    assert cid == Cid.of(data)
    assert cas.get(cid) == data
    assert cas.get_range(cid, len(data) - 5, 20) == data[-5:]
    assert cas.put(data) == cid


@pytest.mark.parametrize("factory", [Cas.sqlite, Cas.sqlite_simple, Cas.fossil])
def test_sqlite_read_only_modes(tmp_path, factory):
    with pytest.raises(ValueError):
        factory(read_only=True)
    path = tmp_path / "store.db"
    with pytest.raises(StoreError):
        factory(path, read_only=True)
    assert not path.exists()
    writer = factory(path)
    cid = writer.put(b"hello")
    reader = factory(path, read_only=True)
    assert reader.get(cid) == b"hello"
    assert reader.get_range(cid, 1, 3) == b"ell"
    with pytest.raises(UnsupportedError):
        reader.put(b"hello")
    later = writer.put(b"later")
    assert reader.get(later) == b"later"
    del writer, reader
    before = path.read_bytes()
    assert factory(path, read_only=True).get(cid) == b"hello"
    assert path.read_bytes() == before


def test_fossil_repository_reads_native_hashes_without_writing(tmp_path):
    path = tmp_path / "repository.fossil"
    rows = (("sha1", b"legacy artifact"), ("sha3_256", b"modern artifact"))
    with sqlite3.connect(path) as db:
        db.executescript(
            """
            CREATE TABLE blob (rid INTEGER PRIMARY KEY, rcvid INTEGER,
                size INTEGER, uuid TEXT UNIQUE, content BLOB);
            CREATE TABLE delta (rid INTEGER PRIMARY KEY, srcid INTEGER);
            CREATE TABLE config (name TEXT PRIMARY KEY, value, mtime INTEGER);
            """
        )
        for name, data in rows:
            content = len(data).to_bytes(4, "big") + zlib.compress(data)
            db.execute(
                "INSERT INTO blob (size, uuid, content) VALUES (?, ?, ?)",
                (len(data), hashlib.new(name, data).hexdigest(), content),
            )
    db.close()
    before = path.read_bytes()
    cas = Cas.fossil_repository(path)
    for name, data in rows:
        cid = Cid.of(data, name)
        assert cas.has(cid)
        assert cas.get(cid) == data
        assert cas.get_fact(cid).cid == cid
        assert cas.size(cid) == len(data)
        assert cas.get_range(cid, 1, 4) == data[1:5]
        assert not cas.has(Cid.of(data))
    assert cas.get(Cid.of(b"absent", "sha1")) is None
    with pytest.raises(UnsupportedError):
        cas.put(b"new artifact")
    assert path.read_bytes() == before
    assert list(tmp_path.iterdir()) == [path]


def test_fossil_repository_rejects_missing_or_other_databases(tmp_path):
    missing = tmp_path / "missing.fossil"
    with pytest.raises(StoreError):
        Cas.fossil_repository(missing)
    assert not missing.exists()
    path = tmp_path / "other.db"
    with sqlite3.connect(path) as db:
        db.execute("CREATE TABLE unrelated (value TEXT)")
        db.execute("INSERT INTO unrelated VALUES ('keep me')")
    db.close()
    before = path.read_bytes()
    for factory in (Cas.fossil_repository, Cas.fossil):
        with pytest.raises(StoreError):
            factory(path)
        assert path.read_bytes() == before
    assert list(tmp_path.iterdir()) == [path]
