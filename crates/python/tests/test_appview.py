"""Projection contracts and golden keys at the installed wheel boundary."""

from dataclasses import replace
from typing import cast

import pytest
from covalence import Cid, Value
from covalence.appview import (
    Batch,
    Entry,
    Key,
    Revision,
    ViewDefinition,
    ViewIndex,
    encode_key,
    fold_revisions,
    view_digest,
)


@pytest.mark.parametrize(
    ("key", "hex_bytes"),
    [
        ((), ""),
        ((None,), "00"),
        ((False,), "028000000000000000"),
        ((True,), "028000000000000001"),
        ((-(2**63),), "020000000000000000"),
        ((-1,), "027fffffffffffffff"),
        ((0,), "028000000000000000"),
        ((1,), "028000000000000001"),
        ((2**63 - 1,), "02ffffffffffffffff"),
        (("",), "030000"),
        (("a",), "03610000"),
        (("a\x00b",), "036100ff620000"),
        (("é",), "03c3a90000"),
        (("a", None), "0361000000"),
        ((None, -1, "é"), "00027fffffffffffffff03c3a90000"),
    ],
)
def test_key_bytes(key: Key, hex_bytes: str) -> None:
    assert encode_key(key) == encode_key(iter(key)) == bytes.fromhex(hex_bytes)


def test_key_boundaries_and_order() -> None:
    for part in (3.5, b"a", ("a",), ["a"]):
        with pytest.raises(TypeError):
            encode_key(cast(Key, (part,)))
    parts = iter(cast(Key, (b"x", "unread")))
    with pytest.raises(TypeError):
        encode_key(parts)
    assert next(parts) == "unread"
    for n in (-(2**63) - 1, 2**63, 2**256):
        with pytest.raises(OverflowError):
            encode_key((n,))
    assert encode_key(["e\u0301"]) != encode_key(["é"])
    keys: list[Key] = [(), (None,), (-1,), (0,), ("",), ("a",), ("a", None), ("a\0",)]
    assert sorted(keys, key=encode_key) == keys


def test_predicates_are_conjunctive_and_present_is_literal() -> None:
    index = ViewIndex(
        ("missing", "meta.rank", "meta.title"),
        present=("meta.title",),
        non_null=("meta.rank",),
        null=("absent", "scalar.x"),
        truthy=("meta.title",),
    )
    meta = {"rank": -1, "title": "é"}
    doc = {"meta.title": None, "meta": meta, "scalar": 1}
    assert index.admits(doc)
    assert index.values(doc) == (bytes.fromhex("00027fffffffffffffff03c3a90000"),)
    assert index.admits({**doc, "meta": {**meta, "rank": 0}})
    for bad in (
        {"meta": meta},
        {**doc, "meta": {"title": "é"}},
        {**doc, "meta": {"rank": 1, "title": []}},
        {**doc, "meta": 1},
        {**doc, "scalar": {"x": False}},
    ):
        assert not index.admits(bad)
        assert index.values(bad) == ()


TAGS = ViewIndex(("tags", "meta.rank", "tags"), each="tags")
VIEW = ViewDefinition("cards", ("post",), {"tags": TAGS})
A = bytes.fromhex("036100000003610000")
NULL = bytes.fromhex("000000")


def test_query_and_expansion() -> None:
    with pytest.raises(ValueError, match="each"):
        ViewIndex(("id",), each="tags")
    for key in (("a", "a"), ("a", None, "a", None)):
        with pytest.raises(ValueError, match="length"):
            TAGS.encode(key)
    assert TAGS.encode(("a", None, "a")) == A
    for items in (["a", None, "a"], ("a", None, "a")):
        assert TAGS.values({"tags": items}) == (A, NULL, A)
    assert TAGS.values({"tags": []}) == ()
    assert replace(TAGS, truthy=("enabled",)).values({}) == ()
    for doc in ({}, {"tags": "a"}, {"tags": None}):
        with pytest.raises(TypeError, match="each"):
            TAGS.values(doc)
    assert ViewIndex(("meta.rank",)).values({"meta": 0}) == (b"\0",)


def test_project_and_verify_distinct_postings() -> None:
    view = replace(VIEW, present=("ok",), select=("meta", "tags", "optional"))
    assert view.project(None) is None
    assert view.project({}) is None
    assert view.project({"ok": None}) is None
    doc = view.project({"ok": False, "tags": ["a", None, "a"], "meta": None, "n": 9})
    assert doc == {"tags": ["a", None, "a"], "meta": None}
    assert doc is not None
    assert view.entries(None) == set()
    assert view.entries(doc) == {("tags", A), ("tags", NULL)}
    assert view.verify_entry("tags", A, doc)
    assert not view.verify_entry("tags", A[:-1], doc)
    assert not view.verify_entry("other", A, doc)
    assert not view.verify_entry("tags", A, {"tags": []})
    assert replace(VIEW, select=()).project(doc) == doc
    assert replace(VIEW, indexes={"x": TAGS, "y": TAGS}).entries({"tags": ["a"]}) == {
        ("x", A),
        ("y", A),
    }


def test_selection_must_cover_field_and_predicate_roots() -> None:
    with pytest.raises(ValueError, match="topics"):
        replace(VIEW, topics=())
    for index in (
        TAGS,
        ViewIndex(("tags",), present=("meta",)),
        ViewIndex(("tags",), non_null=("meta.x",)),
        ViewIndex(("tags",), null=("meta.y",)),
        ViewIndex(("tags",), truthy=("meta.z",)),
    ):
        with pytest.raises(ValueError, match="meta"):
            replace(VIEW, indexes={"i": index}, select=("tags",))
        replace(VIEW, indexes={"i": index}, select=("meta", "tags"))


def test_checkpoint_contract() -> None:
    assert VIEW.name == "cards@74bd703bcf33"
    assert replace(VIEW, text=("body",)).name == "cards@968639e82cd5"
    changed = replace(TAGS, each=None, truthy=("enabled",), present=("ok",))
    assert replace(VIEW, indexes={"tags": changed}).name == VIEW.name
    assert replace(VIEW, indexes={"tags": ViewIndex(("tags",))}).name != VIEW.name
    contract = {
        "id": "cards",
        "topics": ("post",),
        "indexes": {"tags": TAGS.fields},
        "present": ("ok",),
        "select": ("tags", "meta"),
        "reducer": 3,
    }
    assert replace(VIEW, present=("ok",), select=("tags", "meta"), reducer=3).name == (
        "cards@" + Value(contract).cid().digest.hex()[:12]
    )


def test_revisions_fall_back_in_batches_and_return_position_order() -> None:
    rows: list[Revision[str | None]] = [
        Revision(2, "a", "t", "skip"),
        Revision(3, "a", "t", "x"),
        Revision(4, "a", "t", "y"),
        Revision(5, "b", "t", "x"),
        Revision(6, "a", "other", "x"),
        Revision(7, "a", "t", None),
        Revision(8, "a", "t", None),
        Revision(9, "a", "t", "x"),
        Revision(10, "a", "t", "y"),
        Revision(11, "a", "t", "x"),
    ]
    rounds = []

    def group(event: str | None) -> str | None:
        assert event != "skip"
        return event

    def extract(batch: list[Revision[str | None]]) -> list[tuple[int, str] | None]:
        positions = [row.position for row in batch]
        rounds.append(positions)
        return [
            None if p == 11 else (2 if p in (9, 10) else p, f"p{p}") for p in positions
        ]

    assert fold_revisions(rows, {"a": 2}, group, extract) == [
        "p3",
        "p4",
        "p5",
        "p6",
        "p7",
        "p8",
    ]
    assert rounds == [[11, 10, 5, 6, 7, 8], [9, 4], [3]]


@pytest.mark.parametrize("origin", [-1, 0, 5])
def test_revisions_validate_origins(origin: int) -> None:
    with pytest.raises(ValueError, match="origin"):
        fold_revisions(
            [Revision(4, "a", "t", 0)], {}, lambda e: e, lambda batch: [(origin, "bad")]
        )


def test_revisions_validate_callback_results() -> None:
    rows = [Revision(4, "a", "t", 0), Revision(3, "a", "t", 0)]
    with pytest.raises(ValueError, match="one result"):
        fold_revisions(rows, {}, lambda e: e, lambda batch: [])
    assert fold_revisions(rows, {}, lambda e: e, lambda batch: [None]) == []
    assert fold_revisions(rows, {}, lambda e: e, lambda b: [(1, b[0].position)]) == [4]


def test_replay_digest() -> None:
    row = Entry(
        "a", 7, b"x", Cid.of(b"x", "sha256"), (("tag", bytes.fromhex("03780000")),)
    )
    empty = Entry("b", 0, b"", Cid.of(b"", "sha256"), ())
    assert (
        view_digest([row, empty])
        == view_digest([empty, row])
        == Cid("bafyreibzqwtlzg2s2fxw4ptnsxlglgerlcp7tymohicgpws4ld2fhz6bka")
    )
    for bad in (
        replace(row, revision=8),
        replace(row, value=b"y"),
        replace(row, indexes=()),
    ):
        assert view_digest([bad]) != view_digest([row])
    with pytest.raises(ValueError, match="duplicate"):
        view_digest([row, row])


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
