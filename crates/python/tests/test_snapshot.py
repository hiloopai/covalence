"""Transfer directory snapshots through native stores and Python block clients."""

import os
import stat
from collections.abc import Callable
from pathlib import Path

import pytest
from covalence import Cas, Cid, DeniedError, IntegrityError, StoreError, Value
from covalence.cas import export_snapshot, import_snapshot

pytestmark = pytest.mark.skipif(os.name != "posix", reason="Unix directory operations")


class Client:
    """Store only raw blocks, with no native Cas or typed record operations."""

    def __init__(self) -> None:
        self.blocks: dict[Cid, bytes] = {}

    def put(self, data: bytes) -> Cid:
        key = Cid.of(data)
        self.blocks[key] = data
        return key

    def get(self, key: Cid) -> bytes | None:
        assert key.codec.name == "raw"
        return self.blocks.get(key)


def test_snapshot_round_trip(
    tmp_path: Path, local_cas_factory: Callable[[], Cas]
) -> None:
    source = tmp_path / "source"
    (source / "sub").mkdir(parents=True)
    (source / "empty").mkdir()
    payload = b"\x00\xff\r\n"
    (source / "sub" / "data").write_bytes(payload)
    (source / "sub" / "data").chmod(0o700)

    store = local_cas_factory()
    root = import_snapshot(store, source)
    empty = Value(["covalence.fs.dir.v1", 0, []])
    sub = Value(["covalence.fs.dir.v1", 0, [[b"data", 0, Cid.of(payload)]]])
    manifest = Value(
        ["covalence.fs.dir.v1", 0, [[b"empty", 1, empty.cid()], [b"sub", 1, sub.cid()]]]
    )
    assert root == manifest.cid()
    assert store.get(root.to_raw()) == manifest.encode()

    dest = tmp_path / "export"
    export_snapshot(store, root, dest)
    assert list((dest / "empty").iterdir()) == []
    file = dest / "sub" / "data"
    assert file.read_bytes() == payload
    assert stat.S_IMODE(file.stat().st_mode) == 0o644
    assert stat.S_IMODE(file.parent.stat().st_mode) == 0o755

    client = Client()
    assert import_snapshot(client, dest) == root
    file.write_bytes(b"edited")
    edited = import_snapshot(client, dest)
    assert edited != root
    with pytest.raises(FileExistsError):
        export_snapshot(client, root, dest)
    assert file.read_bytes() == b"edited"
    for cid, data in [(root, payload), (edited, b"edited")]:
        copy = tmp_path / str(cid)
        export_snapshot(client, cid, copy)
        assert (copy / "sub" / "data").read_bytes() == data


def test_exclusions_prune_exact_paths_before_reading(tmp_path: Path) -> None:
    source = tmp_path / "source"
    (source / "sub").mkdir(parents=True)
    outside = tmp_path / "outside"
    outside.write_bytes(b"private")
    (source / "sub" / "skip").symlink_to(outside)
    (source / "skip").write_bytes(b"keep")
    (source / "build").mkdir()
    (source / "build" / "large").write_bytes(b"too large")
    client = Client()
    with pytest.raises((ValueError, OSError)):
        import_snapshot(client, source)
    assert Cid.of(b"private") not in client.blocks
    for path in (
        "",
        "/skip",
        "sub/",
        "sub//skip",
        "./skip",
        "sub/../skip",
        r"sub\skip",
    ):
        with pytest.raises(ValueError, match="exclusion path"):
            import_snapshot(client, source, exclude=[path])
    with pytest.raises(TypeError):
        import_snapshot(client, source, exclude="skip")

    root = import_snapshot(
        client, source, exclude=iter(["sub/skip", "build"]), max_files=1, max_bytes=4
    )
    dest = tmp_path / "copy"
    export_snapshot(client, root, dest)
    assert sorted(p.name for p in dest.iterdir()) == ["skip", "sub"]
    assert (dest / "skip").read_bytes() == b"keep"
    assert list((dest / "sub").iterdir()) == []


def test_limits_apply_to_each_path_in_both_directions(tmp_path: Path) -> None:
    source = tmp_path / "source"
    (source / "sub").mkdir(parents=True)
    (source / "a").write_bytes(b"abc")
    (source / "sub" / "b").write_bytes(b"abc")
    client = Client()
    limits = {"max_entries": 3, "max_files": 2, "max_file_bytes": 3, "max_bytes": 6}
    root = import_snapshot(client, source, exclude=(), **limits)
    export_snapshot(client, root, tmp_path / "copy", **limits)
    for key, cap in limits.items():
        smaller = {**limits, key: cap - 1}
        with pytest.raises(ValueError):
            import_snapshot(client, source, exclude=(), **smaller)
        with pytest.raises(ValueError):
            export_snapshot(client, root, tmp_path / key, **smaller)
        assert not (tmp_path / key).exists()


@pytest.mark.parametrize("failure", ["wrong codec", "missing", "corrupt"])
def test_import_checks_receipts_and_readback(tmp_path: Path, failure: str) -> None:
    class Faulty(Client):
        def put(self, data: bytes) -> Cid:
            key = super().put(data)
            if failure == "wrong codec":
                return Cid.of(data, codec="drisl")
            if failure == "missing":
                del self.blocks[key]
            else:
                self.blocks[key] = b"other"
            return key

    (tmp_path / "file").write_bytes(b"data")
    with pytest.raises(IntegrityError):
        import_snapshot(Faulty(), tmp_path)


def test_import_checks_earlier_files_after_the_root_write(tmp_path: Path) -> None:
    class Evicting(Client):
        def put(self, data: bytes) -> Cid:
            self.blocks.clear()
            return super().put(data)

    (tmp_path / "file").write_bytes(b"")
    with pytest.raises(IntegrityError):
        import_snapshot(Evicting(), tmp_path)


def test_export_verifies_manifests_and_leaves(tmp_path: Path) -> None:
    client = Client()
    leaf = client.put(b"data")
    root = Value(["covalence.fs.dir.v1", 0, [[b"data", 0, leaf]]])
    client.blocks[root.cid().to_raw()] = Value(["covalence.fs.dir.v1", 0, []]).encode()
    with pytest.raises(IntegrityError):
        export_snapshot(client, root.cid(), tmp_path / "wrong-root")

    client.put(root.encode())
    client.blocks[leaf] = b"evil"
    with pytest.raises(IntegrityError):
        export_snapshot(client, root.cid(), tmp_path / "wrong-leaf")
    del client.blocks[leaf]
    with pytest.raises(StoreError):
        export_snapshot(client, root.cid(), tmp_path / "missing")
    assert list(tmp_path.iterdir()) == []


def test_destination_redirected_during_fetch_is_never_used(tmp_path: Path) -> None:
    dest = tmp_path / "out"
    outside = tmp_path / "outside"
    outside.mkdir(mode=0o700)

    class Redirecting(Client):
        def get(self, key: Cid) -> bytes | None:
            dest.symlink_to(outside, target_is_directory=True)
            return super().get(key)

    client = Redirecting()
    empty = Value(["covalence.fs.dir.v1", 0, []])
    client.put(empty.encode())
    with pytest.raises(FileExistsError):
        export_snapshot(client, empty.cid(), dest)
    assert stat.S_IMODE(outside.stat().st_mode) == 0o700


def test_valid_digest_cannot_authorize_path_traversal(tmp_path: Path) -> None:
    store = Cas.memory()
    leaf = store.put(b"escape")
    root = store.put_value(
        ["covalence.fs.dir.v1", 0, [[b"../outside", 0, leaf]]], profile="bdasl"
    )
    with pytest.raises(IntegrityError):
        export_snapshot(store, root, tmp_path / "copy")
    assert not (tmp_path / "outside").exists()


def test_client_errors_propagate_unchanged(tmp_path: Path) -> None:
    denied = DeniedError("refused")

    class Restricted(Client):
        def put(self, data: bytes) -> Cid:
            raise denied

        def get(self, key: Cid) -> bytes | None:
            raise denied

    client = Restricted()
    with pytest.raises(DeniedError) as write:
        import_snapshot(client, tmp_path)
    with pytest.raises(DeniedError) as read:
        export_snapshot(
            client, Value(["covalence.fs.dir.v1", 0, []]).cid(), tmp_path / "copy"
        )
    assert read.value is write.value is denied


def test_invalid_root_is_an_integrity_error(tmp_path: Path) -> None:
    for root in (
        Cid.of(b"raw"),
        Cid.of(b"sha", "sha256", "drisl"),
        Cid.from_parts("drisl", "blake3", b"short"),
    ):
        with pytest.raises(IntegrityError):
            export_snapshot(Client(), root, tmp_path / "copy")
