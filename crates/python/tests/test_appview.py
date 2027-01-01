"""Covalence projection vectors and failure cases at the installed boundary."""

from dataclasses import replace

import pytest
from covalence import Cid, IntegrityError
from covalence.appview import (
    Batch,
    Entry,
    Key,
    ViewDefinition,
    ViewIndex,
    encode_key,
    view_digest,
)


@pytest.mark.parametrize(
    ("key", "hex_bytes"),
    [
        ((), ""),
        ((-(2**63),), "010000000000000000"),
        ((-1,), "017fffffffffffffff"),
        ((0,), "018000000000000000"),
        ((2**63 - 1,), "01ffffffffffffffff"),
        (("",), "020000"),
        (("é\0",), "02c3a900ff0000"),
        ((b"",), "030000"),
        ((b"\0\xff",), "0300ffff0000"),
        (("a", b"\0", -3), "026100000300ff0000017ffffffffffffffd"),
    ],
)
def test_key_bytes(key: Key, hex_bytes: str) -> None:
    assert encode_key(key) == bytes.fromhex(hex_bytes)


def test_key_rejects_coercions() -> None:
    with pytest.raises(TypeError):
        encode_key((True,))
    for n in (-(2**63) - 1, 2**63):
        with pytest.raises(OverflowError):
            encode_key((n,))


TAGS = ViewIndex("tag", lambda key, value: [(tag, key) for tag in value.split()])
SIZE = ViewIndex("size", lambda key, value: [(len(value),)])
VIEW = ViewDefinition((TAGS, SIZE))
ROW = Entry(
    "a",
    7,
    b"x y x",
    Cid("bafkreigrgwe77dk23rpdvr6wdnk7s7cmh76iremyqvnodcprspubnlvyfu"),
    (
        ("size", bytes.fromhex("018000000000000005")),
        ("tag", bytes.fromhex("0378000002610000")),
        ("tag", bytes.fromhex("0379000002610000")),
    ),
)
EMPTY = Entry(
    "z",
    2,
    b"",
    Cid("bafkreihdwdcefgh4dqkjv67uzcmw7ojee6xedzdetojuzjevtenxquvyku"),
    (("size", bytes.fromhex("018000000000000000")),),
)


def test_entries_and_digest_ignore_input_and_declaration_order() -> None:
    rows = {"z": (2, b""), "a": (7, b"x y x")}
    assert VIEW.entries(rows) == (ROW, EMPTY)
    assert ViewDefinition((SIZE, TAGS)).entries(rows) == (ROW, EMPTY)
    VIEW.verify_entry(ROW, key="a", revision=7, cid=ROW.cid)
    assert (
        view_digest([EMPTY, ROW])
        == view_digest([ROW, EMPTY])
        == Cid("bafyreicxyiceedee6puy5bhm2bjpjm2dxfwlwvtvs6hgaruc4kdh5ujl6i")
    )
    with pytest.raises(ValueError, match="duplicate"):
        view_digest([ROW, ROW])


@pytest.mark.parametrize(
    "bad",
    [
        replace(ROW, key="b"),
        replace(ROW, revision=6),
        replace(ROW, value=b"y x y"),
        replace(ROW, cid=EMPTY.cid),
        replace(ROW, value=EMPTY.value, cid=EMPTY.cid, indexes=EMPTY.indexes),
        replace(ROW, indexes=ROW.indexes[1:]),
        replace(ROW, indexes=ROW.indexes + ROW.indexes[-1:]),
        replace(ROW, indexes=ROW.indexes + (("unknown", b""),)),
        replace(ROW, indexes=ROW.indexes[::-1]),
        replace(ROW, indexes=(("size", b"x"), *ROW.indexes[1:])),
    ],
)
def test_verify_entry_checks_independent_anchor_and_all_postings(bad: Entry) -> None:
    with pytest.raises(IntegrityError):
        VIEW.verify_entry(bad, key="a", revision=7, cid=ROW.cid)
    assert view_digest([bad]) != view_digest([ROW])


def test_explicit_codecs_are_used_for_emission_and_verification() -> None:
    view = ViewDefinition(
        (SIZE,),
        encode=lambda key: str(key[0]).encode(),
        identify=lambda value: Cid.of(value, "blake3"),
    )
    (entry,) = view.entries({"a": (2, b"x")})
    assert entry.indexes == (("size", b"1"),)
    view.verify_entry(entry, key="a", revision=2, cid=Cid.of(b"x", "blake3"))
    with pytest.raises(ValueError, match="unique"):
        ViewDefinition((SIZE, SIZE))


Rows = dict[str, bytes | None]


def test_fold_batches_reads_and_emits_net_replacements() -> None:
    batch = Batch([(2, ["z", "b", "b"]), (4, ["b", "a"]), (9, ["z", "b"])])
    assert batch.dependencies == ("a", "b", "z")
    initial: Rows = {"z": b"old", "a": None, "b": b"0"}
    seen: list[tuple[int, Rows]] = []

    def apply(position: int, rows: Rows) -> Rows:
        seen.append((position, rows))
        if position == 2:
            return {"b": b"1", "z": None}
        if position == 4:
            return {"a": rows["b"], "b": b"2"}
        return {"b": b"0"}

    assert batch.fold(initial, apply) == [("a", None, b"1"), ("z", b"old", None)]
    assert seen == [
        (2, {"b": b"0", "z": b"old"}),
        (4, {"a": None, "b": b"1"}),
        (9, {"b": b"2", "z": None}),
    ]
    assert initial == {"z": b"old", "a": None, "b": b"0"}
    assert Batch([]).fold({}, apply) == []


def test_batch_fails_closed_on_invalid_inputs() -> None:
    for position in (0, 1):
        with pytest.raises(ValueError, match="order"):
            Batch([(1, []), (position, [])])
    with pytest.raises(ValueError):
        Batch([(True, [])])
    batch = Batch([(1, ["a"]), (3, ["b"])])
    with pytest.raises(ValueError, match="dependencies"):
        batch.fold({"a": None}, lambda n, rows: {})
    with pytest.raises(ValueError, match="dependencies"):
        batch.fold({"a": None, "b": None, "c": None}, lambda n, rows: {})
    with pytest.raises(ValueError, match="undeclared"):
        batch.fold({"a": None, "b": None}, lambda n, rows: {"b": b"outside"})


def test_reducer_exception_preserves_snapshot_and_original_error() -> None:
    initial: Rows = {"a": b"original"}
    batch = Batch([(1, ["a"]), (2, ["a"])])
    error = RuntimeError("invalid event")

    def fail(position: int, rows: Rows) -> Rows:
        if position == 1:
            return {"a": b"partial"}
        assert rows["a"] == b"partial"
        raise error

    with pytest.raises(RuntimeError) as raised:
        batch.fold(initial, fail)
    assert raised.value is error
    assert batch.fold(initial, lambda n, rows: {}) == []
    assert initial == {"a": b"original"}
