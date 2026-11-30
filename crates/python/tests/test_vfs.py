"""Read and compare imported filesystem trees through the installed binding."""

import errno
import os

import pytest

from covalence import Cas, StoreError, UnsupportedError, Value, Vfs


@pytest.mark.skipif(os.name != "posix", reason="Unix directory import")
def test_import_lookup_read_list_diff(tmp_path):
    source = tmp_path / "source"
    source.mkdir()
    (source / "empty").mkdir()
    (source / "sub").mkdir()
    executable = source / "sub" / "run"
    executable.write_bytes(b"original\x00bytes")
    executable.chmod(0o700)
    (source / "pointer").symlink_to("sub/run")
    raw_name = b"raw-\xff"

    def write_raw(name):
        with open(os.path.join(os.fsencode(source), name), "wb") as stream:
            stream.write(b"remove me")

    try:
        write_raw(raw_name)
    except OSError as error:
        if error.errno != errno.EILSEQ:
            raise
        # APFS requires UTF-8 names. Exercise the same import and diff there.
        raw_name = "raw-π".encode()
        write_raw(raw_name)

    database = tmp_path / "cas.sqlite"
    old_root = Vfs.import_dir(Cas.sqlite(database), source).root
    old = Vfs(Cas.sqlite(database), old_root)
    assert old.lookup(b"") == Value([3, old_root])
    assert old.lookup(b"absent") is None
    assert old.lookup(b"pointer") == Value([2, b"sub/run"])
    assert old.lookup(b"pointer/child") is None
    assert old.lookup(b"sub/run").to_native()[::2] == [1, 14]
    assert old.list(b"empty") == []
    page = old.list(b"", limit=2)
    assert page == [(name, old.lookup(name)) for name in (b"empty", b"pointer")]
    assert [name for name, _ in old.list(b"", after=page[-1][0])] == [raw_name, b"sub"]

    os.unlink(os.path.join(os.fsencode(source), raw_name))
    executable.write_bytes(b"new")
    (source / "sub" / "added").write_bytes(b"addition")
    new = Vfs.import_dir(Cas.sqlite(database), source)
    assert new.root != old_root
    assert old.read(b"sub/run") == b"original\x00bytes"
    assert new.read(b"sub/run") == b"new"
    assert old.diff(new) == [
        (raw_name, None),
        (b"sub/added", new.lookup(b"sub/added")),
        (b"sub/run", new.lookup(b"sub/run")),
    ]
    assert old.diff(old) == []


@pytest.mark.skipif(os.name != "posix", reason="Unix directory import")
def test_import_refuses_special_files_and_missing_evidence_is_an_error(tmp_path):
    os.mkfifo(tmp_path / "pipe")
    with pytest.raises(UnsupportedError):
        Vfs.import_dir(Cas.memory(), tmp_path)
    (tmp_path / "pipe").unlink()
    root = Vfs.import_dir(Cas.memory(), tmp_path).root
    with pytest.raises(StoreError):
        Vfs(Cas.memory(), root).lookup(b"missing")
