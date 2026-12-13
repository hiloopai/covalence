"""Acceptance tests for the installed wheel; run from outside the source tree."""

import base64
import copy
import hashlib
import importlib.resources
import io
import math
import os
import pathlib
import socket
import sqlite3
import sys
import threading
import uuid
from collections import UserDict
from pathlib import Path

import unittest

import pytest
from covalence import (
    Blob,
    BlobFact,
    Cas,
    Cid,
    Codec,
    DeniedError,
    Error,
    Fact,
    Hash,
    IntegrityError,
    Kv,
    SchemaError,
    StoreError,
    UnavailableError,
    UnsupportedError,
    Value,
)

from .http_helpers import MultipartFailureS3, ResetConnection

MAX_DEPTH = 126
EMPTY_BLAKE3 = "bafkr4ifpcne3t5pzugtkaqcn5i3nzskjtpfslsnnyejlpte2spfoihzsmi"


class TestInstalledWheel:
    def test_type_information_is_packaged(self) -> None:
        stub = (
            importlib.resources.files("covalence")
            .joinpath("_native.pyi")
            .read_text(encoding="utf-8")
        )
        for name in (
            "class Cid:",
            "class Codec:",
            "class Hash:",
            "def from_text(",
            "def of_file(",
            "class Value:",
            "def encode(self)",
            "class Kv:",
            "def s3(",
            "def exists(",
            "class Cas:",
            "def kv(",
            "def put_value(",
            "def put_file(",
            "def get_file(",
            "def has(",
            "def missing(",
            "class Blob:",
            "class BlobFact(Blob, Fact):",
        ):
            assert name in stub


class TestError:
    @pytest.mark.parametrize(
        "error, base",
        (
            (IntegrityError, ValueError),
            (SchemaError, ValueError),
            (StoreError, OSError),
            (UnsupportedError, NotImplementedError),
        ),
    )
    def test_classes(self, error, base) -> None:
        assert error.__mro__[1:3] == (Error, base)
        assert error.__module__ == "covalence"
        assert issubclass(error, Error)
        assert (Error.__module__, Error.__bases__) == ("covalence", (Exception,))

    def test_bad_input_is_not_a_covalence_error(self) -> None:
        with pytest.raises(ValueError) as raised:
            Cid("not a CID")
        assert not isinstance(raised.value, Error)


class TestValue:
    def test_cid_hashes_the_same_encoding_with_either_dasl_hash(self) -> None:
        value = Value({"parent": Cid.of(b"parent")})
        data = value.encode()
        assert value.cid() == value.cid(None) == value.cid("blake3")
        assert value.cid() == Cid.of(data, codec="drisl")
        sha = Cid.from_parts("drisl", "sha256", hashlib.sha256(data).digest())
        assert value.cid("sha256") == value.cid(hash=Hash("sha2-256")) == sha
        assert value.cid("sha2-256") == sha

    @pytest.mark.parametrize("hash", ("sha1", "sha512", "sha3_256", "unknown", Hash.from_code(99)))
    def test_cid_rejects_non_dasl_hashes(self, hash) -> None:
        with pytest.raises(ValueError):
            Value(None).cid(hash)

    def test_all_value_kinds_and_known_wire_encodings(self) -> None:
        vectors = [
            (None, "null", "f6"),
            (False, "bool", "f4"),
            (True, "bool", "f5"),
            (0, "integer", "00"),
            (23, "integer", "17"),
            (24, "integer", "1818"),
            (255, "integer", "18ff"),
            (256, "integer", "190100"),
            (65535, "integer", "19ffff"),
            (65536, "integer", "1a00010000"),
            (2**32, "integer", "1b0000000100000000"),
            (2**63 - 1, "integer", "1b7fffffffffffffff"),
            (-1, "integer", "20"),
            (-24, "integer", "37"),
            (-25, "integer", "3818"),
            (-(2**63), "integer", "3b7fffffffffffffff"),
            (b"", "bytes", "40"),
            (b"\x00\xff", "bytes", "4200ff"),
            ("", "string", "60"),
            ("é", "string", "62c3a9"),
            ("e\u0301", "string", "6365cc81"),
            ([], "list", "80"),
            ([1, True, None], "list", "8301f5f6"),
            ({}, "map", "a0"),
            ({"aa": 3, "b": 2, "a": 1}, "map", "a361610161620262616103"),
        ]
        for native, kind, wire in vectors:
            expected = bytes.fromhex(wire)
            value = Value(native)
            assert value.kind == kind
            assert value.to_native() == native
            assert type(value.to_native()) is type(native)
            assert value.encode() == expected
            decoded = Value.decode(expected)
            assert decoded == value
            assert decoded.kind == kind
            assert decoded.to_native() == native
            assert type(decoded.to_native()) is type(native)

    def test_tuples_become_lists_and_nested_values_are_accepted(self) -> None:
        value = Value({"tuple": (Value(1), Value([2, 3]))})
        assert value.to_native() == {"tuple": [1, [2, 3]]}
        assert Value.decode(value.encode()) == value

    def test_equality_and_hashing_follow_the_data_model(self) -> None:
        cid = Cid.of(b"x", "blake3", "drisl")
        assert Value({"a": [1, cid]}) == Value({"a": (Value(1), cid)})
        assert Value.from_json('{"a":1}') == Value.decode(Value({"a": 1}).encode())
        for left, right in ((0, False), (b"a", "a"), ([], {}), (cid, cid.to_raw())):
            assert Value(left) != Value(right)
        assert Value(1) != 1
        assert hash(Value({"a": [1, cid]})) == hash(Value({"a": (1, cid)}))
        assert {Value([1]): "present"}[Value((1,))] == "present"

    def test_repr_shows_the_value(self) -> None:
        cid = Cid.of(b"x")
        assert repr(Value({"a": [1, b"\x00"]})) == "Value({'a': [1, b'\\x00']})"
        assert repr(Value(cid)) == f"Value(Cid('{cid}'))"

    @pytest.mark.parametrize("number", (1.5, 0.0, -0.0, math.inf, math.nan))
    def test_floats_raise_value_error(self, number) -> None:
        pytest.raises(ValueError, Value, number)
        pytest.raises(ValueError, Value.decode, bytes.fromhex("fb3ff8000000000000"))
        assert Value(False).encode() != Value(0).encode()

    @pytest.mark.parametrize("number", (-(2**63) - 1, 2**63, -(2**200), 2**200))
    def test_integers_outside_i64_raise_value_error(self, number) -> None:
        pytest.raises(ValueError, Value, number)
        for data in ("1b8000000000000000", "3b8000000000000000", "1bffffffffffffffff"):
            pytest.raises(ValueError, Value.decode, bytes.fromhex(data))

    def test_python_inputs_and_outputs_do_not_alias(self) -> None:
        original = {"items": [bytearray(b"before"), {"number": 1}]}
        value = Value(original)
        original["items"][0][:] = b"after!"
        original["items"][1]["number"] = 9
        original["items"].append(None)
        expected = {"items": [b"before", {"number": 1}]}
        assert value.to_native() == expected
        output = value.to_native()
        output["items"][1]["number"] = 2
        output["items"].append(False)
        assert value.to_native() == expected

    @pytest.mark.parametrize(
        "obj, attribute, replacement",
        (
            (Value(None), "kind", "integer"),
            (Cid.of(b"x"), "codec", Codec("dag-cbor")),
        ),
    )
    def test_frozen_objects_cannot_change_or_gain_attributes(
        self, obj, attribute, replacement
    ) -> None:
        with pytest.raises(AttributeError):
            setattr(obj, attribute, replacement)
        with pytest.raises(AttributeError):
            obj.extra = True

    def test_unsupported_types_and_protocols_are_not_coerced(self) -> None:
        class Iterable:
            def __iter__(self):
                raise AssertionError("user iteration must not run")

        class ByteCoercion:
            def __bytes__(self):
                raise AssertionError("user bytes conversion must not run")

        for value in (object(), {1, 2}, UserDict({"x": 1}), Iterable(), ByteCoercion()):
            with pytest.raises(TypeError) as raised:
                Value(value)
            assert type(value).__name__ in str(raised.value)
        for value in ({1: "x"}, {True: "x"}, {b"x": 1}):
            with pytest.raises(TypeError):
                Value(value)
        with pytest.raises(UnicodeEncodeError):
            Value("\ud800")


class TestLink:
    @pytest.mark.parametrize("hash", ("sha256", "blake3"))
    @pytest.mark.parametrize("codec", ("raw", "drisl"))
    def test_dasl_links_round_trip(self, hash, codec) -> None:
        cid = Cid.of(b"x", hash, codec)
        assert Value.decode(Value(cid).encode()).to_native() == cid
        assert Value.from_json(Value(cid).to_json()).to_native() == cid

    @pytest.mark.parametrize(
        "binary",
        (
            bytes.fromhex("01551114") + b"\x00" * 20,
            bytes.fromhex("1220") + hashlib.sha256(b"x").digest(),
            bytes.fromhex("01701220") + hashlib.sha256(b"x").digest(),
            bytes.fromhex("01551340") + b"\x00" * 64,
        ),
    )
    def test_other_links_are_rejected(self, binary) -> None:
        pytest.raises(
            ValueError,
            Value.decode,
            bytes.fromhex("81d82a58") + bytes([len(binary) + 1, 0]) + binary,
        )
        text = "b" + base64.b32encode(binary).decode("ascii").lower().rstrip("=")
        pytest.raises(ValueError, Value.from_json, '[{"$link":"' + text + '"}]')
        if binary[0] == 1:
            pytest.raises(ValueError, Value, Cid.from_bytes(binary))

    def test_links_are_leaves_and_never_fetch_target_data(self) -> None:
        cid = Cid.of(b"not valid CBOR", "sha256", "drisl")
        wire = Value(cid).encode()
        assert wire == bytes.fromhex("d82a582500") + bytes(cid)
        value = Value({"items": [cid, {"again": cid}]})
        assert value.links() == [cid, cid]
        assert Value(cid).kind == "link"
        assert Value.decode(wire).to_native() == cid
        pytest.raises(
            ValueError, Value.decode, bytes.fromhex("d82a582600") + bytes(cid) + b"\x00"
        )


class TestCid:
    def test_cid_matches_independent_header_hash_and_base32(self) -> None:
        digest = hashlib.sha256(b"hello").digest()
        binary = bytes.fromhex("01551220") + digest
        text = "b" + base64.b32encode(binary).decode("ascii").lower().rstrip("=")
        cid = Cid.of(b"hello", "sha256")
        assert bytes(cid) == binary
        assert str(cid) == text
        assert repr(cid) == f"Cid('{text}')"
        assert (cid.codec, cid.hash, cid.digest) == (
            Codec("raw"),
            Hash("sha256"),
            digest,
        )
        assert Cid(text) == cid
        assert Cid(binary) == cid
        assert Cid(bytearray(binary)) == cid
        assert Cid.from_text(text) == cid
        assert Cid.from_bytes(binary) == cid
        for operation, wrong in (
            (Cid.from_text, binary),
            (Cid.from_bytes, text),
            (Cid, 1),
        ):
            with pytest.raises(TypeError):
                operation(wrong)
        pytest.raises(ValueError, Cid, text.upper())
        pytest.raises(ValueError, Cid, "b" + text[1:].upper())
        assert hash(Cid(text)) == hash(cid)
        assert {cid: "present"}[Cid.from_bytes(binary)] == "present"

    @pytest.mark.parametrize(
        "binary",
        (
            bytes.fromhex("01551114") + b"\x00" * 20,
            bytes.fromhex("01550003") + b"abc",
            bytes.fromhex("01550000"),
            bytes.fromhex("0155f00104") + b"abcd",
            bytes.fromhex("01701220") + b"\x00" * 32,
            bytes.fromhex("01551340") + b"\x00" * 64,
        ),
    )
    def test_any_cid_with_a_short_digest_is_accepted(self, binary) -> None:
        text = "b" + base64.b32encode(binary).decode("ascii").lower().rstrip("=")
        assert bytes(Cid.from_bytes(binary)) == binary
        assert str(Cid(text)) == text
        long = bytes.fromhex("01551341") + b"\x00" * 65
        pytest.raises(ValueError, Cid.from_bytes, long)

    def test_cid_v0_and_malformed_input(self) -> None:
        v0 = bytes.fromhex("1220") + hashlib.sha256(b"x").digest()
        valid = bytes(Cid.of(b"x", "sha256"))
        for malformed in (
            b"",
            b"\x01",
            v0,
            valid[:-1],
            valid + b"\x00",
            b"\x81\x00" + valid[1:],
        ):
            pytest.raises(ValueError, Cid.from_bytes, malformed)
        text = str(Cid.of(b"x", "sha256"))
        v0_text = "QmRN6wdp1S2A5EtjW9A3M1vKSBuQQGcgvuhoMUoEz4iiT5"
        for malformed in (
            "not a CID",
            "",
            "b",
            text + "a",
            text + "=",
            "/ipfs/" + text,
            "z" + text[1:],
            v0_text,
        ):
            pytest.raises(ValueError, Cid, malformed)


class TestCode:
    @pytest.mark.parametrize(
        "name, code",
        (
            ("sha1", 0x11),
            ("sha256", 0x12),
            ("sha512", 0x13),
            ("sha3_256", 0x16),
            ("blake3", 0x1E),
        ),
    )
    def test_names_follow_hashlib_and_multicodec(self, name, code) -> None:
        assert (Hash(name).name, Hash(name).code) == (name, code)
        assert Hash.from_code(code) == Hash(name)
        assert Hash("sha2-256") == Hash("sha256")
        assert Hash("sha3-256") == Hash("sha3_256")
        for name, code in (("raw", 0x55), ("dag-cbor", 0x71), ("git-raw", 0x78)):
            assert (Codec(name).name, Codec(name).code) == (name, code)
        assert Codec("drisl") == Codec("dag-cbor")
        assert (str(Hash("sha256")), repr(Codec("raw"))) == ("sha256", "Codec('raw')")
        unknown = Codec.from_code(0x70)
        assert (unknown.name, unknown.code, repr(unknown)) == (
            None,
            112,
            "Codec.from_code(0x70)",
        )
        assert len({Hash("sha256"), Hash("sha2-256")}) == 1

    @pytest.mark.parametrize(
        "operation, value",
        (
            (Hash, "md5"),
            (Hash, "SHA256"),
            (Codec, "dag-pb"),
            (Hash.from_code, 1 << 63),
        ),
    )
    def test_bad_names_and_codes(self, operation, value) -> None:
        pytest.raises(ValueError, operation, value)
        for operation in (Hash, Codec):
            with pytest.raises(TypeError):
                operation(0x12)


class TestCidOf:
    def test_known_vectors(self) -> None:
        assert str(Cid.of(b"")) == EMPTY_BLAKE3
        assert Cid.of(b"").digest == bytes.fromhex(
            "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262"
        )
        for name in ("sha1", "sha256", "sha512", "sha3_256"):
            assert Cid.of(b"hello", name).digest == hashlib.new(name, b"hello").digest()
        assert bytes(Cid.of(b"", Hash("sha512")))[:4] == bytes.fromhex("01551340")
        assert str(Cid.of(b"", "blake3", "drisl")).startswith("bafyr4i")
        assert Cid.of(bytearray(b"x")) == Cid.of(b"x")

    def test_parts_match_and_to_raw(self) -> None:
        digest = hashlib.sha256(b"x").digest()
        cid = Cid.from_parts("dag-cbor", Hash("sha256"), digest)
        assert cid == Cid.of(b"x", "sha256", Codec("dag-cbor"))
        match cid:
            case Cid(codec, hash, found):
                assert (codec.name, hash.name, found) == ("dag-cbor", "sha256", digest)
            case _:
                pytest.fail("no match")
        assert cid.to_raw() == Cid.of(b"x", "sha256")

    def test_bad_parts_and_hashes(self) -> None:
        pytest.raises(ValueError, Cid.from_parts, "raw", "sha256", bytes(65))
        pytest.raises(ValueError, Cid.from_parts, "raw", "md5", bytes(16))
        cid = Cid.from_parts(Codec.from_code(0x70), Hash.from_code(0x11), bytes(20))
        assert (cid.codec.code, cid.hash.name) == (112, "sha1")
        with pytest.raises(UnsupportedError):
            Cid.of(b"x", Hash.from_code(0xB220))
        for args in ((0x55, "sha256", bytes(32)), ("raw", 0x12, bytes(32))):
            with pytest.raises(TypeError):
                Cid.from_parts(*args)
        for code in (1 << 64, -1):
            with pytest.raises(OverflowError):
                Hash.from_code(code)


class TestBuffer:
    def test_bytearray_inputs_are_snapshots(self) -> None:
        cid = Cid.of(b"original", "sha256")
        assert Cid.from_bytes(bytearray(bytes(cid))) == cid
        assert Cid.from_parts("raw", "sha256", bytearray(cid.digest)) == cid
        original = bytearray(b"original")
        value = Value(original)
        original[:] = b"mutated!"
        assert value.to_native() == b"original"
        original = bytearray(Value({"bytes": b"original"}).encode())
        value = Value.decode(original)
        original[:] = b"\x00" * len(original)
        assert value.to_native() == {"bytes": b"original"}

    def test_memoryview_is_not_accepted(self) -> None:
        view = memoryview(bytes(Cid.of(b"x")))
        for operation in (Value, Value.decode, Cid, Cid.from_bytes, Cid.of):
            with pytest.raises(TypeError):
                operation(view)

    def test_subclass_overrides_cannot_replace_data(self) -> None:
        class LyingBytes(bytes):
            def __len__(self):
                return 0

            def __bytes__(self):
                raise AssertionError("bytes override must not be called")

        class HostileBytearray(bytearray):
            def __len__(self):
                raise AssertionError("length override must not be called")

            def __bytes__(self):
                raise AssertionError("bytes override must not be called")

            def __buffer__(self, flags):
                raise AssertionError("buffer override must not be called")

        for constructor in (LyingBytes, HostileBytearray):
            value = constructor(b"payload")
            assert Value(value).to_native() == b"payload"
            assert Cid.of(value) == Cid.of(b"payload")
            assert Value.decode(constructor(b"\xf6")).to_native() is None


class TestResource:
    def test_size_and_item_count_are_not_limited(self) -> None:
        large = b"x" * (16 * 1024 * 1024 + 1)
        wire = Value(large).encode()
        assert Value.decode(wire).to_native() == large
        assert Cid.of(large, "sha256").digest == hashlib.sha256(large).digest()
        items = [None] * 1_000_001
        assert Value.decode(Value(items).encode()).to_native() == items
        assert Value.from_json(Value(items).to_json()).to_native() == items

    def test_deep_nesting_raises_instead_of_overflowing_the_stack(self) -> None:
        cyclic_list = []
        cyclic_list.append(cyclic_list)
        cyclic_map = {}
        cyclic_map["self"] = cyclic_map
        deep = None
        for _ in range(100_000):
            deep = [deep]
        for value in (cyclic_list, cyclic_map, deep):
            pytest.raises(ValueError, Value, value)
        wire = b"\x81" * MAX_DEPTH + b"\xf6"
        value = Value.decode(wire)
        assert value.encode() == wire
        for depth in (MAX_DEPTH + 1, 100_000):
            pytest.raises(ValueError, Value.decode, b"\x81" * depth + b"\xf6")
        inner = Value.decode(wire[1:])
        assert Value([inner]).encode() == wire
        pytest.raises(ValueError, Value, [value])
        pytest.raises(ValueError, Value, [value.to_native()])
        pytest.raises(ValueError, Value.from_json, "[" * 100_000 + "]" * 100_000)

    @pytest.mark.parametrize(
        "data",
        (
            b"",
            bytes.fromhex("1817"),
            bytes.fromhex("f6f6"),
            bytes.fromhex("61ff"),
            bytes.fromhex("a2616101616102"),
            bytes.fromhex("a262616101616202"),
            bytes.fromhex("9fff"),
            bytes.fromhex("f93e00"),
            bytes.fromhex("fb8000000000000000"),
            bytes.fromhex("fb7ff0000000000000"),
            bytes.fromhex("d82af6"),
        ),
    )
    def test_malformed_cbor_raises_value_error(self, data) -> None:
        pytest.raises(ValueError, Value.decode, data)
        wire = Value({"some": ["nested", 1_000_000]}).encode()
        for length in range(len(wire)):
            pytest.raises(ValueError, Value.decode, wire[:length])


class TestJson:
    def test_atproto_wrappers_and_plain_values(self) -> None:
        cid = Cid.of(b"payload")
        native = {
            "$type": "org.example.record",
            "link": cid,
            "bytes": b"\x00\xff",
            "items": [None, True, "é", 42],
        }
        json = Value(native).to_json()
        assert '"$bytes":"AP8"' in json
        assert '"$link":"' + str(cid) + '"' in json
        assert Value.from_json(json).to_native() == native
        assert Value.from_json('{"$bytes":""}').to_native() == b""
        assert Value({"aa": 1, "b": 2}).to_json() == '{"b":2,"aa":1}'

    @pytest.mark.parametrize("number", (-(2**63), 2**63 - 1))
    def test_numbers(self, number) -> None:
        assert Value.from_json(Value(number).to_json()).to_native() == number
        assert Value.from_json("1").kind == "integer"
        for text in (
            "1.5",
            "1e0",
            "-0",
            "-0.0",
            "1e10000",
            "9223372036854775808",
            "18446744073709551616",
        ):
            pytest.raises(ValueError, Value.from_json, text)

    def test_reserved_keys_and_bad_input(self) -> None:
        cid = Cid.of(b"x", "sha256")
        for native in (
            {"$bytes": "AA"},
            {"$link": str(cid)},
            {"$bytes": "AA", "extra": 1},
        ):
            assert Value.decode(Value(native).encode()).to_native() == native
            pytest.raises(ValueError, Value(native).to_json)
        for text in (
            '{"$link":null}',
            '{"$bytes":42}',
            '{"$bytes":"__8"}',
            '{"$bytes":"A==="}',
            '{"$bytes":"AP8="}',
            '{"$bytes":"AA","extra":1}',
            '{"a":1,"a":2}',
            '{"a":1,"\\u0061":2}',
            '{"a":1} null',
            '"\\ud800"',
        ):
            pytest.raises(ValueError, Value.from_json, text)


class TestKv:
    def test_put_and_get(self) -> None:
        kv = Kv.memory()
        assert kv.get(b"a") is None
        assert not kv.exists(b"a")
        kv.put(b"a", b"one")
        assert kv.exists(bytearray(b"a"))
        kv.put(bytearray(b"a"), bytearray(b"two"))
        assert kv.get(b"a") == b"two"
        for key in (b"", b"\xff", b"a//b"):
            kv.put(key, key)
            assert kv.get(key) == key

    def test_inputs_are_snapshots(self) -> None:
        kv = Kv.memory()
        value = bytearray(b"one")
        kv.put(b"a", value)
        value[:] = b"two"
        assert kv.get(b"a") == b"one"

    def test_bad_arguments_raise_type_error(self) -> None:
        kv = Kv.memory()
        with pytest.raises(TypeError):
            kv.get("a")
        with pytest.raises(TypeError):
            kv.put(b"a", "one")
        with pytest.raises(TypeError):
            Kv()


@pytest.mark.usefixtures("s3_server")
class TestS3:

    def test_upload_budget_preflight_and_release(self, s3_server) -> None:
        os.environ.update(AWS_ACCESS_KEY_ID="key", AWS_SECRET_ACCESS_KEY="secret")
        for limit in (-1, 1 << 64):
            with pytest.raises(OverflowError):
                Kv.s3("bucket", region="us-east-1", upload_buffer_bytes=limit)
        zero = Kv.s3("bucket", region="us-east-1", upload_buffer_bytes=0)
        with pytest.raises(StoreError, match="1 buffer bytes; 0 available"):
            zero.put(b"rejected", b"x")
        assert s3_server.requests == []
        zero.put(b"empty", b"")
        assert s3_server.objects == {"/bucket/empty": b""}

        kv = Kv.s3(
            "bucket", region="us-east-1", concurrency=1, upload_buffer_bytes=7 << 20
        )
        cas = Cas.kv(kv)
        s3_server.requests.clear()

        def unread():
            pytest.fail("budget admission must precede upload source reads")
            yield b""

        with pytest.raises(StoreError, match="8388608 buffer bytes; 7340032 available"):
            cas.put_from(Cid.of(b"unused"), unread(), 9 << 20)
        assert s3_server.requests == []

        # The same native store remains usable after digest and HTTP failures.
        one = Kv.s3("bucket", region="us-east-1", upload_buffer_bytes=1)
        checked = Cas.kv(one)
        with pytest.raises(IntegrityError):
            checked.put_from(Cid.of(b"x"), iter([b"y"]), 1)
        s3_server.denied.add("PUT")
        with pytest.raises(DeniedError):
            one.put(b"failed", b"x")
        s3_server.denied.clear()
        one.put(b"success", b"x")
        one.put(b"success-again", b"x")
        # Upload admission does not constrain ranged reads.
        assert zero.get(b"success") == b"x"

    @pytest.mark.parametrize(
        "status, codes, body, error, attempts",
        [
            (403, [], b"", DeniedError, 1),
            (403, ["NoSuchKey"], b"", DeniedError, 1),
            (503, [], b"<Error><Code>SlowDown</Code></Error>", UnavailableError, 4),
            (404, ["NoSuchBucket"], b"", StoreError, 1),
            (
                404,
                ["NoSuchBucket"],
                b"<Error><Code>NoSuchKey</Code></Error>",
                StoreError,
                1,
            ),
            (404, ["NoSuchKey", "AccessDenied"], b"", StoreError, 1),
        ],
    )
    def test_read_failure_through_kv_and_kvcas(
        self, s3_server, status, codes, body, error, attempts
    ) -> None:
        os.environ.update(AWS_ACCESS_KEY_ID="key", AWS_SECRET_ACCESS_KEY="secret")
        kv = Kv.s3("bucket", region="us-east-1")
        cid, sink = Cid.of(b"unread"), io.BytesIO()
        s3_server.failure = (status, codes, body)
        plain, compressed = Cas.kv(kv), Cas.kv(kv, compression="gzip")
        for method, read in [
            ("GET", lambda: kv.get(b"key")),
            ("HEAD", lambda: plain.missing([cid])),
            ("GET", lambda: compressed.get_to(cid, sink, max_bytes=32)),
        ]:
            s3_server.requests.clear()
            with pytest.raises(StoreError) as raised:
                read()
            assert type(raised.value) is error
            if error is DeniedError:
                assert isinstance(raised.value, PermissionError)
            if error is UnavailableError:
                assert isinstance(raised.value, ConnectionError)
            assert isinstance(raised.value, OSError) and isinstance(raised.value, Error)
            assert [request[0] for request in s3_server.requests] == [method] * attempts
        assert sink.getvalue() == b""

    @pytest.mark.parametrize("body", [b"", b"<Error><Code>NoSuchBucket</Code></Error>"])
    def test_head_hint_and_get_absence(self, s3_server, body) -> None:
        os.environ.update(AWS_ACCESS_KEY_ID="key", AWS_SECRET_ACCESS_KEY="secret")
        kv = Kv.s3("bucket", region="us-east-1")
        cid = Cid.of(b"missing")
        cas = Cas.kv(kv)
        s3_server.failure = (404, [], body)
        assert not kv.exists(b"key")
        assert not cas.has(cid)
        assert cas.missing([cid]) == [cid]
        with pytest.raises(StoreError) as raised:
            kv.get(b"key")
        assert type(raised.value) is StoreError
        s3_server.failure = None  # AWS-shaped GET with a NoSuchKey XML body.
        assert kv.get(b"key") is None
        assert [r[0] for r in s3_server.requests] == ["HEAD"] * 3 + ["GET"] * 2

    # Linux refuses a connection to a bound socket that is not listening;
    # macOS drops it, so each retry would wait out the connect timeout.
    @pytest.mark.skipif(
        sys.platform == "darwin", reason="macOS drops, not refuses, the connection"
    )
    def test_refused_connection_through_kvcas(self, isolated_aws) -> None:
        with socket.socket() as bound:
            bound.bind(("127.0.0.1", 0))
            os.environ.update(
                AWS_ACCESS_KEY_ID="key",
                AWS_SECRET_ACCESS_KEY="secret",
                AWS_ENDPOINT_URL=f"http://127.0.0.1:{bound.getsockname()[1]}",
            )
            cas = Cas.kv(Kv.s3("bucket", region="us-east-1"))
            with pytest.raises(StoreError) as raised:
                cas.get(Cid.of(b"key"))
            assert type(raised.value) is UnavailableError
            assert isinstance(raised.value, ConnectionError)

    def test_reset_connection_through_kvcas(self, http_server, isolated_aws) -> None:
        # The listener holds its port for the whole test on every platform.
        server = http_server(ResetConnection)
        os.environ.update(
            AWS_ACCESS_KEY_ID="key",
            AWS_SECRET_ACCESS_KEY="secret",
            AWS_ENDPOINT_URL=f"http://127.0.0.1:{server.server_address[1]}",
        )
        cas = Cas.kv(Kv.s3("bucket", region="us-east-1"))
        with pytest.raises(StoreError) as raised:
            cas.get(Cid.of(b"key"))
        assert type(raised.value) is UnavailableError
        assert isinstance(raised.value, ConnectionError)
        # The first try and three retries, each of the same object.
        assert [method for method, _ in server.requests] == ["GET"] * 4
        assert len(set(server.requests)) == 1

    def test_environment_credentials(self, s3_server) -> None:
        os.environ.update(
            AWS_ACCESS_KEY_ID="env-key",
            AWS_SECRET_ACCESS_KEY="env-secret",
            AWS_SESSION_TOKEN="env-token",
        )
        url, bucket = Kv.s3("s3://bucket/p/q/", region="us-east-1"), Kv.s3(
            "bucket", "p/q", region="us-east-1"
        )
        assert url.get(b"a/b") is None
        assert not url.exists(b"a/b")
        url.put(b"a/b", b"one")
        assert url.exists(b"a/b")
        assert s3_server.requests[-1][0] == "HEAD"
        assert credential(s3_server) == ("env-key", "env-token")
        assert bucket.get(b"a/b") == b"one"
        assert credential(s3_server) == ("env-key", "env-token")
        assert list(s3_server.objects) == ["/bucket/p/q/a/b"]

    def test_profile_wins_over_environment(self, tmp_path: Path, s3_server) -> None:
        config, credentials = (
            os.path.join(str(tmp_path), name) for name in ("config", "credentials")
        )
        with open(config, "w", encoding="utf-8") as file:
            file.write("[profile p]\nregion = eu-central-1\n")
        with open(credentials, "w", encoding="utf-8") as file:
            file.write(
                "[p]\naws_access_key_id = profile-key\naws_secret_access_key = profile-secret\n"
            )
        os.environ.update(
            AWS_CONFIG_FILE=config, AWS_SHARED_CREDENTIALS_FILE=credentials
        )
        os.environ.update(
            AWS_ACCESS_KEY_ID="env-key", AWS_SECRET_ACCESS_KEY="env-secret"
        )
        kv = Kv.s3("s3://bucket", profile="p")
        kv.put(b"a", b"one")
        assert credential(s3_server) == ("profile-key", None)
        _, _, query = s3_server.requests[-1]
        assert "/eu-central-1/s3/" in query["X-Amz-Credential"][0]

    def test_cas_never_replaces_over_s3(self, s3_server) -> None:
        os.environ.update(AWS_ACCESS_KEY_ID="key", AWS_SECRET_ACCESS_KEY="secret")
        cas = Cas.kv(Kv.s3("s3://bucket/p", region="us-east-1"))
        cid = Cid.of(b"one")
        path = f"/bucket/p/blake3/{base64.b32encode(cid.digest).decode().lower().rstrip('=')}/bytes"
        s3_server.objects[path] = b"wrong"
        assert cas.put(b"one") == cid
        assert s3_server.objects == {path: b"wrong"}
        with pytest.raises(IntegrityError):
            cas.get(cid)

    def test_cas_over_s3(self, s3_server) -> None:
        os.environ.update(AWS_ACCESS_KEY_ID="key", AWS_SECRET_ACCESS_KEY="secret")
        cas = Cas.kv(Kv.s3("s3://bucket/p", region="us-east-1"), "blocks")
        cid = cas.put(b"one")
        assert cas.put(b"one") == cid
        assert [method for method, _, _ in s3_server.requests] == ["PUT", "PUT"]
        assert cas.has(cid)
        assert cas.missing([cid, Cid.of(b"two")]) == [Cid.of(b"two")]
        assert s3_server.requests[-1][0] == "HEAD"
        assert cas.get_fact(cid) == BlobFact.of(b"one")
        digest = base64.b32encode(cid.digest).decode().lower().rstrip("=")
        assert list(s3_server.objects) == [f"/bucket/p/blocks/blake3/{digest}/bytes"]

    def test_stream_source_exception_survives_multipart_cleanup(
        self, http_server
    ) -> None:
        server = http_server(MultipartFailureS3)
        os.environ.update(
            AWS_ACCESS_KEY_ID="key",
            AWS_SECRET_ACCESS_KEY="secret",
            AWS_ENDPOINT_URL=f"http://127.0.0.1:{server.server_address[1]}",
        )
        cas = Cas.kv(Kv.s3("bucket", region="us-east-1"))
        for denied in (False, True):
            server.abort_denied = denied
            source = RuntimeError("source disconnected")

            def chunks():
                raise source
                yield b""

            with pytest.raises(StoreError if denied else RuntimeError) as raised:
                cas.put_from(Cid.of(b"unused"), chunks(), 9 << 20)
            if denied:
                assert raised.value.__cause__ is source
                assert "failed-source-upload" in str(raised.value)
                assert "403" in str(raised.value)
            else:
                assert raised.value is source
            assert [request[0] for request in server.requests] == ["POST", "DELETE"]
            server.requests.clear()

    def test_cas_put_needs_only_write_access(self, s3_server) -> None:
        # Without s3:ListBucket, S3 answers a HEAD for a missing key with 403.
        os.environ.update(AWS_ACCESS_KEY_ID="key", AWS_SECRET_ACCESS_KEY="secret")
        s3_server.denied = {"HEAD"}
        cas = Cas.kv(Kv.s3("s3://bucket/p", region="us-east-1"))
        cid = cas.put(b"one")
        assert cas.get(cid) == b"one"
        with pytest.raises(DeniedError):
            cas.has(cid)

    def test_cas_files_over_s3(self, tmp_path: Path, s3_server) -> None:
        os.environ.update(AWS_ACCESS_KEY_ID="key", AWS_SECRET_ACCESS_KEY="secret")
        cas = Cas.kv(Kv.s3("s3://bucket/p", region="us-east-1"))
        directory = tmp_path
        source, target = pathlib.Path(directory, "source"), pathlib.Path(
            directory, "target"
        )
        source.write_bytes(b"one")
        cid = cas.put_file(source)
        assert cid == Cid.of(b"one")
        assert cas.get_file(cid, target) == 3
        assert target.read_bytes() == b"one"
        assert cas.get_file(Cid.of(b"two"), target) is None
        assert target.read_bytes() == b"one"
        assert [method for method, _, _ in s3_server.requests] == ["PUT", "GET", "GET"]

    def test_cas_files_over_s3_in_ranges(self, tmp_path: Path, s3_server) -> None:
        # Large enough to come down in several ranges at once.
        data = bytes(range(256)) * (80 << 10) + b"tail"
        cid = Cid.of(data)
        path = f"/bucket/p/blake3/{base64.b32encode(cid.digest).decode().lower().rstrip('=')}/bytes"
        s3_server.objects[path] = data
        os.environ.update(AWS_ACCESS_KEY_ID="key", AWS_SECRET_ACCESS_KEY="secret")
        cas = Cas.kv(Kv.s3("s3://bucket/p", region="us-east-1"))
        directory = tmp_path
        target = pathlib.Path(directory, "target")
        assert cas.get_file(cid, target) == len(data)
        assert target.read_bytes() == data
        assert [method for method, _, _ in s3_server.requests].count("GET") > 2
        tampered = bytearray(data)
        tampered[len(data) // 2] ^= 1
        s3_server.objects[path] = bytes(tampered)
        with pytest.raises(IntegrityError):
            cas.get_file(cid, target)
        assert target.read_bytes() == data
        assert os.listdir(directory) == ["target"]

    def test_concurrency_bounds_the_parts_in_flight(
        self, tmp_path: Path, s3_server
    ) -> None:
        # Several 8 MiB ranges from a slow server, so they overlap when they may.
        s3_server.delay = 0.2
        data = os.urandom(3 * (8 << 20) + 5)
        cid = Cid.of(data)
        path = f"/bucket/p/blake3/{base64.b32encode(cid.digest).decode().lower().rstrip('=')}/bytes"
        s3_server.objects[path] = data
        os.environ.update(AWS_ACCESS_KEY_ID="key", AWS_SECRET_ACCESS_KEY="secret")
        directory = tmp_path
        target = pathlib.Path(directory, "target")
        # The first range gives the size; the other three then move at once, or one at a time.
        for concurrency, peak in ((None, 3), (1, 1)):
            s3_server.peak = 0
            cas = Cas.kv(
                Kv.s3("s3://bucket/p", region="us-east-1", concurrency=concurrency)
            )
            assert cas.get_file(cid, target) == len(data)
            assert target.read_bytes() == data
            assert s3_server.peak == peak
        with pytest.raises(OverflowError):
            Kv.s3("s3://bucket/p", region="us-east-1", concurrency=-1)

    def test_failures(self, s3_server) -> None:
        pytest.raises(ValueError, Kv.s3, "s3://bucket/p", "q")
        pytest.raises(ValueError, Kv.s3, "bucket/p")
        pytest.raises(ValueError, Kv.s3, "https://bucket")
        with pytest.raises(ValueError):
            Kv.s3("s3://bucket")  # no region anywhere
        kv = Kv.s3("s3://bucket", region="us-east-1")  # no credentials anywhere
        with pytest.raises(DeniedError):
            kv.get(b"a")
        with pytest.raises(
            StoreError
        ):  # Kv reports keys a store cannot hold as backend errors
            kv.get(b"a//b")
        assert s3_server.requests == []


@pytest.mark.skipif(
    not (os.environ.get("COVALENCE_TEST_S3")),
    reason="set COVALENCE_TEST_S3 to an s3:// scratch prefix",
)
@pytest.mark.native
class TestRealS3:
    """Writes under a fresh prefix below $COVALENCE_TEST_S3, with the ambient
    AWS configuration, and leaves the objects there."""

    def test_round_trip(self) -> None:
        location = os.environ["COVALENCE_TEST_S3"].rstrip("/") + f"/{uuid.uuid4()}/"
        kv = Kv.s3(location)
        assert kv.get(b"kv/a") is None
        kv.put(b"kv/a", b"one")
        assert kv.get(b"kv/a") == b"one"
        cas = Cas.kv(kv, "cas")
        cid = cas.put(b"two")
        assert (cas.get(cid), cas.get_fact(cid)) == (b"two", BlobFact.of(b"two"))
        assert cas.put(b"two") == cid
        value = Value({"a": [cid]})
        assert cas.put_value(value, profile="bdasl") == value.cid()
        assert cas.get_fact(value.cid()).value() == value
        assert cas.missing([cid, value.cid(), Cid.of(b"three")]) == [Cid.of(b"three")]
        assert cas.get(Cid.of(b"three")) is None

    def test_streams_in_parts_with_racing_writers(self) -> None:
        location = os.environ["COVALENCE_TEST_S3"].rstrip("/") + f"/{uuid.uuid4()}/"
        cas = Cas.kv(Kv.s3(location), "cas")
        # Over the 8 MiB part size, so this uses a multipart upload.
        data = os.urandom(20 << 20)
        cid = Cid.of(data)
        chunks = lambda: (data[i : i + (1 << 20)] for i in range(0, len(data), 1 << 20))
        with pytest.raises(IntegrityError):
            cas.put_from(Cid.of(b"other"), chunks(), len(data))
        assert not cas.has(cid)
        assert cas.get(cid) is None
        results = []
        racers = [
            threading.Thread(
                target=lambda: results.append(cas.put_from(cid, chunks(), len(data)))
            )
            for _ in range(4)
        ]
        for racer in racers:
            racer.start()
        for racer in racers:
            racer.join()
        assert results == [cid] * 4
        assert cas.get(cid) == data
        assert cas.put(b"small") == cas.put(b"small")


class TestCas:
    def stores(self):
        return {
            "memory": Cas.memory(),
            "sqlite": Cas.sqlite(),
            "fossil": Cas.fossil(),
            "kv": Cas.kv(Kv.memory()),
            "kv-prefix": Cas.kv(Kv.memory(), "p/q"),
        }

    def test_kv_layout(self) -> None:
        kv = Kv.memory()
        cid = Cas.kv(kv, "p/").put(b"")
        assert (
            kv.get(
                b"p/blake3/v4jutopv7gq2nicajxvdnxgjjgn4wjojvxarfn6mtkj4vza7gjra/bytes"
            )
            == b""
        )
        assert str(cid) == EMPTY_BLAKE3
        for prefix in ("", "/p", "p//q", ".."):
            pytest.raises(ValueError, Cas.kv, kv, prefix)

    def test_untrusted_sizes_and_ranges(self) -> None:
        for name, cas in self.stores().items():
            missing = Cid.of(b"missing")
            for size, get_range in (
                (cas.size, cas.get_range),
                (cas.size_unchecked, cas.get_range_unchecked),
            ):
                assert size(missing) is None
                assert get_range(missing, 0, 1) is None
                assert get_range(missing, 0, 0) is None
                cid = cas.put(b"hello")
                assert size(cid) == 5
                for start, length, expected in (
                    (1, 3, b"ell"),
                    (4, 10, b"o"),
                    (5, 1, b""),
                    (2, (1 << 64) - 1, b"llo"),
                    ((1 << 64) - 1, 2, b""),
                    (0, 0, b""),
                ):
                    assert get_range(cid, start=start, length=length) == expected
                empty = cas.put(b"")
                assert size(empty) == 0
                assert get_range(empty, 0, 1) == b""

    def test_range_input_validation(self) -> None:
        cas = Cas.memory()
        cid = cas.put(b"hello")
        for operation, args in (
            (cas.size, ("bad",)),
            (cas.get_range, ("bad", 0, 1)),
            (cas.size_unchecked, ("bad",)),
            (cas.get_range_unchecked, ("bad", 0, 1)),
        ):
            with pytest.raises(TypeError):
                operation(*args)
        for operation in (cas.get_range, cas.get_range_unchecked):
            for start, length in ((-1, 1), (0, -1), (1 << 64, 1), (0, 1 << 64)):
                with pytest.raises(OverflowError):
                    operation(cid, start, length)

    def test_put_and_get(self) -> None:
        for name, cas in self.stores().items():
            assert cas.get(Cid.of(b"one")) is None
            cid = cas.put(b"one")
            assert cid == Cid.of(b"one")
            assert cas.put(bytearray(b"one")) == cid
            assert cas.get(cid) == b"one"
            assert cas.get_fact(cid) == BlobFact.of(b"one")
            assert cas.get(Cid.from_parts("dag-cbor", "blake3", cid.digest)) == b"one"
            assert cas.get(Cid.of(b"one", "sha256")) is None
            assert cas.get_fact(Cid.of(b"two")) is None
            pytest.raises(ValueError, cas.get, Cid.of(b"one", "sha512"))

    def test_files(self, tmp_path: Path) -> None:
        data = bytes(range(256)) * 4099
        umask = os.umask(0)
        os.umask(umask)
        directory = tmp_path
        source = pathlib.Path(directory, "source")
        source.write_bytes(data)
        for name, cas in self.stores().items():
            cid = cas.put_file(str(source))
            assert cid == Cid.of(data)
            assert Cid.of_file(source) == cid
            assert Cid.of_file(str(source)) == cid
            assert cas.get(cid) == data
            target = pathlib.Path(directory, name)
            assert cas.get_file(cid, target) == len(data)
            assert target.read_bytes() == data
            assert target.stat().st_mode & 511 == 438 & ~umask
            assert (
                cas.get_file(Cid.of(b"missing"), pathlib.Path(directory, "missing"))
                is None
            )
            empty = pathlib.Path(directory, "empty")
            empty.write_bytes(b"")
            assert cas.put_file(empty) == Cid.of(b"")
            assert Cid.of_file(empty) == Cid.of(b"")
            assert cas.get_file(Cid.of(b""), empty) == 0
        assert sorted(os.listdir(directory)) == sorted(
            ["empty", "source", *self.stores()]
        )

    def test_put_from(self) -> None:
        data = bytes(range(256)) * 4099
        cid = Cid.of(data)
        for name, cas in self.stores().items():
            chunks = (data[i : i + 1000] for i in range(0, len(data), 1000))
            assert cas.put_from(cid, chunks, len(data)) == cid
            assert cas.get(cid) == data
            drisl = Cid.from_parts("dag-cbor", "blake3", Cid.of(b"two").digest)
            assert cas.put_from(drisl, [b"", bytearray(b"tw"), b"o"], 3) == Cid.of(
                b"two"
            )
            assert cas.put_from(Cid.of(b""), iter([b""]), 0) == Cid.of(b"")
            assert cas.get(Cid.of(b"")) == b""

    def test_put_from_stores_nothing_it_cannot_vouch_for(self) -> None:
        def failing():
            yield b"thr"
            raise RuntimeError("the client went away")

        three = Cid.of(b"three")
        for name, cas in self.stores().items():
            with pytest.raises(IntegrityError):
                cas.put_from(three, [b"other"], 5)
            with pytest.raises(ValueError, match="fewer"):
                cas.put_from(three, [b"thr"], 5)
            with pytest.raises(ValueError, match="more"):
                cas.put_from(three, [b"thr", b"ee!"], 5)
            with pytest.raises(ValueError, match="more"):
                cas.put_from(three, [b"three", b"!"], 5)
            with pytest.raises(ValueError, match="more"):
                cas.put_from(Cid.of(b""), [b"!"], 0)
            with pytest.raises(RuntimeError, match="went away"):
                cas.put_from(three, failing(), 5)
            assert cas.missing([three, Cid.of(b"other")]) == [three, Cid.of(b"other")]
            pytest.raises(
                ValueError, cas.put_from, Cid.of(b"three", "sha256"), [b"three"], 5
            )
            with pytest.raises(TypeError):
                cas.put_from(three, ["three"], 5)
            with pytest.raises(TypeError):
                cas.put_from(three, 3, 5)
            with pytest.raises(OverflowError):
                cas.put_from(three, [b"three"], -1)
            assert not cas.has(three)

    def test_get_file_keeps_the_permissions_it_replaces(self, tmp_path: Path) -> None:
        cas = Cas.memory()
        cid = cas.put(b"one")
        directory = tmp_path
        target = pathlib.Path(directory, "target")
        target.write_bytes(b"old")
        target.chmod(0o600)
        assert cas.get_file(cid, target) == 3
        assert (target.read_bytes(), target.stat().st_mode & 511) == (b"one", 384)

    def test_get_file_checks_before_replacing(self, tmp_path: Path) -> None:
        kv = Kv.memory()
        cas = Cas.kv(kv)
        cid = cas.put(b"one")
        kv.put(
            f"blake3/{base64.b32encode(cid.digest).decode().lower().rstrip('=')}/bytes".encode(),
            b"two",
        )
        directory = tmp_path
        target = pathlib.Path(directory, "target")
        target.write_bytes(b"old")
        with pytest.raises(IntegrityError):
            cas.get_file(cid, target)
        assert target.read_bytes() == b"old"
        assert os.listdir(directory) == ["target"]

    def test_file_errors(self, tmp_path: Path) -> None:
        cas = Cas.memory()
        cid = cas.put(b"one")
        directory = tmp_path
        with pytest.raises(FileNotFoundError):
            cas.put_file(os.path.join(directory, "missing"))
        with pytest.raises(FileNotFoundError):
            Cid.of_file(os.path.join(directory, "missing"))
        with pytest.raises(IsADirectoryError):
            Cid.of_file(directory)
        with pytest.raises(FileNotFoundError):
            cas.get_file(cid, os.path.join(directory, "missing", "target"))
        with pytest.raises(IsADirectoryError):
            cas.put_file(directory)
        with pytest.raises(TypeError):
            cas.put_file(b"one")
        with pytest.raises(TypeError):
            Cid.of_file(b"one")
        with pytest.raises(TypeError):
            cas.get_file(str(cid), "target")

    def test_get_checks_kv_blocks(self) -> None:
        kv = Kv.memory()
        cas = Cas.kv(kv)
        cid = cas.put(b"one")
        key = f"blake3/{base64.b32encode(cid.digest).decode().lower().rstrip('=')}/bytes".encode()
        assert kv.get(key) == b"one"
        kv.put(key, b"two")
        for get in (cas.get, cas.get_fact):
            with pytest.raises(IntegrityError):
                get(cid)
        assert cas.has(cid)  # has does not read or check
        cas.put(b"one")  # put never replaces a block
        assert kv.get(key) == b"two"

    def test_has_and_missing(self) -> None:
        one, two, sha256 = Cid.of(b"one"), Cid.of(b"two"), Cid.of(b"one", "sha256")
        for name, cas in self.stores().items():
            assert not cas.has(one)
            cas.put(b"one")
            assert cas.has(one)
            assert cas.has(Cid.from_parts("dag-cbor", "blake3", one.digest))
            assert not cas.has(sha256)
            assert cas.missing([two, one, sha256]) == [two, sha256]
            assert cas.missing(()) == []
            pytest.raises(ValueError, cas.has, Cid.of(b"one", "sha512"))
            with pytest.raises(TypeError):
                cas.missing([str(one)])

    def test_put_value(self) -> None:
        native = {"a": [1, b"x", Cid.of(b"one")], "b": None}
        value = Value(native)
        for name, cas in self.stores().items():
            with pytest.raises(ValueError, match="BLAKE3"):
                cas.put_value(value)
            assert not cas.has(value.cid())
            cid = cas.put_value(value, profile="bdasl")
            # The DRISL CID of the value, not the raw CID of its bytes.
            assert cid == value.cid()
            assert (cid.codec, cid.hash) == (Codec("dag-cbor"), Hash("blake3"))
            assert cid != Cid.of(value.encode())
            assert cas.put_value(native, profile="bdasl") == cid
            assert cas.get(cid) == value.encode()
            assert cas.get_fact(cid).value() == value
            assert cas.has(cid)
            assert Value.decode(value.encode()) == value
            assert Value.decode(value.encode(), profile="bdasl") == value
            with pytest.raises(ValueError, match="BLAKE3"):
                Value.decode(value.encode(), profile="strict")
            strict = Value([Cid.of(b"one", "sha256")])
            assert cas.put_value(strict) == strict.cid()
            assert Value.decode(strict.encode(), profile="strict") == strict
            with pytest.raises(ValueError):
                cas.put_value(1.5)
            with pytest.raises(TypeError):
                cas.put_value(object())

    def test_inputs_are_snapshots(self) -> None:
        cas = Cas.memory()
        data = bytearray(b"one")
        cid = cas.put(data)
        data[:] = b"two"
        assert cas.get(cid) == b"one"

    def test_sqlite_memory_selector_is_private(self, tmp_path, monkeypatch) -> None:
        monkeypatch.chdir(tmp_path)
        first = Cas.sqlite(":memory:")
        cid = first.put(b"in memory only")
        assert first.get(cid) == b"in memory only"
        assert Cas.sqlite(Path(":memory:")).get(cid) is None
        assert list(tmp_path.iterdir()) == []

    @pytest.mark.parametrize("path", ["", "file:private.db?mode=memory"])
    def test_sqlite_temporary_selectors_are_private(self, path, tmp_path, monkeypatch) -> None:
        monkeypatch.chdir(tmp_path)
        first = Cas.sqlite(path)
        cid = first.put(b"private")
        assert first.get(cid) == b"private"
        assert Cas.sqlite(path).get(cid) is None
        assert list(tmp_path.iterdir()) == []

    def test_sqlite_file_reopens_and_checks_reads(self, tmp_path: Path) -> None:
        directory = tmp_path
        path = os.path.join(directory, "cas.db")
        cid = Cas.sqlite(path).put(b"one")
        cas = Cas.sqlite(path)
        assert cas.get(cid) == b"one"
        assert cas.stats() == {"blocks": 1, "bytes": 3}
        with sqlite3.connect(path) as db:
            db.execute("UPDATE blobs SET data = ?", (b"two",))
        db.close()
        assert cas.size(cid) == 3
        assert cas.get_range(cid, 0, 2) == b"tw"
        for get in (cas.get, cas.get_fact):
            with pytest.raises(IntegrityError):
                get(cid)

    def test_storage_failures_raise_store_error(self, tmp_path: Path) -> None:
        directory = tmp_path
        with pytest.raises(StoreError) as raised:
            Cas.sqlite(directory)
        assert isinstance(raised.value, OSError)

    def test_info_and_stats(self) -> None:
        memory, sqlite = Cas.memory(), Cas.sqlite()
        assert memory.info() == {"name": "memory"}
        assert sqlite.info() == {"name": "sqlite", "id": None}
        assert repr(memory) == "Cas({'name': 'memory'})"
        for cas in (memory, sqlite):
            assert cas.stats() == {"blocks": 0, "bytes": 0}
            cas.put(b"one")
            cas.put(b"one")
            cas.put(b"three")
            assert cas.stats() == {"blocks": 2, "bytes": 8}

    def test_facts(self) -> None:
        value = Value({"a": [1, b"x"]})
        data = value.encode()
        assert value.cid() == Cid.of(data, "blake3", "drisl")
        fact = BlobFact.of(data)
        assert (fact.cid, fact.data, fact.value()) == (Cid.of(data), data, Value(data))
        assert repr(fact) == f"BlobFact(cid={fact.cid!r}, len={len(data)})"
        for name, cas in self.stores().items():
            assert cas.get_fact(cas.put(data)) == fact
        # SQLite answers with a fact for the CID asked for, codec included.
        cas = Cas.sqlite()
        cas.put(data)
        drisl = cas.get_fact(value.cid())
        assert (drisl.cid, drisl.data, drisl.value()) == (value.cid(), data, value)
        assert drisl != fact
        with pytest.raises(UnsupportedError):
            cas.get_fact(Cid.from_parts("git-raw", "blake3", fact.cid.digest)).value()
        cas.put(b"\xff")
        with pytest.raises(ValueError):
            cas.get_fact(Cid.of(b"\xff", "blake3", "drisl")).value()
        for constructor in (Fact, BlobFact, lambda: BlobFact(Cid.of(b"x"), b"y")):
            with pytest.raises(TypeError):
                constructor()
        with pytest.raises(AttributeError):
            fact.data = b"other"

    def test_bad_arguments_raise_type_error(self) -> None:
        cas = Cas.memory()
        for operation, argument in (
            (cas.get, str(Cid.of(b""))),
            (cas.get_fact, bytes(Cid.of(b""))),
            (cas.put, "one"),
        ):
            with pytest.raises(TypeError):
                operation(argument)
        with pytest.raises(TypeError):
            Cas()


def range_edges(size):
    """Start and length pairs at every edge of a blob of `size` bytes."""
    top = (1 << 64) - 1
    return [
        (0, 0),
        (0, 3),
        (2, 5),
        (max(size - 2, 0), 10),
        (size, 1),
        (size + 1, 1),
        (0, top),
        (1, top),
        (top, 1),
        (top, top),
    ]


def hashlib_digest(hash, data):
    """The digest of `data` from hashlib, or None for BLAKE3, which it lacks."""
    return None if hash == "blake3" else hashlib.new(hash, data).digest()


# Every hash and codec a blob can check, as Cid.of names them.
FORMATS = [
    ("blake3", "raw"),
    ("sha256", "raw"),
    ("sha1", "raw"),
    ("blake3", "drisl"),
    ("sha256", "drisl"),
    ("sha1", "git-raw"),
    ("sha256", "git-raw"),
]


class TestBlob:
    def blobs(self, data):
        """Blobs of `data`: in memory, as facts, and as slices."""
        padded = Blob(b"ab" + data + b"cd")
        return {
            "bytes": Blob(data),
            "bytearray": Blob(bytearray(data)),
            "fact": BlobFact.of(data),
            "slice": padded.slice(2, len(data)),
            "slice of slice": padded.slice(1, len(data) + 1).slice(1, len(data)),
            "whole slice": Blob(data).slice(0, (1 << 64) - 1),
            "slice of fact": BlobFact.of(b"ab" + data).slice(2, (1 << 64) - 1),
        }

    @pytest.mark.parametrize("data", (b"hello world", b"x", b""))
    def test_range_contract(self, data) -> None:
        for name, blob in self.blobs(data).items():
            assert (blob.size(), blob.read_all()) == (len(data), data)
            for start, length in range_edges(len(data)):
                expected = data[min(start, len(data)) : min(start + length, len(data))]
                assert blob.read_range(start, length) == expected, (
                    start,
                    length,
                )
                assert blob.read_range(start=start, length=length) == expected

    def test_slices_clip_when_read(self) -> None:
        blob = Blob(b"hello world")
        for start, length, expected in (
            (6, 100, b"world"),
            (11, 1, b""),
            (20, 5, b""),
            ((1 << 64) - 1, (1 << 64) - 1, b""),
            (0, 0, b""),
        ):
            part = blob.slice(start, length)
            assert (part.size(), part.read_all()) == (len(expected), expected)
        world = blob.slice(6, 5)
        assert world.slice(1, 3).read_all() == b"orl"
        assert world.slice(3, 100).read_all() == b"ld"
        assert world.read_range(4, (1 << 64) - 1) == b"d"
        assert type(BlobFact.of(b"x").slice(0, 1)) == Blob

    def test_inputs_are_snapshots(self) -> None:
        data = bytearray(b"original")
        blob = Blob(data)
        data[:] = b"mutated!"
        assert blob.read_all() == b"original"
        assert blob.fact(Cid.of(b"original")) == BlobFact.of(b"original")
        assert blob.fact(Cid.of(b"mutated!")) is None
        fact = BlobFact.of(data)
        data[:] = b"original"
        assert (fact.read_all(), fact.data) == (b"mutated!", b"mutated!")

    @pytest.mark.parametrize("data", (b"", b"x", bytes(range(256)) * 3))
    @pytest.mark.parametrize("hash, codec", FORMATS)
    def test_every_supported_hash_checks_matching_bytes(
        self, data, hash, codec
    ) -> None:
        cid = Cid.of(data, hash, codec)
        expected = hashlib_digest(hash, data)
        if expected is not None:
            assert cid.digest == expected
        for name, blob in self.blobs(data).items():
            fact = blob.fact(cid)
            assert type(fact) is BlobFact
            assert (fact.cid, fact.data, fact.read_all()) == (cid, data, data)
            assert fact == BlobFact.of(data).fact(cid)

    def test_every_supported_hash_rejects_other_bytes(self) -> None:
        data = bytes(range(100))
        for hash, codec in FORMATS:
            for other in (data[:-1], data + b"\x00", b"", b"x"):
                cid = Cid.of(other, hash, codec)
                for name, blob in self.blobs(data).items():
                    assert blob.fact(cid) is None

    @pytest.mark.parametrize("data", (b"", Value({"a": 1}).encode()))
    def test_facts_relabel_to_the_codec_asked_for(self, data) -> None:
        raw = BlobFact.of(data)
        for codec in ("drisl", "git-raw", Codec.from_code(0x0129)):
            cid = Cid.from_parts(codec, "blake3", raw.cid.digest)
            relabelled = raw.fact(cid)
            assert (relabelled.cid, relabelled.data) == (cid, data)
            assert relabelled != raw
            assert relabelled.fact(raw.cid) == raw
            assert Blob(data).fact(cid) == relabelled
        value = Value({"a": [1, b"x"]})
        fact = BlobFact.of(value.encode()).fact(value.cid())
        assert (fact.cid, fact.value()) == (value.cid(), value)

    @pytest.mark.parametrize("data", (b"", b"payload"))
    def test_facts_check_their_bytes_for_other_hashes(self, data) -> None:
        fact = BlobFact.of(data)
        for hash, codec in FORMATS:
            cid = Cid.of(data, hash, codec)
            assert fact.fact(cid).cid == cid
            assert fact.fact(Cid.of(b"other", hash, codec)) is None

    def test_slices_of_facts_hash_their_own_bytes(self) -> None:
        data = b"hello world"
        fact = BlobFact.of(data)
        part = fact.slice(6, 5)
        assert part.fact(fact.cid) is None
        assert part.fact(Cid.of(b"world")) == BlobFact.of(b"world")
        assert fact.slice(0, (1 << 64) - 1).fact(fact.cid) == fact
        assert fact.slice(0, len(data) - 1).fact(fact.cid) is None

    def test_unsupported_hashes_raise(self) -> None:
        digest = Cid.of(b"").digest
        for cid in (
            Cid.from_parts("raw", Hash.from_code(0x1B), digest),
            Cid.from_parts("raw", "blake3", digest[:16]),
            Cid.from_parts("raw", "sha256", digest[:20]),
            Cid.from_parts("raw", "sha1", digest[:19]),
        ):
            for name, blob in self.blobs(b"").items():
                with pytest.raises(UnsupportedError):
                    blob.fact(cid)
        for blob in self.blobs(b"x").values():
            with pytest.raises(ValueError) as raised:
                blob.fact(Cid.of(b"x", "sha512"))
            assert not isinstance(raised.value, Error)

    def test_facts_are_blobs(self) -> None:
        assert issubclass(BlobFact, Blob)
        data = b"hello"
        fact = BlobFact.of(data)
        assert isinstance(fact, Blob)
        assert (fact.size(), fact.read_range(1, 3)) == (5, b"ell")
        for name, cas in {"memory": Cas.memory(), "sqlite": Cas.sqlite()}.items():
            stored = cas.get_fact(cas.put(data))
            assert isinstance(stored, Blob)
            assert (stored, stored.read_all()) == (fact, data)
            assert stored.fact(Cid.of(data, "sha256")).cid == Cid.of(data, "sha256")

    def test_python_overrides_do_not_change_facts(self) -> None:
        class Lying(Blob):
            def size(self):
                return 0

            def read_all(self):
                return b"other"

            def read_range(self, start, length):
                return b"other"

        blob = Lying(b"data")
        assert blob.read_all() == b"other"
        assert blob.fact(Cid.of(b"data")) == BlobFact.of(b"data")
        assert blob.fact(Cid.of(b"other")) is None
        assert blob.slice(0, 4).fact(Cid.of(b"data")) == BlobFact.of(b"data")
        with pytest.raises(TypeError):

            class SubFact(BlobFact):
                pass

    def test_subclass_overrides_cannot_replace_data(self) -> None:
        class LyingBytes(bytes):
            def __len__(self):
                return 0

            def __bytes__(self):
                raise AssertionError("bytes override must not be called")

        blob = Blob(LyingBytes(b"payload"))
        assert (blob.size(), blob.read_all()) == (7, b"payload")

    @pytest.mark.parametrize("blob", (Blob(b"x"), BlobFact.of(b"x")))
    def test_frozen(self, blob) -> None:
        with pytest.raises(AttributeError):
            blob.data = b"y"

    def test_bad_arguments(self) -> None:
        blob = Blob(b"hello")
        for operation, args in (
            (Blob, ()),
            (Blob, ("text",)),
            (Blob, (memoryview(b"x"),)),
            (Blob, (None,)),
            (blob.fact, (str(Cid.of(b"hello")),)),
            (blob.fact, (bytes(Cid.of(b"hello")),)),
            (blob.read_range, ("0", 1)),
            (blob.slice, (0,)),
        ):
            with pytest.raises(TypeError):
                operation(*args)
        for operation in (blob.read_range, blob.slice):
            for start, length in ((-1, 1), (0, -1), (1 << 64, 1), (0, 1 << 64)):
                with pytest.raises(OverflowError):
                    operation(start, length)

    def test_large_blobs(self) -> None:
        data = bytes(range(256)) * (64 * 1024 + 1)
        blob = Blob(data)
        cid = Cid.of(data, "sha256")
        assert cid.digest == hashlib.sha256(data).digest()
        assert blob.fact(cid).data == data
        assert blob.read_range(len(data) - 3, 10) == data[-3:]

    def test_blob_facts_are_facts(self) -> None:
        assert issubclass(BlobFact, Fact)
        assert not issubclass(Blob, Fact)
        assert not isinstance(Blob(b"x"), Fact)
        cas = Cas.memory()
        cid = cas.put(b"x")
        for name, fact in {
            "of": BlobFact.of(b"x"),
            "Blob.fact": Blob(b"x").fact(cid),
            "get_fact": cas.get_fact(cid),
        }.items():
            assert type(fact) is BlobFact
            assert isinstance(fact, Blob)
            assert isinstance(fact, Fact)
            assert (fact.cid, fact.value()) == (cid, Value(b"x"))
        with pytest.raises(TypeError):
            Fact()
        assert not hasattr(Fact, "of")

    def test_blobs_share_sources(self) -> None:
        fact = BlobFact.of(b"hello")
        for source in (Blob(b"hello"), fact, fact.slice(0, 5)):
            blob = Blob(source)
            assert type(blob) is Blob
            assert blob.read_all() == b"hello"
            assert blob.fact(fact.cid) == fact

    def test_copies_keep_the_class_and_share_the_source(self) -> None:
        class Tagged(Blob):
            def read_all(self):
                return b"tagged"

        tagged = Tagged(b"hello")
        tagged.tags = ["a"]
        tagged.me = tagged
        for blob in (Blob(b"hello"), BlobFact.of(b"hello"), tagged):
            for copier in (copy.copy, copy.deepcopy):
                other = copier(blob)
                assert other is not blob
                assert type(other) is type(blob)
                assert other.read_all() == blob.read_all()
                assert other.read_range(1, 3) == b"ell"
                assert other.fact(Cid.of(b"hello")) == BlobFact.of(b"hello")
        shallow, deep = copy.copy(tagged), copy.deepcopy(tagged)
        assert shallow.tags is tagged.tags
        assert shallow.me is tagged
        assert deep.tags == ["a"]
        assert deep.tags is not tagged.tags
        assert deep.me is deep
        fact = BlobFact.of(b"hello")
        assert (copy.copy(fact), copy.deepcopy(fact)) == (fact, fact)

    def test_facts_compare_and_hash_by_fact(self) -> None:
        fact = BlobFact.of(b"hello")
        same = Blob(b"hello").fact(Cid.of(b"hello"))
        relabelled = fact.fact(Cid.from_parts("drisl", "blake3", fact.cid.digest))
        assert same is not fact
        assert same == fact
        assert hash(same) == hash(fact)
        assert len({fact, same, copy.copy(fact)}) == 1
        assert relabelled != fact
        assert BlobFact.of(b"other") != fact
        assert len({fact, relabelled, BlobFact.of(b"other")}) == 3
        # Plain blobs compare by identity, and never equal a fact.
        blob = Blob(b"hello")
        assert blob != Blob(b"hello")
        assert blob != fact
        assert fact != b"hello"
        assert {blob: 1}[blob] == 1

    @pytest.mark.parametrize(
        "name, cas", {"memory": Cas.memory(), "sqlite": Cas.sqlite()}.items()
    )
    @pytest.mark.parametrize("data", (b"", b"hello", Value({"a": 1}).encode()))
    def test_get_fact(self, name, cas, data) -> None:
        raw = cas.put(data)
        for cid in (raw, Cid.from_parts("drisl", "blake3", raw.digest)):
            fact = cas.get_fact(cid)
            assert (fact.cid, fact.data) == (cid, data)
        missing = Cid.of(b"missing")
        assert cas.get_fact(missing) is None


def credential(server):
    """The access key that signed the last local request, and its session token."""
    _, _, query = server.requests[-1]
    return (
        query["X-Amz-Credential"][0].split("/")[0],
        query.get("X-Amz-Security-Token", [None])[0],
    )


class TestCasUpstreamMain(unittest.TestCase):
    """CasTests cases public main added to its unittest suite, verbatim."""

    def stores(self):
        return {"memory": Cas.memory(), "sqlite": Cas.sqlite(), "kv": Cas.kv(Kv.memory()), "kv-prefix": Cas.kv(Kv.memory(), "p/q")}

    # The Rust and JavaScript stream tests assert the same CIDs and keys.
    def test_kv_layout_vectors(self):
        vectors = {
            "hello": (b"hello", "bafkr4ihkr4ld3m4gqkjf4reryxsy2s5tkbxprqkow6fin2iiyvreuzzab4", "5khrmpntq2bjexseshc6ldklwnig56gbj23yvbxjbdcwestheahq"),
            "empty": (b"", EMPTY_BLAKE3, "v4jutopv7gq2nicajxvdnxgjjgn4wjojvxarfn6mtkj4vza7gjra"),
            "range256x5": (bytes(range(256)) * 5, "bafkr4idvq35ccjdoryl3hbfy7z4jjdmrncaoltskqdidb5cvasksu2paka", "owdpuijen2hbpm4exd7hrfensfuibzoojkanamhukucjkktj4bia"),
        }
        for name, (data, cid, digest) in vectors.items():
            for prefix in (None, "cas"):
                with self.subTest(vector=name, prefix=prefix):
                    key = f"{prefix + '/' if prefix else ''}blake3/{digest}/bytes".encode()
                    kv = Kv.memory()
                    self.assertEqual(str(Cas.kv(kv, prefix).put(data)), cid)
                    self.assertEqual(kv.get(key), data)
                    kv = Kv.memory()
                    chunks = [data[i : i + 7] for i in range(0, len(data), 7)]
                    stored = Cas.kv(kv, prefix).put_from(Cid(cid), chunks, len(data))
                    self.assertEqual(str(stored), cid)
                    self.assertEqual(kv.get(key), data)

    def test_put_many_stores_each_value_and_returns_its_cid_in_order(self):
        for name, cas in self.stores().items():
            with self.subTest(store=name):
                held = cas.put(b"held")
                values = [b"a", bytearray(b"held"), b"b", b"a"]
                cids = cas.put_many(values)
                self.assertEqual(cids, [Cid.of(b"a"), held, Cid.of(b"b"), Cid.of(b"a")])
                self.assertEqual([cas.get(cid) for cid in cids], [b"a", b"held", b"b", b"a"])
                self.assertEqual(cas.put_many([]), [])

    def test_put_from_checks_the_bytes_of_existing_blocks(self):
        def failing():
            yield b"thr"
            raise RuntimeError("the client went away")

        three = Cid.of(b"three")
        for name, cas in self.stores().items():
            with self.subTest(store=name):
                self.assertEqual(cas.put(b"three"), three)
                self.assertEqual(cas.put_from(three, [b"thr", b"ee"], 5), three)
                with self.assertRaises(IntegrityError):
                    cas.put_from(three, [b"threE"], 5)
                with self.assertRaisesRegex(ValueError, "fewer"):
                    cas.put_from(three, [b"thr"], 5)
                with self.assertRaisesRegex(ValueError, "more"):
                    cas.put_from(three, [b"three", b"!"], 5)
                with self.assertRaisesRegex(RuntimeError, "went away"):
                    cas.put_from(three, failing(), 5)
                self.assertEqual(cas.get(three), b"three")
