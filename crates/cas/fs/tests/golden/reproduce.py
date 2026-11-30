#!/usr/bin/env python3
"""Reproduce the golden fixtures of the filesystem tree format from its specification.

This is an independent implementation, in Python, of the format that `SPEC.md`
(two directories up) specifies. It has two halves:

  * An encoder: BLAKE3 and CIDs, DRISL, the file layout, directories as
    Prolly maps, trees, the canonical changes between two trees, and delta
    records. From the inputs in scenario.json, layout.json and prolly.json it
    computes every block and every CID, as reports in the format that
    README.md describes.
  * A reader, which trusts nothing that it is given: it checks the hash of
    every block, decodes it as DRISL, reads the value as what belongs in its
    place, verifies files and maps against what their parents record, replays
    a delta on a tree, and copies trees between stores. It is run on the
    cases of invalid.golden.json: names, entries, files, delta records and
    deltas to apply, which it must accept or reject with a given class of
    error.

It was written from the text of SPEC.md and from what the fixtures beside it
say of themselves (`README.md` and the JSON inputs), and from nothing else. It
shares no code with the Rust crate: it does not call it, and it was written
without reading it. When the two produce the same bytes and the same CIDs from
the same inputs, and accept and reject the same inputs, the specification is
unambiguous and both are probably right.

It needs Python 3 and its standard library only (BLAKE3 is implemented below),
and it finds its inputs and the golden files in its own directory, so it runs
from any directory:

    python3 -I -B reproduce.py --check     compare with the golden files (the default)
    python3 -I -B reproduce.py --emit DIR  write the reports as DIR/<name>.report.json
    python3 -I -B reproduce.py --selftest  check BLAKE3, and the encoder and reader by each other

`--check` prints one line for each golden file. It compares the reports for
scenario.json, layout.json and prolly.json with acceptance.golden.json,
layout.golden.json and prolly.golden.json, and what the reader makes of every
case of invalid.golden.json with what the case expects. It exits with 0 when
all four agree, with 1 when one does not (each difference, and each case with
what it expects and what was computed, is listed), and with 2 when a golden
file is missing. Every mode also fails when something that scenario.json
expects of its own trees and deltas does not hold.

The code follows the sections of SPEC.md and cites them as "section N".
"""

import argparse
import base64
import copy
import dataclasses
import functools
import itertools
import json
import operator
import os
import re
import struct
import sys
import typing

HERE = os.path.dirname(os.path.abspath(__file__))


# =============================================================================
# BLAKE3
#
# The plain hash (no key, no key derivation) with 32 bytes of output, after the
# BLAKE3 paper: the input is cut into chunks of 1024 bytes, each chunk is
# compressed block by block, and the chunks are joined in a binary tree.
# =============================================================================

_IV = (0x6A09E667, 0xBB67AE85, 0x3C6EF372, 0xA54FF53A,
       0x510E527F, 0x9B05688C, 0x1F83D9AB, 0x5BE0CD19)
_CHUNK_START, _CHUNK_END, _PARENT, _ROOT = 1, 2, 4, 8
_CHUNK_LEN, _BLOCK_LEN = 1024, 64
_BLOCK_WORDS = struct.Struct("<16I")


def _message_schedule():
    """Yield, for each of the seven rounds, the selector of its message words."""
    permutation = (2, 6, 3, 10, 7, 0, 4, 13, 1, 11, 12, 5, 9, 14, 15, 8)
    order = tuple(range(16))
    for _ in range(7):
        yield operator.itemgetter(*order)
        order = tuple(order[i] for i in permutation)


_SCHEDULE = tuple(_message_schedule())


def _compress(cv, block, counter, block_len, flags):
    """Compress 16 message words into the chaining value `cv`; return the new 8 words.

    The quarter-round G is written out eight times a round: this is the inner
    loop of everything below.
    """
    M = 0xFFFFFFFF
    v0, v1, v2, v3, v4, v5, v6, v7 = cv
    v8, v9, v10, v11 = _IV[:4]
    v12, v13, v14, v15 = counter & M, counter >> 32, block_len, flags
    for select in _SCHEDULE:
        m0, m1, m2, m3, m4, m5, m6, m7, m8, m9, m10, m11, m12, m13, m14, m15 = select(block)
        # G on the four columns.
        v0 = (v0 + v4 + m0) & M;  v12 ^= v0; v12 = (v12 >> 16 | v12 << 16) & M
        v8 = (v8 + v12) & M;      v4 ^= v8;  v4 = (v4 >> 12 | v4 << 20) & M
        v0 = (v0 + v4 + m1) & M;  v12 ^= v0; v12 = (v12 >> 8 | v12 << 24) & M
        v8 = (v8 + v12) & M;      v4 ^= v8;  v4 = (v4 >> 7 | v4 << 25) & M
        v1 = (v1 + v5 + m2) & M;  v13 ^= v1; v13 = (v13 >> 16 | v13 << 16) & M
        v9 = (v9 + v13) & M;      v5 ^= v9;  v5 = (v5 >> 12 | v5 << 20) & M
        v1 = (v1 + v5 + m3) & M;  v13 ^= v1; v13 = (v13 >> 8 | v13 << 24) & M
        v9 = (v9 + v13) & M;      v5 ^= v9;  v5 = (v5 >> 7 | v5 << 25) & M
        v2 = (v2 + v6 + m4) & M;  v14 ^= v2; v14 = (v14 >> 16 | v14 << 16) & M
        v10 = (v10 + v14) & M;    v6 ^= v10; v6 = (v6 >> 12 | v6 << 20) & M
        v2 = (v2 + v6 + m5) & M;  v14 ^= v2; v14 = (v14 >> 8 | v14 << 24) & M
        v10 = (v10 + v14) & M;    v6 ^= v10; v6 = (v6 >> 7 | v6 << 25) & M
        v3 = (v3 + v7 + m6) & M;  v15 ^= v3; v15 = (v15 >> 16 | v15 << 16) & M
        v11 = (v11 + v15) & M;    v7 ^= v11; v7 = (v7 >> 12 | v7 << 20) & M
        v3 = (v3 + v7 + m7) & M;  v15 ^= v3; v15 = (v15 >> 8 | v15 << 24) & M
        v11 = (v11 + v15) & M;    v7 ^= v11; v7 = (v7 >> 7 | v7 << 25) & M
        # G on the four diagonals.
        v0 = (v0 + v5 + m8) & M;  v15 ^= v0; v15 = (v15 >> 16 | v15 << 16) & M
        v10 = (v10 + v15) & M;    v5 ^= v10; v5 = (v5 >> 12 | v5 << 20) & M
        v0 = (v0 + v5 + m9) & M;  v15 ^= v0; v15 = (v15 >> 8 | v15 << 24) & M
        v10 = (v10 + v15) & M;    v5 ^= v10; v5 = (v5 >> 7 | v5 << 25) & M
        v1 = (v1 + v6 + m10) & M; v12 ^= v1; v12 = (v12 >> 16 | v12 << 16) & M
        v11 = (v11 + v12) & M;    v6 ^= v11; v6 = (v6 >> 12 | v6 << 20) & M
        v1 = (v1 + v6 + m11) & M; v12 ^= v1; v12 = (v12 >> 8 | v12 << 24) & M
        v11 = (v11 + v12) & M;    v6 ^= v11; v6 = (v6 >> 7 | v6 << 25) & M
        v2 = (v2 + v7 + m12) & M; v13 ^= v2; v13 = (v13 >> 16 | v13 << 16) & M
        v8 = (v8 + v13) & M;      v7 ^= v8;  v7 = (v7 >> 12 | v7 << 20) & M
        v2 = (v2 + v7 + m13) & M; v13 ^= v2; v13 = (v13 >> 8 | v13 << 24) & M
        v8 = (v8 + v13) & M;      v7 ^= v8;  v7 = (v7 >> 7 | v7 << 25) & M
        v3 = (v3 + v4 + m14) & M; v14 ^= v3; v14 = (v14 >> 16 | v14 << 16) & M
        v9 = (v9 + v14) & M;      v4 ^= v9;  v4 = (v4 >> 12 | v4 << 20) & M
        v3 = (v3 + v4 + m15) & M; v14 ^= v3; v14 = (v14 >> 8 | v14 << 24) & M
        v9 = (v9 + v14) & M;      v4 ^= v9;  v4 = (v4 >> 7 | v4 << 25) & M
    return (v0 ^ v8, v1 ^ v9, v2 ^ v10, v3 ^ v11, v4 ^ v12, v5 ^ v13, v6 ^ v14, v7 ^ v15)


def _chunk(data, start, end, flags):
    """The chaining value of the chunk `data[start:end]`, of at most 1024 bytes."""
    counter = start // _CHUNK_LEN
    last = start + max(end - start - 1, 0) // _BLOCK_LEN * _BLOCK_LEN
    cv, block_flags = _IV, _CHUNK_START
    for offset in range(start, last, _BLOCK_LEN):
        cv = _compress(cv, _BLOCK_WORDS.unpack_from(data, offset), counter, _BLOCK_LEN, block_flags)
        block_flags = 0
    tail = data[last:end]
    return _compress(cv, _BLOCK_WORDS.unpack(tail.ljust(_BLOCK_LEN, b"\x00")), counter, len(tail),
                     block_flags | _CHUNK_END | flags)


def _subtree(data, start, end, flags):
    """The chaining value of `data[start:end]`, which starts on a chunk boundary.

    The left child takes the largest power of two of whole chunks that leaves
    at least one byte to the right child.
    """
    if end - start <= _CHUNK_LEN:
        return _chunk(data, start, end, flags)
    left_chunks = 1 << ((end - start - 1) // _CHUNK_LEN).bit_length() - 1
    middle = start + left_chunks * _CHUNK_LEN
    children = _subtree(data, start, middle, 0) + _subtree(data, middle, end, 0)
    return _compress(_IV, children, 0, _BLOCK_LEN, _PARENT | flags)


@functools.lru_cache(maxsize=None)
def blake3(data):
    """The 32-byte BLAKE3 hash of `data`.

    Memoized by content: pure Python manages a megabyte or two a second, and
    the fixtures name the same chunks from several trees and layout cases.
    """
    return struct.pack("<8I", *_subtree(data, 0, len(data), _ROOT))


# =============================================================================
# Section 1.1: blocks and CIDs
# =============================================================================

CODEC_RAW, CODEC_RECORD = 0x55, 0x71
HASH_BLAKE3, HASH_SHA256 = 0x1E, 0x12


@dataclasses.dataclass(frozen=True)
class Cid:
    """The CID of a block: its codec, which tells a record from a raw block, and its BLAKE3 hash.

    A raw CID and a record CID with the same hash are two CIDs: they name the
    same bytes, read in two ways (section 4.5).
    """

    codec: int
    digest: bytes

    def binary(self):
        """CID version 1, the codec, BLAKE3 (0x1e), the digest length (0x20), the digest."""
        return bytes((0x01, self.codec, HASH_BLAKE3, 0x20)) + self.digest

    @classmethod
    def from_binary(cls, binary):
        """The CID with that binary form, which must be of one of the two kinds of block."""
        if (len(binary) != 36 or binary[0] != 0x01 or binary[1] not in (CODEC_RAW, CODEC_RECORD)
                or binary[2] != HASH_BLAKE3 or binary[3] != 0x20):
            raise ValueError("not the CID of a raw block or of a record")
        return cls(binary[1], binary[4:])

    def __str__(self):
        """The text form: `b`, then the lowercase unpadded base32 of the binary CID."""
        return "b" + base64.b32encode(self.binary()).decode("ascii").lower().rstrip("=")

    @classmethod
    def from_text(cls, text):
        """The CID with that text form."""
        if text[:1] != "b" or text != text.lower():
            raise ValueError("not a CID in lowercase base32")
        return cls.from_binary(base64.b32decode(text[1:].upper() + "=" * (-(len(text) - 1) % 8)))


class BlockStore:
    """A content-addressed store in memory.

    It finds bytes by their hash, whatever the codec of the CID that asks
    (section 11): what a raw CID and a record CID with the same hash name is
    one byte string, and the store holds it once.
    """

    def __init__(self):
        """A store without blocks."""
        self.blocks = {}  # from the BLAKE3 hash of a block to its bytes

    def __contains__(self, cid):
        """Whether the store holds bytes for the hash of `cid`."""
        return cid.digest in self.blocks

    def __getitem__(self, cid):
        """The bytes of a block that the store is known to hold. A reader asks `fetch` instead."""
        return self.blocks[cid.digest]

    def __len__(self):
        """The number of blocks."""
        return len(self.blocks)

    def get(self, cid):
        """The bytes that the store holds for `cid`, or None. They are whatever was put there."""
        return self.blocks.get(cid.digest)

    def put(self, cid, data):
        """Hold `data` as the bytes of `cid`, without checking that they hash to it."""
        self.blocks[cid.digest] = data

    def put_raw(self, data):
        """Store bytes as a raw block; return its CID."""
        return self._put(CODEC_RAW, data)

    def put_record(self, value):
        """Store a DRISL value as a record; return its CID."""
        return self._put(CODEC_RECORD, encode(value))

    def _put(self, codec, data):
        """Store a block under the CID that its bytes and its codec give it."""
        cid = Cid(codec, blake3(data))
        self.put(cid, data)
        return cid

    def update(self, other):
        """Take every block of another store."""
        self.blocks.update(other.blocks)


# =============================================================================
# Section 1.2: DRISL
#
# In Python: `int` is an integer, `bytes` a byte string, `str` a text string,
# `list` a list, `dict` a map, `Cid` a link and `None` null. Those are the
# values that the format writes. DRISL has more, which a reader decodes before
# it turns them down: a boolean is a `bool`, a negative integer an `int` below
# zero, and a link with a SHA-256 digest a `Sha256Link`.
#
# Beware that in Python a `bool` is an `int`, and `True == 1`. Whatever reads a
# decoded value as an unsigned integer asks `is_uint`, which no boolean passes.
# =============================================================================

LINK_PREFIX = bytes.fromhex("d82a582500")  # tag 42, a byte string of 37 bytes, its first byte
MAX_NESTING = 126  # lists and maps inside one another, the outermost included


@dataclasses.dataclass(frozen=True)
class Sha256Link:
    """A link with a SHA-256 digest: DRISL has such links, and this format admits none.

    The decoder hands one on as a value of a kind of its own, never as a
    `Cid`, so that every place that takes a link turns it down by its own rule
    (sections 1.2 and 4.5).
    """

    codec: int
    digest: bytes

    def binary(self):
        """CID version 1, the codec, SHA-256 (0x12), the digest length (0x20), the digest."""
        return bytes((0x01, self.codec, HASH_SHA256, 0x20)) + self.digest


class NotDrisl(ValueError):
    """Bytes that are not one DRISL value: what the first step of reading a block rejects."""


def _head(major, argument):
    """The shortest head of the major type that holds the argument."""
    if argument < 24:
        return bytes((major << 5 | argument,))
    for info, size in ((24, 1), (25, 2), (26, 4), (27, 8)):
        if argument < 1 << 8 * size:
            return bytes((major << 5 | info,)) + argument.to_bytes(size, "big")
    raise ValueError("the argument does not fit in a head")


def encode(value):
    """The one encoding of a DRISL value.

    The format writes unsigned integers, strings, lists, maps, links to its
    own two kinds of block and null. The rest of DRISL is encoded here only to
    make, in the self-test, what a reader must turn down.
    """
    if value is None:
        return b"\xf6"
    if value is False or value is True:
        return b"\xf5" if value else b"\xf4"
    if isinstance(value, (Cid, Sha256Link)):
        return LINK_PREFIX + value.binary()
    if type(value) is int and -(1 << 63) <= value < 1 << 63:
        return _head(0, value) if value >= 0 else _head(1, -1 - value)
    if isinstance(value, bytes):
        return _head(2, len(value)) + value
    if isinstance(value, str):
        utf8 = value.encode("utf-8")
        return _head(3, len(utf8)) + utf8
    if isinstance(value, list):
        return _head(4, len(value)) + b"".join(map(encode, value))
    if isinstance(value, dict) and all(isinstance(key, str) for key in value):
        pairs = [(encode(key), encode(item)) for key, item in value.items()]
        pairs.sort(key=lambda pair: (len(pair[0]), pair[0]))
        return _head(5, len(pairs)) + b"".join(key + item for key, item in pairs)
    raise TypeError(f"not a DRISL value: {value!r}")


def decode(data):
    """Decode one DRISL value: the first of the two steps in which a reader reads a block.

    Everything that section 1.2 lists as not DRISL is rejected with NotDrisl.
    What is decoded may still not be what belongs in its place: a boolean, a
    negative integer and a SHA-256 link are DRISL, and are for the second step
    to turn down.
    """
    value, end = _decode_item(data, 0, 0)
    if end != len(data):
        raise NotDrisl("trailing bytes")
    return value


def _take(data, pos, length):
    """The `length` bytes at `pos`, all of which must be there."""
    if pos + length > len(data):
        raise NotDrisl("the bytes end before the value does")
    return data[pos:pos + length]


_SIMPLE_VALUES = {0xF4: False, 0xF5: True, 0xF6: None}


def _decode_item(data, pos, depth):
    """Decode the value at `pos`, which is inside `depth` lists and maps.

    Return the value and the position after it.
    """
    initial = _take(data, pos, 1)[0]
    major, info = initial >> 5, initial & 0x1F
    if major == 7:
        if initial in _SIMPLE_VALUES:
            return _SIMPLE_VALUES[initial], pos + 1
        raise NotDrisl("a float" if 25 <= info <= 27
                       else "a simple value other than false, true and null")
    # The head: an argument in the first byte, or in the 1, 2, 4 or 8 bytes after it.
    if info < 24:
        argument, pos = info, pos + 1
    elif info <= 27:
        size = 1 << info - 24
        argument = int.from_bytes(_take(data, pos + 1, size), "big")
        if argument < (24 if size == 1 else 1 << 4 * size):
            raise NotDrisl("a head that is not the shortest for its argument")
        pos += 1 + size
    else:
        raise NotDrisl("an indefinite length" if info == 31 else "a reserved head")
    if major in (0, 1):
        if argument >= 1 << 63:
            raise NotDrisl("an integer outside -2^63 .. 2^63 - 1")
        return (argument if major == 0 else -1 - argument), pos
    if major == 2:
        return _take(data, pos, argument), pos + argument
    if major == 3:
        try:
            return _take(data, pos, argument).decode("utf-8"), pos + argument
        except UnicodeDecodeError:
            raise NotDrisl("a text string that is not UTF-8") from None
    if major == 6:
        if argument != 42:
            raise NotDrisl("a tag other than 42")
        wrapped, pos = _decode_item(data, pos, depth)
        return _decode_link(wrapped), pos
    if depth == MAX_NESTING:
        raise NotDrisl(f"lists and maps nested more than {MAX_NESTING} deep")
    if major == 4:
        items = []
        for _ in range(argument):
            item, pos = _decode_item(data, pos, depth + 1)
            items.append(item)
        return items, pos
    pairs, previous = {}, None
    for _ in range(argument):
        start = pos
        key, pos = _decode_item(data, pos, depth + 1)
        if not isinstance(key, str):
            raise NotDrisl("a map key that is not a text string")
        order = (pos - start, data[start:pos])  # by encoded length, then bytewise
        if previous is not None and order <= previous:
            raise NotDrisl("map keys that are not sorted, or that repeat")
        previous = order
        pairs[key], pos = _decode_item(data, pos, depth + 1)
    return pairs, pos


def _decode_link(wrapped):
    """The link that tag 42 wraps: a zero byte, then one of the four CIDs that DRISL allows."""
    if (isinstance(wrapped, bytes) and len(wrapped) == 37 and wrapped[:2] == b"\x00\x01"
            and wrapped[2] in (CODEC_RAW, CODEC_RECORD) and wrapped[4] == 0x20):
        if wrapped[3] == HASH_BLAKE3:
            return Cid(wrapped[2], wrapped[5:])
        if wrapped[3] == HASH_SHA256:
            return Sha256Link(wrapped[2], wrapped[5:])
    raise NotDrisl("tag 42 around something that is not one of the four CIDs behind a zero byte")


# =============================================================================
# Sections 4.5, 7 and 10: reading a block
#
# A reader trusts nothing that it is given, and keeps three things apart
# (section 4.5): that the bytes of a block hash to the CID that named it
# (`fetch`); that the bytes are DRISL (`decode_block`), and that the value is
# what belongs in the place it was reached from (the rule of each place, in
# the sections below); and that two things with equal CIDs are equal, which it
# takes on trust for BLAKE3 alone.
#
# What it turns down, it turns down with one of the classes of error that
# README.md lists.
# =============================================================================

LEAF_TYPE, BRANCH_TYPE = "vc.cov.prolly.leaf", "vc.cov.prolly.branch"
FILE_TYPE = "vc.cov.fs.x1.file"
DELTA_TYPE = "vc.cov.fs.x1.delta"

# The kinds of record that the format defines (section 10.1), and the fields of each.
RECORD_FIELDS = {
    LEAF_TYPE: {"$type", "entries"},
    BRANCH_TYPE: {"$type", "children"},
    FILE_TYPE: {"$type", "children"},
    DELTA_TYPE: {"$type", "profile", "basisTree", "resultTree", "changes"},
}


class Rejected(Exception):
    """A reader turns down what it was given.

    `kind` is the class of error, `why` says what is wrong, in words, and
    `block` is the CID of the block at fault, when there is one: a reader
    that lacks a block says which (section 8.4).
    """

    def __init__(self, kind, why, block=None):
        """A rejection of that class, for that reason, about that block."""
        super().__init__(kind, why)
        self.kind, self.why, self.block = kind, why, block


def fetch(store, cid):
    """The bytes of the block that `cid` names, from a store that is not trusted.

    A block that the store lacks is `missing`, which is neither an absent
    path nor a malformed block (section 7). Bytes that do not hash to the CID
    are not the block. That they do says nothing of what they are.
    """
    data = store.get(cid)
    if data is None:
        raise Rejected("missing", f"{cid} is not in the store", cid)
    if blake3(data) != cid.digest:
        raise Rejected("hash", f"the bytes under {cid} do not hash to it", cid)
    return data


def decode_block(data, cid=None):
    """The DRISL value of the bytes of a block: the first step of section 1.2, for a reader.

    Bytes that are not DRISL are `malformed`, in whatever place they were
    found. The second step is the rule of that place. `cid` is the CID that
    named the bytes, if one did.
    """
    try:
        return decode(data)
    except NotDrisl as error:
        raise Rejected("malformed", f"{cid or 'the value'} is not DRISL: {error}", cid) from None


def typed_record(value, wanted, cid=None):
    """Read a DRISL value as the record of `$type` `wanted`, with exactly its fields.

    This is the rule where a file index node or a delta record belongs
    (section 10). A record with a `$type` that the format does not define is
    `unsupported`: it may be valid under another format. Anything else that is
    not the record wanted is `malformed`, a record of this format of another
    kind included. Where a map node belongs, the rule is the map reader's.
    """
    kind = value.get("$type") if isinstance(value, dict) else None
    if isinstance(kind, str) and kind not in RECORD_FIELDS:
        raise Rejected("unsupported", f"{cid or 'the value'} is a record of $type {kind!r},"
                       " which this format does not define", cid)
    if kind != wanted or value.keys() != RECORD_FIELDS[wanted]:
        raise Rejected("malformed", f"{cid or 'the value'} is not a record of $type {wanted},"
                       " with its fields only", cid)
    return value


def is_uint(value):
    """Whether a DRISL value is an unsigned integer. A boolean is not one."""
    return type(value) is int and value >= 0


def is_byte_string(value):
    """Whether a DRISL value is a byte string."""
    return isinstance(value, bytes)


def is_raw_link(value):
    """Whether a DRISL value is a link of this format to a raw block."""
    return isinstance(value, Cid) and value.codec == CODEC_RAW


def is_record_link(value):
    """Whether a DRISL value is a link of this format to a record."""
    return isinstance(value, Cid) and value.codec == CODEC_RECORD


def is_anything(_value):
    """The rule that every DRISL value passes."""
    return True


def _shaped(items, *rules):
    """Whether `items` is a list of lists, each with one member for each rule, which it passes."""
    return isinstance(items, list) and all(
        isinstance(item, list) and len(item) == len(rules)
        and all(rule(member) for rule, member in zip(rules, item))
        for item in items)


# =============================================================================
# Section 2: profiles
# =============================================================================

_PROFILE_ID = re.compile(r"vc\.cov\.fs\.x1\.source\.c(0|[1-9][0-9]*)\.f([1-9][0-9]*)")


class Profile(typing.NamedTuple):
    """A profile of the family: its ID, the chunk size `C` and the index fan-out `F`."""

    profile_id: str
    chunk_size: int
    fanout: int


def parse_profile(profile_id):
    """The profile `vc.cov.fs.x1.source.c<chunkBits>.f<fanoutBits>` with that ID."""
    match = _PROFILE_ID.fullmatch(profile_id)
    if match:
        chunk_bits, fanout_bits = int(match[1]), int(match[2])
        if chunk_bits <= 30 and fanout_bits <= 16:
            return Profile(profile_id, 1 << chunk_bits, 1 << fanout_bits)
    raise ValueError(f"not a profile ID of this family: {profile_id!r}")


# =============================================================================
# Section 3: names and paths
# =============================================================================


def is_name(name):
    """Whether a byte string is a name: 1 to 255 bytes, no 0x00, no `/`, neither `.` nor `..`."""
    return (1 <= len(name) <= 255 and 0x00 not in name and 0x2F not in name
            and name not in (b".", b".."))


def path_key(path):
    """The path key of a path, which is a sequence of names: the names joined by 0x00."""
    return b"\x00".join(path)


def display_path(path):
    r"""The display form of a path as the reports print it.

    Names are joined by `/`. A byte outside 0x20..=0x7e, and the backslash,
    is written `\xNN`.
    """
    return "/".join(
        "".join(chr(byte) if 0x20 <= byte <= 0x7E and byte != 0x5C else f"\\x{byte:02x}"
                for byte in name)
        for name in path)


# =============================================================================
# Section 4: files
#
# A content link is of one of two kinds, which are different things
# (section 4.4). A raw CID is a flat CID: the hash of the bytes themselves,
# the same under every profile. A record CID is a manifest: the root of the
# index that one profile makes of the bytes. `is_raw_link` and
# `is_record_link` tell them apart, and nothing takes the one for the other.
# =============================================================================


def store_file(store, profile, content):
    """Store the content of a file in the layout of section 4.1; return its content link."""
    chunk_size, fanout = profile.chunk_size, profile.fanout
    if len(content) <= chunk_size:
        return store.put_raw(content)
    chunks = (content[start:start + chunk_size] for start in range(0, len(content), chunk_size))
    items = [[len(chunk), store.put_raw(chunk)] for chunk in chunks]
    while len(items) > 1:
        groups = (items[start:start + fanout] for start in range(0, len(items), fanout))
        items = [[sum(length for length, _link in group),
                  store.put_record({"$type": FILE_TYPE, "children": group})]
                 for group in groups]
    return items[0][1]


def index_height(store, link):
    """The number of index levels above the chunks of a file of our own: 0 for one raw block."""
    height = 0
    while link.codec == CODEC_RECORD:
        link = decode(store[link])["children"][0][1]
        height += 1
    return height


def height_for(profile, size):
    """The height that section 4.1 states for a file of `size` bytes: 0 for at most one chunk."""
    chunks = -(-size // profile.chunk_size)
    height = 0
    while profile.fanout ** height < chunks:
        height += 1
    return height


EMPTY_FILE = Cid(CODEC_RAW, blake3(b""))  # the one content link of a file without bytes


def is_content_link(profile, link, size):
    """Whether `link` can be the content link of a file of `size` bytes.

    This is what sections 4.3 and 5.1 know of a content link before a block
    is read: a raw CID for at most one chunk, and for no bytes the raw CID of
    the empty byte string and no other; a record CID for more than one chunk.
    """
    if size == 0:
        return link == EMPTY_FILE
    return is_raw_link(link) if size <= profile.chunk_size else is_record_link(link)


def _expect_content_link(profile, link, size):
    """Reject a pair of content link and size that no entry of the profile can hold."""
    if not is_entry(profile, [KIND_FILE, link, size]):
        raise Rejected("entry", f"{link} is not the content link of a file of {size} bytes")


def _read_chunk(store, link, held):
    """The raw block at `link`, which must have the `held` bytes that its parent records."""
    data = fetch(store, link)
    if len(data) != held:
        raise Rejected("malformed", f"{link} has {len(data)} bytes, not {held}", link)
    return data


def _read_index_node(store, profile, link, level, held):
    """The children of the index node at `link`, at `level`, which holds `held` bytes.

    A child of a node at level 1 is a chunk; above that, it is a node one
    level down. Every child but the last holds as many bytes as a full node
    of its level, and the last one the remainder (section 4.3).
    """
    span = profile.chunk_size * profile.fanout ** (level - 1)
    count = -(-held // span)
    lengths = [span] * (count - 1) + [held - span * (count - 1)]
    is_child_link = is_raw_link if level == 1 else is_record_link
    children = typed_record(decode_block(fetch(store, link), link), FILE_TYPE, link)["children"]
    if not (_shaped(children, is_uint, is_child_link)
            and [length for length, _child in children] == lengths):
        raise Rejected("malformed",
                       f"{link} is not the index node of {held} bytes at level {level}", link)
    return children


def verify_file(store, profile, link, size):
    """Read and check every block of the file of `size` bytes under a content link (section 4.3).

    Whether the link can be that of a file of this size is known before a
    block is read: it is what makes the pair an entry, in section 5.1. The
    root of the index is at the level that section 4.1 states for the size,
    and each node and chunk is checked against what its parent records.
    """
    _expect_content_link(profile, link, size)
    _verify_content(store, profile, link, height_for(profile, size), size, set())


def _verify_content(store, profile, link, level, held, verified):
    """Check all that is under a link for `held` bytes: a chunk at level 0, else an index node.

    `verified` remembers what has been checked: a few blocks can stand for a
    very long file, and a block that occurs several times is read once.
    """
    if (link, level, held) in verified:
        return
    if level == 0:
        _read_chunk(store, link, held)
    else:
        for length, child in _read_index_node(store, profile, link, level, held):
            _verify_content(store, profile, child, level - 1, length, verified)
    verified.add((link, level, held))


def read_range(store, profile, link, size, start, end):
    """The bytes `[start, end)` of the file of `size` bytes under a content link (section 7).

    The index nodes on the way and the chunks that the range touches are read
    and checked, and no other block. What is returned is bounded by what was
    asked for, however few blocks stand for it.
    """
    _expect_content_link(profile, link, size)
    if not 0 <= start <= end <= size:
        raise ValueError(f"the range {start}..{end} is not within a file of {size} bytes")
    if start == end:
        return b""  # an empty range touches no block
    return b"".join(_read_under(store, profile, link, height_for(profile, size), size, start, end))


def _read_under(store, profile, link, level, held, start, end):
    """Yield, in order, the bytes `[start, end)` of the `held` bytes under a link."""
    if level == 0:
        yield _read_chunk(store, link, held)[start:end]
        return
    span = profile.chunk_size * profile.fanout ** (level - 1)
    children = _read_index_node(store, profile, link, level, held)
    for index in range(start // span, -(-end // span)):  # the child at an offset, by arithmetic
        length, child = children[index]
        offset = index * span
        yield from _read_under(store, profile, child, level - 1, length,
                               max(start - offset, 0), min(end - offset, length))


def flat_cid(store, profile, link, size):
    """The flat CID of the bytes of a file: the raw CID of its whole byte stream (section 4.4).

    The content link of a file of at most one chunk is its flat CID. That of
    a larger file is a manifest, and nothing in a manifest states the flat
    CID: the one way from a manifest to it is this, to read every byte under
    the manifest, each chunk checked, and to hash the stream.
    """
    return Cid(CODEC_RAW, blake3(read_range(store, profile, link, size, 0, size)))


# =============================================================================
# Section 5.1: directory entries
# =============================================================================

KIND_FILE, KIND_EXECUTABLE, KIND_SYMLINK, KIND_DIRECTORY = range(4)
KIND_NAMES = ("file", "executable", "symlink", "directory")  # as the fixtures spell the kinds


def is_entry(profile, value):
    """Whether a DRISL value is an entry of the profile."""
    if not isinstance(value, list) or not value or not is_uint(value[0]):
        return False
    kind, fields = value[0], value[1:]
    if kind in (KIND_FILE, KIND_EXECUTABLE):
        return (len(fields) == 2 and is_uint(fields[1]) and fields[1] < 1 << 63
                and is_content_link(profile, *fields))
    if kind == KIND_SYMLINK:
        return (len(fields) == 1 and is_byte_string(fields[0])
                and 1 <= len(fields[0]) <= 4095 and 0x00 not in fields[0])
    if kind == KIND_DIRECTORY:
        return len(fields) == 1 and is_record_link(fields[0])
    return False


def entry(profile, kind, *fields):
    """The entry of that kind with those fields, which must make an entry of the profile."""
    value = [kind, *fields]
    if not is_entry(profile, value):
        raise ValueError(f"not an entry of {profile.profile_id}: {value!r}")
    return value


# =============================================================================
# Section 5.2: the Prolly map
# =============================================================================

NODE_MAX_ITEMS = 1024
NODE_MIN_ITEMS = 2  # a node with fewer items, the last one included, is not ended by a hash
BOUNDARY_BELOW = (1 << 32) // 64
MAX_LEVELS = 256  # the level of a node goes into the hash as one byte


def _ends_node(level, key, held):
    """Whether the item with that key ends its node, which holds `held` items with it.

    It does when the node holds 1024 items; or when it holds at least 2 and
    the first four bytes of the hash of the level byte and the key are below
    2^32 / 64.
    """
    return held == NODE_MAX_ITEMS or (
        held >= NODE_MIN_ITEMS
        and int.from_bytes(blake3(bytes((level,)) + key)[:4], "big") < BOUNDARY_BELOW)


def _cut(level, items):
    """Cut the items of a level, in order, into nodes. An item is a list that has its key first."""
    nodes, node = [], []
    for item in items:
        node.append(item)
        if _ends_node(level, item[0], len(node)):
            nodes.append(node)
            node = []
    if node:
        nodes.append(node)
    return nodes


def _store_node(store, level, node):
    """Store a node; return the item `[first_key, count, link]` that stands for it a level up.

    `count` is the number of entries of the map under the node, however many levels down.
    """
    if level == 0:
        record, count = {"$type": LEAF_TYPE, "entries": node}, len(node)
    else:
        record = {"$type": BRANCH_TYPE, "children": node}
        count = sum(child_count for _first_key, child_count, _link in node)
    return [node[0][0], count, store.put_record(record)]


def store_map(store, entries):
    """Store the Prolly map that holds `entries`, a dict from key to value; return its root."""
    if not entries:
        return store.put_record({"$type": LEAF_TYPE, "entries": []})
    level, items = 0, [[key, entries[key]] for key in sorted(entries)]
    while True:
        nodes = [_store_node(store, level, node) for node in _cut(level, items)]
        if len(nodes) == 1:
            return nodes[0][2]
        level, items = level + 1, nodes


def map_levels(store, root):
    """The CIDs of the nodes of a map of our own, level by level from the root down."""
    levels, level = [], [root]
    while level:
        levels.append(level)
        level = [link for node in level
                 for _first_key, _count, link in decode(store[node]).get("children", [])]
    return levels


def read_map(store, root, wrong):
    """Read the whole Prolly map at `root`; return its `(key, value)` pairs in key order.

    Every node is checked as "Reading" in section 5.2 requires. A map that
    is not the one that the builder makes of its entries is rejected with the
    class `wrong`: what that class is depends on what the map is for. A value
    is any DRISL value: what it must be is for the user of the map to say.
    """
    return _read_node(store, root, wrong, None, None, 0)[1]


def _read_node(store, link, wrong, recorded, following, depth):
    """Read the node at `link` and all under it; return its level and the pairs under it.

    `recorded` is the `[first_key, count]` that its parent records for the
    node, or None at the root. `following` is the first key of the node after
    it in its level, or None for the last node of a level.
    """
    def unless(condition, fault):
        """Reject the map unless the condition holds of this node."""
        if not condition:
            raise Rejected(wrong, f"the map node {link} {fault}", link)

    unless(depth < MAX_LEVELS, "is deeper than any map goes")
    node = decode_block(fetch(store, link), link)
    # Section 10: where a map node belongs, anything that is not one is a fault of the map,
    # a record of another `$type` included, whether the format defines that `$type` or not.
    kind = node.get("$type") if isinstance(node, dict) else None
    unless(isinstance(kind, str) and kind in (LEAF_TYPE, BRANCH_TYPE)
           and node.keys() == RECORD_FIELDS[kind], "is not a map node, with its fields only")
    if kind == LEAF_TYPE:
        items = node["entries"]
        unless(_shaped(items, is_byte_string, is_anything), "has entries that are not [key, value]")
        unless(items or recorded is None, "is a leaf without entries, and not the root")
        held = len(items)
    else:
        items = node["children"]
        unless(_shaped(items, is_byte_string, is_uint, is_record_link)
               and all(count >= 1 for _first_key, count, _child in items),
               "has children that are not [first_key, count of 1 or more, link to a record]")
        unless(items, "is a branch without children")
        unless(len(items) > 1 or recorded is not None, "is a root branch with a single child")
        held = sum(count for _first_key, count, _child in items)
    keys = [item[0] for item in items]
    unless(all(key < after for key, after in zip(keys, keys[1:])),
           "has keys that do not strictly increase")
    unless(recorded is None or recorded == [keys[0], held],
           "does not start at the first_key, or hold the count, that its parent records")
    unless(following is None or not keys or keys[-1] < following,
           "has a key at or above the first_key of the node after it")
    if kind == LEAF_TYPE:
        level, pairs = 0, [tuple(item) for item in items]
    else:
        levels, pairs = set(), []
        for index, (first_key, count, child) in enumerate(items):
            after = items[index + 1][0] if index + 1 < len(items) else following
            child_level, child_pairs = _read_node(
                store, child, wrong, [first_key, count], after, depth + 1)
            levels.add(child_level)
            pairs += child_pairs
        unless(len(levels) == 1, "has leaves at different depths under it")
        level = levels.pop() + 1
    for position, key in enumerate(keys, 1):
        final = position == len(keys)
        unless(_ends_node(level, key, position) == final or (final and following is None),
               "is not cut where the chunking rule cuts")
    return level, pairs


# =============================================================================
# Section 6: trees
# =============================================================================


def store_tree(store, directory):
    """Store a tree and return its root.

    The tree is given as a dict from each name to its entry, or to such a dict
    for a directory under it.
    """
    entries = {}
    for name, node in directory.items():
        if not is_name(name):
            raise ValueError(f"not a name: {name!r}")
        if isinstance(node, dict):
            node = [KIND_DIRECTORY, store_tree(store, node)]
        entries[name] = node
    return store_map(store, entries)


def read_directory(store, profile, root):
    """Read the directory at `root`: a canonical map from names to entries. Return it as a dict."""
    entries = dict(read_map(store, root, "malformed"))
    for name, value in entries.items():
        if not is_name(name):
            raise Rejected("name", f"{name!r}, in the directory {root}, is not a name")
        if not is_entry(profile, value):
            raise Rejected("entry", f"the value at {name!r}, in the directory {root}, is no entry")
    return entries


def verify_tree(store, profile, root):
    """Read and check every block of the tree at `root`. If this returns, the tree is valid."""
    for kind, *fields in read_directory(store, profile, root).values():
        if kind == KIND_DIRECTORY:
            verify_tree(store, profile, *fields)
        elif kind != KIND_SYMLINK:
            verify_file(store, profile, *fields)


# =============================================================================
# Section 8: deltas
# =============================================================================


def changes(store, profile, basis, result, p=()):
    """Yield the canonical edits `(path key, edit)` between two trees (section 8.3).

    `basis` and `result` are the roots of the two directories at path `p`. An
    edit is `None`, to remove the entry at the path, or the entry to set there.
    The names `b`, `r`, `p`, `n`, `eb` and `er` are those of the specification.
    """
    b, r = read_directory(store, profile, basis), read_directory(store, profile, result)
    for n in sorted(b.keys() | r.keys()):
        eb, er = b.get(n), r.get(n)
        if eb == er:
            continue
        if eb is not None and er is not None and eb[0] == er[0] == KIND_DIRECTORY:
            yield from changes(store, profile, eb[1], er[1], (*p, n))
        elif er is None:
            yield path_key((*p, n)), None
        else:
            yield path_key((*p, n)), er


def store_delta(store, profile, basis, result):
    """Store the delta record from the tree `basis` to the tree `result`; return its CID."""
    return store.put_record({
        "$type": DELTA_TYPE,
        "profile": profile.profile_id,
        "basisTree": basis,
        "resultTree": result,
        "changes": store_map(store, dict(changes(store, profile, basis, result))),
    })


def decode_delta(data, cid=None):
    """Decode the bytes of a delta record (section 8.1), of a profile that the format defines.

    `cid` is the CID that named the bytes, if one did.
    """
    record = typed_record(decode_block(data, cid), DELTA_TYPE, cid)
    links = [record[field] for field in ("basisTree", "resultTree", "changes")]
    if not (isinstance(record["profile"], str) and all(map(is_record_link, links))):
        raise Rejected("malformed", "a delta record with a field that is not of its type", cid)
    try:
        parse_profile(record["profile"])
    except ValueError as error:
        raise Rejected("unsupported", str(error), cid) from None
    return record


def apply_delta(store, profile, basis, delta):
    """Apply the delta record at `delta` to the tree at `basis`; return the root of the result.

    This is section 8.4, with each of its checks. A replay reads the delta
    record, the change map, and each directory of the basis that an edit lies
    in, every node of it. It reads nothing else: not what the entries of the
    change map link to, which are taken by their links, and not what the
    entries that stay link to. So a store can replay a delta before it has
    the new content, and then holds the root of a result without all that is
    under it. A block that the replay needs and the store lacks is named in
    the rejection. Nothing is stored unless the delta is accepted.
    """
    if not is_record_link(delta):
        raise Rejected("malformed", f"{delta} is not the CID of a record", delta)
    record = decode_delta(fetch(store, delta), delta)
    if record["profile"] != profile.profile_id:
        raise Rejected("profile-mismatch", f"the delta is for {record['profile']}")
    if record["basisTree"] != basis:
        raise Rejected("basis-mismatch", f"the delta starts from {record['basisTree']}")
    edits = read_map(store, record["changes"], "map")
    for key, edit in edits:
        if not all(map(is_name, key.split(b"\x00"))):
            raise Rejected("malformed-change", f"{key!r} is not the key of a path below the root")
        if edit is not None and not is_entry(profile, edit):
            raise Rejected("malformed-change", f"the edit at {key!r} is neither null nor an entry")
    for (key, _edit), (after, _edit_after) in zip(edits, edits[1:]):
        if after.startswith(key + b"\x00"):
            raise Rejected("invalid-delta:edit-below-edit", f"{after!r} lies under {key!r}")
    built = BlockStore()
    result = _apply_edits(store, profile, basis, dict(edits), built)
    if result != record["resultTree"]:
        raise Rejected("result-mismatch", f"the edits make {result}, not {record['resultTree']}")
    store.update(built)
    return result


def _apply_edits(store, profile, root, edits, built):
    """The root of the directory at `root` after `edits`, which must be canonical for it.

    `edits` goes from path key, as seen from this directory, to edit. A
    directory without edits is not read. The nodes of the directories that
    change are stored in `built`.
    """
    if not edits:
        return root
    entries = read_directory(store, profile, root)
    below = {}
    for key, edit in edits.items():
        name, separator, rest = key.partition(b"\x00")
        old = entries.get(name)
        if separator:
            if old is None:
                raise Rejected("invalid-delta:missing-parent", f"nothing at {name!r} in {root}")
            if old[0] != KIND_DIRECTORY:
                raise Rejected("invalid-delta:parent-not-directory",
                               f"{name!r} in {root} is not a directory")
            below.setdefault(name, {})[rest] = edit
        elif edit is None:
            if old is None:
                raise Rejected("invalid-delta:remove-absent", f"nothing at {name!r} in {root}")
            del entries[name]
        elif edit == old:
            raise Rejected("invalid-delta:set-equal", f"{name!r} in {root} is that entry already")
        elif old is not None and edit[0] == old[0] == KIND_DIRECTORY:
            raise Rejected("invalid-delta:set-directory-over-directory",
                           f"{name!r} in {root} is a directory already")
        else:
            entries[name] = edit
    for name, edits_below in below.items():
        root_below = _apply_edits(store, profile, entries[name][1], edits_below, built)
        entries[name] = [KIND_DIRECTORY, root_below]
    return store_map(built, entries)


# =============================================================================
# Section 11: links and closures
# =============================================================================


def _links_in(value):
    """Yield the links in a decoded DRISL value, in encoding order and with repeats."""
    if isinstance(value, (Cid, Sha256Link)):
        yield value
    elif isinstance(value, list):
        for item in value:
            yield from _links_in(item)
    elif isinstance(value, dict):
        for item in value.values():  # a decoded map keeps the order of its encoding
            yield from _links_in(item)


def outgoing_links(cid, data):
    """The outgoing links of the block `data` named by `cid`. A raw block has none."""
    return list(_links_in(decode(data))) if cid.codec == CODEC_RECORD else []


def copy_closure(source, target, root):
    """Copy the block that `root` names, and all that it links to, from one store to another.

    This needs no knowledge of the format: what a record links to are the
    links in its DRISL value. A raw block that the target has is skipped: it
    links to nothing, so to have its bytes is to have it. A record that the
    target has proves nothing of what is under it, for its bytes may be there
    as the content of a file, or as a root that a replay built before the new
    content was fetched: the links of every record are visited, each record
    once. A block is stored only after every block that it links to.

    Return the CIDs of the blocks that were stored, in the order in which they were.
    """
    stored, visited = [], set()

    def visit(cid):
        """Copy the block that `cid` names, after all that it links to."""
        if cid in visited:
            return
        visited.add(cid)
        held = cid in target
        if held and cid.codec == CODEC_RAW:
            return
        data = fetch(target if held else source, cid)
        if cid.codec == CODEC_RECORD:
            for link in _links_in(decode_block(data)):
                if not isinstance(link, Cid):
                    raise Rejected("malformed", f"{cid} links to a block under another hash", cid)
                visit(link)
        if not held:
            target.put(cid, data)
            stored.append(cid)

    visit(root)
    return stored


# =============================================================================
# The fixtures: what the JSON files beside this script ask for
# =============================================================================


def load_fixture(name):
    """The JSON file of that name beside this script."""
    with open(os.path.join(HERE, name), encoding="utf-8") as file:
        return json.load(file)


def counter32be(size):
    """The first `size` bytes of the 32-bit big-endian encodings of 0, 1, 2, ... in a row."""
    words = -(-size // 4)
    return struct.pack(f">{words}I", *range(words))[:size]


GENERATORS = {"counter32be": counter32be}


def _bytes(spec, field):
    """A byte string given as the UTF-8 of the text under `field`, or in hex under `field_hex`."""
    if field + "_hex" in spec:
        return bytes.fromhex(spec[field + "_hex"])
    return spec[field].encode("utf-8")


def _path(spec, field="path"):
    """A path, which the fixtures give as its names joined by `/`."""
    return _bytes(spec, field).split(b"/")


def _content(spec):
    """Content, given by exactly one of `text`, `hex`, or `generator` with `size`."""
    forms = [form for form in ("text", "hex", "generator") if form in spec]
    if forms == ["text"]:
        return spec["text"].encode("utf-8")
    if forms == ["hex"]:
        return bytes.fromhex(spec["hex"])
    if forms == ["generator"]:
        return GENERATORS[spec["generator"]](spec["size"])
    raise ValueError(f"content must be given by one of text, hex and generator, not by {forms}")


def _fill(template, i):
    """A template with each `{i:0N}` in it replaced by the index `i` as N decimal digits."""
    return re.sub(r"\{i:0([1-9])\}", lambda match: f"{i:0{match[1]}}", template)


# --- scenario.json: the acceptance scenario ---


def _expand(item):
    """Yield the items that an item of `origin` stands for: `count` of them for a template."""
    if "count" not in item:
        yield item
        return
    for i in range(item["count"]):
        yield {key.removesuffix("_template"):
               _fill(value, i) if key.endswith("_template") else value
               for key, value in item.items()}


def _locate(tree, path, create=False):
    """The directory that holds the entry at `path`, and the name of the entry in it.

    `tree` is a tree as nested dicts (see `store_tree`). With `create`, the
    directories on the way that are not there are made.
    """
    *parents, name = path
    for parent in parents:
        tree = tree.setdefault(parent, {}) if create else tree[parent]
    return tree, name


def _file(store, profile, kind, content):
    """Store content; return the entry of a file of that kind that holds it."""
    return entry(profile, kind, store_file(store, profile, content), len(content))


def put(store, profile, tree, item):
    """Set the entry at the path of `item` to a new entry of its kind: an `origin` item, or `put`.

    The directories on the way to it are implied, as `origin` implies them.
    """
    kind = KIND_NAMES.index(item["kind"])
    if kind == KIND_DIRECTORY:
        node = {}
    elif kind == KIND_SYMLINK:
        node = entry(profile, kind, _bytes(item, "target"))
    else:
        node = _file(store, profile, kind, _content(item))
    directory, name = _locate(tree, _path(item), create=True)
    directory[name] = node


def apply_op(store, profile, tree_named, tree, op):
    """Apply one op of a step list to `tree`. `tree_named` gives the scenario's trees by name."""
    if op["op"] == "put":
        put(store, profile, tree, op)
    elif op["op"] == "patch":
        directory, name = _locate(tree, _path(op))
        kind, link, size = directory[name]
        offset, patch = op["offset"], _content(op)
        if offset + len(patch) > size:
            raise ValueError("a patch must not change the length of the file")
        content = bytearray(read_range(store, profile, link, size, 0, size))
        content[offset:offset + len(patch)] = patch
        directory[name] = _file(store, profile, kind, bytes(content))
    elif op["op"] == "rename":
        directory, name = _locate(tree, _path(op, "from"))
        node = directory.pop(name)
        directory, name = _locate(tree, _path(op, "to"))
        directory[name] = node
    elif op["op"] == "remove":
        directory, name = _locate(tree, _path(op))
        del directory[name]
    elif op["op"] == "attach":
        source = op["content_of"]
        source_directory, source_name = _locate(tree_named(source["tree"]), _path(source))
        _kind, link, size = source_directory[source_name]
        directory, name = _locate(tree, _path(op))
        directory[name] = entry(profile, KIND_NAMES.index(op["kind"]), link, size)
    else:
        raise ValueError(f"unknown op: {op['op']!r}")


class Acceptance(typing.NamedTuple):
    """The acceptance scenario, stored: the roots and the delta records that it names."""

    store: BlockStore
    profile: Profile
    trees: dict  # from the name of a tree to its root
    deltas: dict  # from the name of a delta to the CID of its record


def build_acceptance(scenario):
    """Store the trees and the deltas that scenario.json names."""
    profile = parse_profile(scenario["profile"])
    store = BlockStore()
    origin = {}
    for item in scenario["origin"]:
        for expanded in _expand(item):
            put(store, profile, origin, expanded)
    built = {}

    def tree_named(name):
        """A named tree as nested dicts: the tree it is `from`, with its steps applied in order."""
        if name not in built:
            spec = scenario["trees"][name]
            tree = copy.deepcopy(origin if spec["from"] is None else tree_named(spec["from"]))
            for step in spec["steps"]:
                for op in scenario["steps"][step]:
                    apply_op(store, profile, tree_named, tree, op)
            built[name] = tree
        return built[name]

    trees = {name: store_tree(store, tree_named(name)) for name in scenario["trees"]}
    deltas = {name: store_delta(store, profile, trees[basis], trees[result])
              for name, (basis, result) in scenario["deltas"].items()}
    return Acceptance(store, profile, trees, deltas)


def unmet_expectations(expect, acceptance):
    """Yield a line for each expectation of scenario.json that does not hold of what was built."""
    store, profile, trees, deltas = acceptance
    records = {name: decode(store[cid]) for name, cid in deltas.items()}
    for kind, cases in expect.items():
        for case in cases:
            if kind == "same_tree":
                one, other = case
                if trees[one] != trees[other]:
                    yield f"same_tree: {one} is {trees[one]}, but {other} is {trees[other]}"
            elif kind == "same_delta":
                one, other = case
                if deltas[one] != deltas[other]:
                    yield f"same_delta: {one} is {deltas[one]}, but {other} is {deltas[other]}"
            elif kind == "empty_changes":
                edits = len(read_map(store, records[case]["changes"], "map"))
                if edits:
                    yield f"empty_changes: the change map of {case} holds {edits} edits"
            elif kind == "compose":
                # The form that needs no replay: the two deltas meet, and the composition is the
                # one delta record from the basis of the first to the result of the second.
                first, second, composed = case
                basis, result = records[first]["basisTree"], records[second]["resultTree"]
                if records[first]["resultTree"] != records[second]["basisTree"]:
                    yield f"compose: the result of {first} is not the basis of {second}"
                elif deltas[composed] != store_delta(store, profile, basis, result):
                    yield (f"compose: {composed} is not the delta record from the basis of {first}"
                           f" to the result of {second}")
            else:
                yield f"{kind}: not a kind of expectation that this script knows"


# --- layout.json and prolly.json ---


def build_layout(layout):
    """Store every case of layout.json. Return the store and `(profile, size, content link)`s."""
    store = BlockStore()
    generate = GENERATORS[layout["generator"]]
    cases = []
    for group in layout["cases"]:
        profile = parse_profile(group["profile"])
        for size in group["sizes"]:
            cases.append((profile, size, store_file(store, profile, generate(size))))
    return store, cases


def _prolly_keys(maps, count):
    """The first `count` keys of a group of maps of prolly.json, each with the index it is made from.

    The group takes every key of its template (`all`), or only the keys whose
    hash does not end a leaf (`no-leaf-boundaries`), by the rule of section 5.2.
    """
    index = 0
    for _ in range(count):
        while True:
            key = _fill(maps["key_template"], index).encode("utf-8")
            index += 1
            if maps["keys"] == "all" or not _ends_node(0, key, NODE_MIN_ITEMS):
                break
        yield key, index - 1


def build_prolly(spec):
    """Store each map of prolly.json in a store of its own. Yield its group, entries, store and root."""
    for maps in spec["maps"]:
        if maps["keys"] not in ("all", "no-leaf-boundaries"):
            raise ValueError(f"prolly.json: unknown keys {maps['keys']!r}")
        for count in maps["counts"]:
            entries = dict(_prolly_keys(maps, count))
            store = BlockStore()
            yield maps["keys"], entries, store, store_map(store, entries)


# --- invalid.golden.json: what a reader must accept and reject ---


def _read_case(case):
    """Do what a case asks of a reader. Return the root of the result, in text, for an `apply`."""
    what = case["what"]
    if what == "name":
        if not is_name(bytes.fromhex(case["hex"])):
            raise Rejected("name", "the bytes are not a name")
        return None
    if what == "delta":
        decode_delta(bytes.fromhex(case["hex"]))
        return None
    if what not in ("entry", "file", "apply"):
        raise ValueError(f"this script has no reader for a case of the kind {what!r}")
    try:
        profile = parse_profile(case["profile"])
    except ValueError as error:
        raise Rejected("unsupported", str(error)) from None
    if what == "entry":
        if not is_entry(profile, decode_block(bytes.fromhex(case["hex"]))):
            raise Rejected("entry", "the value is not an entry of the profile")
        return None
    store = BlockStore()  # which holds what the case lists, whether or not it hashes to its CID
    for cid, data in case["blocks"].items():
        store.put(Cid.from_text(cid), bytes.fromhex(data))
    if what == "file":
        verify_file(store, profile, Cid.from_text(case["link"]), case["size"])
        return None
    basis, delta = Cid.from_text(case["basis"]), Cid.from_text(case["delta"])
    return str(apply_delta(store, profile, basis, delta))


def disagreement(case):
    """A line that says what this reader makes of a case, if that is not what the case expects.

    What is compared is the outcome, `ok` or the class of error; and, for a
    delta that applies, the root of the result.
    """
    try:
        outcome, root, why = "ok", _read_case(case), ""
    except Rejected as rejected:
        outcome, root, why = rejected.kind, None, f" ({rejected.why})"
    except (KeyError, TypeError, ValueError) as error:
        outcome, root, why = "no outcome", None, f" (the case cannot be read: {error!r})"
    if (outcome, root) == (case.get("expect"), case.get("result")):
        return None
    expected = str(case.get("expect")) + (
        f" and the root {case['result']}" if "result" in case else "")
    computed = outcome + (f" and the root {root}" if root else "") + why
    return f"{case.get('what')}: {case.get('name')}: expected {expected}, computed {computed}"


# =============================================================================
# The reports, in the format that README.md describes
# =============================================================================

REPORT_NAMES = ("acceptance", "layout", "prolly")  # <name>.report.json, <name>.golden.json
HEX_LIMIT = 256  # a larger raw block is reported by CID and length only


def describe_blocks(store, roots):
    """The `blocks` of a report: every block reachable from `roots`, by the text of its CID."""
    blocks, pending = {}, list(roots)
    while pending:
        cid = pending.pop()
        if str(cid) in blocks:
            continue
        data = store[cid]
        links = outgoing_links(cid, data)
        block = {"kind": "record" if cid.codec == CODEC_RECORD else "raw",
                 "length": len(data),
                 "links": [str(link) for link in links]}
        if cid.codec == CODEC_RECORD or len(data) <= HEX_LIMIT:
            block["hex"] = data.hex()
        blocks[str(cid)] = block
        pending.extend(links)
    return blocks


def describe_edit(edit):
    """An edit of a change map as a report gives it: `None`, or the entry by kind."""
    if edit is None:
        return None
    kind = KIND_NAMES[edit[0]]
    if edit[0] == KIND_SYMLINK:
        return {"kind": kind, "target_hex": edit[1].hex()}
    if edit[0] == KIND_DIRECTORY:
        return {"kind": kind, "link": str(edit[1])}
    return {"kind": kind, "link": str(edit[1]), "size": edit[2]}


def describe_delta(store, cid):
    """A delta as a report gives it, read back from its record and its change map."""
    record = decode(store[cid])
    return {
        "cid": str(cid),
        "basisTree": str(record["basisTree"]),
        "resultTree": str(record["resultTree"]),
        "changes": str(record["changes"]),
        "edits": [{"key_hex": key.hex(),
                   "path": display_path(key.split(b"\x00")),
                   "edit": describe_edit(edit)}
                  for key, edit in read_map(store, record["changes"], "map")],
    }


def acceptance_report(acceptance):
    """The report for scenario.json, to compare with acceptance.golden.json."""
    store, profile, trees, deltas = acceptance
    return {
        "profile": profile.profile_id,
        "trees": {name: str(root) for name, root in trees.items()},
        "deltas": {name: describe_delta(store, cid) for name, cid in deltas.items()},
        "blocks": describe_blocks(store, [*trees.values(), *deltas.values()]),
    }


def layout_report(store, cases):
    """The report for layout.json, to compare with layout.golden.json."""
    return {
        "cases": [{"profile": profile.profile_id, "size": size, "link": str(link),
                   "height": index_height(store, link)}
                  for profile, size, link in cases],
        "blocks": describe_blocks(store, [link for _profile, _size, link in cases]),
    }


def prolly_report(maps):
    """The report for prolly.json, to compare with prolly.golden.json."""
    cases = []
    for keys, entries, store, root in maps:
        nodes = [len(level) for level in map_levels(store, root)][::-1]  # the leaves first
        cases.append({"keys": keys, "count": len(entries), "root": str(root),
                      "height": len(nodes) - 1, "nodes": nodes})
    return {"cases": cases}


def compute_reports():
    """The reports by name, and a line for each expectation of the scenario that does not hold."""
    scenario = load_fixture("scenario.json")
    acceptance = build_acceptance(scenario)
    reports = {"acceptance": acceptance_report(acceptance),
               "layout": layout_report(*build_layout(load_fixture("layout.json"))),
               "prolly": prolly_report(build_prolly(load_fixture("prolly.json")))}
    return reports, list(unmet_expectations(scenario["expect"], acceptance))


# =============================================================================
# --selftest
#
# Each check yields a line for every failure. The encoder and the reader are
# checked by each other, and the reader on inputs made here that it must turn
# down. Where the specification leaves a choice, the check says so.
# =============================================================================


def _check_blake3():
    """The known answers: the hash of the first `length` bytes of 0, 1, ..., 250, 0, 1, ..."""
    for case in load_fixture("blake3-kat.json")["cases"]:
        data = bytes(i % 251 for i in range(case["length"]))
        if blake3(data).hex() != case["hash"]:
            yield f"wrong hash for {case['length']} bytes"


def _check_cid_text():
    """The text prefixes that the table of section 1.1 gives for the two kinds of block."""
    for codec, prefix in ((CODEC_RAW, "bafkr4i"), (CODEC_RECORD, "bafyr4i")):
        cid = Cid(codec, blake3(b""))
        if not (str(cid).startswith(prefix) and len(str(cid)) == 59):
            yield f"the text form of codec {codec:#04x} is {cid}, which does not start {prefix}"
        if Cid.from_text(str(cid)) != cid:
            yield f"{cid} does not read back from its text form"


# A value with every row of the table of section 1.2 and every size of head, and its encoding
# put together by hand. The keys are in the other order here: `b` sorts before `aa`.
_DIGEST = bytes(range(32))
_DRISL_VALUE = {"aa": None,
                "b": [23, 24, 256, 65536, 4294967296, b"\xff", "\u00e9", Cid(CODEC_RAW, _DIGEST)]}
_DRISL_ENCODING = bytes.fromhex(
    "a2" "6162" "88" "17" "1818" "190100" "1a00010000" "1b0000000100000000" "41ff" "62c3a9"
    "d82a582500" "01551e20" + _DIGEST.hex() + "626161" "f6")

# What DRISL has and the format never writes: a reader decodes it all the same.
_DRISL_UNWRITTEN = {
    "f4": False,
    "f5": True,
    "20": -1,
    "3818": -25,
    "3b7fffffffffffffff": -(1 << 63),
    "1b7fffffffffffffff": (1 << 63) - 1,
    "d82a582500" "01551220" + _DIGEST.hex(): Sha256Link(CODEC_RAW, _DIGEST),
    "d82a582500" "01711220" + _DIGEST.hex(): Sha256Link(CODEC_RECORD, _DIGEST),
    "81" * MAX_NESTING + "f4": functools.reduce(lambda value, _: [value], range(MAX_NESTING),
                                                False),
}

# What a decoder must reject as not DRISL, by section 1.2; and three things that the list of
# that section leaves out, which are not CBOR: a value cut short, a reserved head, a lone break.
_NOT_DRISL = {
    "a head longer than needed, of one byte": "1817",
    "a head longer than needed, of two bytes": "1900ff",
    "a head longer than needed, of four bytes": "1a0000ffff",
    "a head longer than needed, of eight bytes": "1b00000000ffffffff",
    "a length in a head longer than needed": "5801ff",
    "an indefinite-length list": "9fff",
    "an indefinite-length map": "bfff",
    "an indefinite-length byte string": "5f41ffff",
    "a map key that is a byte string": "a14161f6",
    "a map key that is an integer": "a100f6",
    "map keys out of order": "a26162f66161f6",
    "map keys in bytewise but not in length order": "a2626161f66162f6",
    "a map key twice": "a26161f66161f6",
    "text that is not UTF-8": "62c328",
    "text with a surrogate": "63eda080",
    "another tag": "c100",
    "tag 42 in a head longer than needed": "d9002a582500" "01551e20" + _DIGEST.hex(),
    "a link without the zero byte": "d82a5824" "01551e20" + _DIGEST.hex(),
    "a link behind a byte that is not zero": "d82a582501" "01551e20" + _DIGEST.hex(),
    "a link of another version": "d82a582500" "02551e20" + _DIGEST.hex(),
    "a link to a block of another codec": "d82a582500" "01701e20" + _DIGEST.hex(),
    "a link under another hash function": "d82a582500" "01551320" + _DIGEST.hex(),
    "a link with a shorter digest": "d82a582400" "01551e1f" + _DIGEST[1:].hex(),
    "tag 42 around a text string": "d82a6161",
    "a float of 16 bits": "f93e00",
    "a float of 32 bits": "fa3fc00000",
    "a float of 64 bits": "fb3ff8000000000000",
    "the simple value undefined": "f7",
    "the simple value 0": "e0",
    "a simple value in two bytes": "f8ff",
    "an integer of 2^63": "1b8000000000000000",
    "an integer of -2^63 - 1": "3b8000000000000000",
    "lists nested one deeper than may be": "81" * (MAX_NESTING + 1) + "f4",
    "maps nested one deeper than may be": "a16161" * (MAX_NESTING + 1) + "f4",
    "trailing bytes": "0000",
    "a string cut short": "4261",
    "a list cut short": "8200",
    "no bytes": "",
    "a reserved head": "1c",
    "a lone break": "ff",
}


def _check_drisl():
    """The sample value both ways, the values that are only read, and what is not DRISL."""
    if encode(_DRISL_VALUE) != _DRISL_ENCODING:
        yield "the encoding of the sample value is not the one put together by hand"
    if decode(_DRISL_ENCODING) != _DRISL_VALUE:
        yield "the sample encoding does not decode to the sample value"
    for encoding, value in _DRISL_UNWRITTEN.items():
        decoded = decode(bytes.fromhex(encoding))
        if decoded != value or type(decoded) is not type(value):  # True == 1, and is not 1
            yield f"{encoding[:40]} decodes to {decoded!r}"
        if encode(value).hex() != encoding:
            yield f"{value!r} does not encode to {encoding[:40]}"
    for what, encoding in _NOT_DRISL.items():
        try:
            decode(bytes.fromhex(encoding))
        except NotDrisl:
            continue
        yield f"the decoder accepts {what}: {encoding[:40]}"


def _check_names():
    """Names and path keys; and the escapes of the display form, which no golden edit needs."""
    if any(map(is_name, (b"", b".", b"..", b"a/b", b"a\x00b", b"x" * 256))):
        yield "something that is not a name passes for one"
    if not all(map(is_name, (b"...", b".a", b" ", b"\xff" * 255))):
        yield "a name is turned down"
    path = [b"caf\xe9-\xff.txt", b"a\\b ~"]
    if path_key(path) != b"caf\xe9-\xff.txt\x00a\\b ~":
        yield "a path key is not the names joined by 0x00"
    if display_path(path) != r"caf\xe9-\xff.txt/a\x5cb ~":
        yield f"the display form of a path comes out as {display_path(path)}"


def _check_records(store, roots):
    """Every record that can be reached from `roots` is in the form that the decoder accepts."""
    pending, seen = list(roots), set()
    while pending:
        cid = pending.pop()
        if cid in seen:
            continue
        seen.add(cid)
        if cid.codec == CODEC_RECORD and encode(decode(store[cid])) != store[cid]:
            yield f"{cid} does not decode and encode to itself"
        pending.extend(outgoing_links(cid, store[cid]))


def _outcome(read, *arguments):
    """What a reader makes of its arguments: `ok`, or the class of error that it rejects with."""
    try:
        read(*arguments)
    except Rejected as rejected:
        return rejected.kind
    return "ok"


def _rejections(what, read, *arguments):
    """Yield a line if a reader turns down something that this script wrote."""
    try:
        read(*arguments)
    except Rejected as rejected:
        yield f"the reader rejects {what} as {rejected.kind}: {rejected.why}"


class _WatchedStore(BlockStore):
    """A store with the blocks of another, which remembers what it is asked for."""

    def __init__(self, store):
        """A copy of `store`, not yet asked for anything."""
        super().__init__()
        self.update(store)
        self.asked = []  # the CID of each question, in order

    def get(self, cid):
        """Remember the question, and answer as any store does."""
        self.asked.append(cid)
        return super().get(cid)


def _check_layout():
    """Files have the height that section 4.1 states, are verified, and read back, in ranges too."""
    layout = load_fixture("layout.json")
    store, cases = build_layout(layout)
    yield from _check_records(store, [link for _profile, _size, link in cases])
    for profile, size, link in cases:
        what = f"the file of {size} bytes under {profile.profile_id}"
        content = GENERATORS[layout["generator"]](size)
        height = height_for(profile, size)
        if index_height(store, link) != height:
            yield f"{what} does not have an index of height {height}"
        yield from _rejections(what, verify_file, store, profile, link, size)
        cuts = sorted({0, 1, profile.chunk_size - 1, profile.chunk_size, size // 2, size - 1, size}
                      & set(range(size + 1)))
        for start, end in itertools.combinations_with_replacement(cuts, 2):
            if read_range(store, profile, link, size, start, end) != content[start:end]:
                yield f"{what} does not read back from {start} to {end}"
        # A read touches the index nodes on the way and the chunks that it covers: for one
        # byte, a node at each level and one chunk.
        watched = _WatchedStore(store)
        if size and (read_range(watched, profile, link, size, size - 1, size) != content[-1:]
                     or len(watched.asked) != height + 1):
            yield f"{what}: a read of its last byte asks for {len(watched.asked)} blocks"
    # Equal runs of chunks share blocks (section 4.3): 1024 equal chunks of 16 bytes and their
    # index of five levels are six blocks, and a full verification reads each of them once.
    profile, size = parse_profile("vc.cov.fs.x1.source.c4.f2"), 16 * 4 ** 5
    shared = BlockStore()
    link = store_file(shared, profile, bytes(size))
    watched = _WatchedStore(shared)
    yield from _rejections("a file of equal chunks", verify_file, watched, profile, link, size)
    if (len(shared), len(watched.asked)) != (6, 6):
        yield f"a file of equal chunks: {len(shared)} blocks, read {len(watched.asked)} times"


# Section 4.4 is checked under the profiles of layout.json and under these two, each of which
# shares its chunk size with one of them and has another fan-out.
_MORE_PROFILES = ("vc.cov.fs.x1.source.c4.f1", "vc.cov.fs.x1.source.c20.f1")
_MOST_CHUNKS = 4096  # a megabyte in 16-byte chunks is more blocks than a self-test should hash


def _check_flat_cids():
    """Section 4.4: the flat CID of bytes is the same under every profile; a manifest is not.

    The bytes are those of the files of layout.json, and of the big file of
    the scenario. Each is stored under every profile, unless that would cut
    it into too many chunks to hash here. Its flat CID, found by reading the
    chunks back through the content link and hashing the stream, is the raw
    CID of the generated bytes, whatever the profile. Two profiles give the
    bytes the same manifest only if they lay them out alike: in chunks of the
    same size, grouped alike, which a different fan-out still does when one
    node holds them all.
    """
    layout, scenario = load_fixture("layout.json"), load_fixture("scenario.json")
    generate = GENERATORS[layout["generator"]]
    profiles = [parse_profile(profile_id) for profile_id in dict.fromkeys(
        [group["profile"] for group in layout["cases"]] + [scenario["profile"], *_MORE_PROFILES])]
    sizes = {size for group in layout["cases"] for size in group["sizes"]}
    sizes |= {item["size"] for item in scenario["origin"]
              if item.get("generator") == layout["generator"]}
    store = BlockStore()
    for size in sorted(sizes):
        content = generate(size)
        expected = Cid(CODEC_RAW, blake3(content))
        manifests = {}
        for profile in profiles:
            chunks = -(-size // profile.chunk_size)
            if chunks > _MOST_CHUNKS:
                continue
            what = f"the file of {size} bytes under {profile.profile_id}"
            link = store_file(store, profile, content)
            if flat_cid(store, profile, link, size) != expected:
                yield f"{what} does not have the flat CID of its bytes"
            if (link == expected) != (chunks <= 1):
                yield f"{what} has a content link that is its flat CID, or a single chunk, not both"
            if chunks > 1:
                manifests[profile] = link
        for (one, one_link), (other, other_link) in itertools.combinations(manifests.items(), 2):
            chunks = -(-size // one.chunk_size)
            alike = one.chunk_size == other.chunk_size and (
                one.fanout == other.fanout or chunks <= min(one.fanout, other.fanout))
            if (one_link == other_link) != alike:
                yield (f"{size} bytes have {'different manifests' if alike else 'one manifest'}"
                       f" under {one.profile_id} and {other.profile_id}")


def _check_prolly():
    """The reader takes each map of prolly.json for the map of its entries."""
    for _keys, entries, store, root in build_prolly(load_fixture("prolly.json")):
        yield from _check_records(store, [root])
        try:
            if read_map(store, root, "map") != sorted(entries.items()):
                yield f"the map of {len(entries)} entries does not read back"
        except Rejected as rejected:
            yield f"the reader rejects the map of {len(entries)} entries: {rejected.why}"


def _check_acceptance():
    """What scenario.json expects; valid trees; edits in key order; deltas that replay."""
    scenario = load_fixture("scenario.json")
    acceptance = build_acceptance(scenario)
    store, profile, trees, deltas = acceptance
    yield from unmet_expectations(scenario["expect"], acceptance)
    yield from _check_records(store, [*trees.values(), *deltas.values()])
    for name, root in trees.items():
        yield from _rejections(f"the tree {name}", verify_tree, store, profile, root)
    for name, cid in deltas.items():
        record = decode(store[cid])
        basis, result = record["basisTree"], record["resultTree"]
        edits = list(changes(store, profile, basis, result))
        if edits != read_map(store, record["changes"], "map"):
            yield f"{name}: the change map does not hold the edits in the order they came out"
        yield from _rejections(f"the delta {name}", apply_delta, store, profile, basis, cid)


def _check_places():
    """The second step of section 1.2: DRISL that is not what belongs in the place it is in.

    Each place turns it down by its own rule. These are the cases that
    invalid.golden.json does not have: a boolean where an unsigned integer
    belongs, which Python would let pass, for `True == 1`; a SHA-256 link in
    a record; and what is not a map node where a map node belongs, which is a
    fault of the map and never `unsupported` (section 10).
    """
    profile = parse_profile("vc.cov.fs.x1.source.c4.f2")  # chunks of 16 bytes, a fan-out of 4
    store = BlockStore()
    chunk, tail = store.put_raw(bytes(16)), store.put_raw(b"!")
    sha256 = Sha256Link(CODEC_RECORD, _DIGEST)
    not_drisl = Cid(CODEC_RECORD, blake3(b"\xf9\x3e\x00"))  # a float
    store.put(not_drisl, b"\xf9\x3e\x00")

    def record(kind, field, *items):
        """Store a record of that `$type` with the items, each a list, under the field."""
        return store.put_record({"$type": kind, field: [list(item) for item in items]})

    # A map of two leaves: the first ends at a key that the chunking rule cuts after.
    cut = next(key for key in (b"k%04d" % i for i in range(10000)) if _ends_node(0, key, 2))
    first = record(LEAF_TYPE, "entries", (b"a", None), (cut, None))
    last = record(LEAF_TYPE, "entries", (b"z", None))
    twig = record("vc.cov.prolly.twig", "entries")  # no `$type` of this format
    basis = store_tree(store, {b"file": _file(store, profile, KIND_FILE, b"f")})
    fields = {"$type": DELTA_TYPE, "profile": profile.profile_id,
              "basisTree": basis, "resultTree": basis, "changes": twig}

    def entry_of(*value):
        """Read a list of those items as an entry of the profile."""
        if not is_entry(profile, list(value)):
            raise Rejected("entry", "not an entry")

    def file_of_17_bytes(*children, kind=FILE_TYPE):
        """Verify a file of 17 bytes under an index node with those children."""
        verify_file(store, profile, record(kind, "children", *children), 17)

    def map_with_count(count):
        """Read the map of the two leaves, with `count` as what the root records of the last."""
        root = record(BRANCH_TYPE, "children", (b"a", 2, first), (b"z", count, last))
        read_map(store, root, "map")

    def replay(change_map):
        """Apply to the basis a delta with that change map, which declares that nothing changes."""
        delta = store.put_record({**fields, "changes": change_map})
        apply_delta(store, profile, basis, delta)

    cases = (
        ("a file of one byte", "ok", entry_of, KIND_FILE, tail, 1),
        ("an entry of the kind true", "entry", entry_of, True, tail, 1),
        ("a file of the size true", "entry", entry_of, KIND_FILE, tail, True),
        ("an index node", "ok", file_of_17_bytes, (16, chunk), (1, tail)),
        ("a child of the length true", "malformed", file_of_17_bytes, (16, chunk), (True, tail)),
        ("a child under a SHA-256 link", "malformed", file_of_17_bytes,
         (16, chunk), (1, Sha256Link(CODEC_RAW, _DIGEST))),
        ("a map of two leaves", "ok", map_with_count, 1),
        ("a count that is true", "map", map_with_count, True),
        ("a count that is -1", "map", map_with_count, -1),
        ("a delta record", "ok", decode_delta, encode(fields)),
        ("a delta record with a SHA-256 link", "malformed", decode_delta,
         encode({**fields, "resultTree": sha256})),
        ("a $type that is not text", "malformed", decode_delta, encode({**fields, "$type": 1})),
        ("a delta without changes", "ok", replay, store_map(store, {})),
        ("an edit that is -1", "malformed-change", replay,
         record(LEAF_TYPE, "entries", (b"file", -1))),
        ("an edit that sets a directory by a SHA-256 link", "malformed-change", replay,
         record(LEAF_TYPE, "entries", (b"file", [KIND_DIRECTORY, sha256]))),
        ("a change map of a $type that the format does not define", "map", replay, twig),
        ("a directory of a $type that the format does not define", "malformed",
         read_directory, store, profile, twig),
        # Here the specification leaves the class open, `malformed` or `map`. This reader
        # reports what is not DRISL as `malformed` in every place: it is the first step.
        ("a change map that is not DRISL", "malformed", replay, not_drisl),
    )
    for what, expected, read, *arguments in cases:
        if _outcome(read, *arguments) != expected:
            yield f"{what}: expected {expected}, computed {_outcome(read, *arguments)}"


def _two_trees():
    """A store with a basis, a result and the delta between them, to replay and to copy.

    Under chunks of 16 bytes: an edit in a directory wide enough for several
    map nodes sets a file of several chunks, a directory is removed with what
    is in it, another is added, and the rest stays as it is.
    """
    profile = parse_profile("vc.cov.fs.x1.source.c4.f2")
    store = BlockStore()

    def file(content):
        """Store content; return the entry of a file that holds it."""
        return _file(store, profile, KIND_FILE, content)

    basis = {b"wide": {b"f%03d" % i: file(b"wide file %03d" % i) for i in range(200)},
             b"kept": {b"a": file(b"as it is")},
             b"gone": {b"b": file(b"to be removed")},
             b"link": entry(profile, KIND_SYMLINK, b"kept/a")}
    result = copy.deepcopy(basis)
    result[b"wide"][b"f100"] = file(bytes(range(100)))
    del result[b"gone"]
    result[b"new"] = {b"c": file(b"content that the basis lacks")}
    basis, result = store_tree(store, basis), store_tree(store, result)
    return store, profile, basis, result, store_delta(store, profile, basis, result)


def _check_replay():
    """Section 8.4: what a replay reads, what it does without, and how it says what it lacks."""
    store, profile, basis, result, delta = _two_trees()
    record = decode(store[delta])
    # What it needs: the record, the change map, and every directory of the basis that an edit
    # lies in. One of those directories has several nodes, and all of them are read.
    needed = {delta, *itertools.chain(*map_levels(store, record["changes"]))}
    for key, _edit in read_map(store, record["changes"], "map"):
        directory = basis
        for name in key.split(b"\x00")[:-1] + [None]:
            needed.update(itertools.chain(*map_levels(store, directory)))
            directory = name and read_directory(store, profile, directory)[name][1]
    if len(needed) < 6:
        yield "the trees of this check do not have a directory of several nodes on an edited path"
    watched = _WatchedStore(store)
    if apply_delta(watched, profile, basis, delta) != result:
        yield "the replay does not build the result"
    if set(watched.asked) != needed:
        yield f"the replay asks for {len(set(watched.asked))} blocks, and needs {len(needed)}"
    # A store with those blocks and no others replays the delta. It then holds the root of
    # the result, and not all that is under it.
    replica = BlockStore()
    for cid in needed:
        replica.put(cid, store[cid])
    if _outcome(apply_delta, replica, profile, basis, delta) != "ok" or result not in replica:
        yield "a store with what a replay needs, and nothing else, does not replay the delta"
    if _outcome(verify_tree, replica, profile, result) != "missing":
        yield "after the replay, the replica has content that it never fetched"
    # Without one of the blocks, the replay says which one it lacks, and changes nothing.
    for cid in needed:
        lacking = BlockStore()
        lacking.blocks = {digest: data for digest, data in store.blocks.items()
                          if digest != cid.digest}
        before = dict(lacking.blocks)
        try:
            apply_delta(lacking, profile, basis, delta)
            yield f"the replay does without {cid}"
        except Rejected as rejected:
            if (rejected.kind, rejected.block) != ("missing", cid):
                yield f"without {cid}, the replay reports {rejected.kind} of {rejected.block}"
        if lacking.blocks != before:
            yield f"a delta that was rejected, without {cid}, changed the store"


def _check_copies():
    """Section 11: a copy takes no record that the target has as proof of what is under it."""
    store, profile, basis, result, delta = _two_trees()
    changes_root = decode(store[delta])["changes"]
    # Into an empty store goes everything, each block after the blocks that it links to.
    replica = BlockStore()
    stored = copy_closure(store, replica, basis)
    for index, cid in enumerate(stored):
        if not set(outgoing_links(cid, store[cid])) <= set(stored[:index]):
            yield f"{cid} was stored before a block that it links to"
    yield from _rejections("the copy of the basis", verify_tree, replica, profile, basis)
    if copy_closure(store, replica, basis):
        yield "a second copy of the same tree stores blocks"
    # The replica replays a delta that came with its change map and without the new content.
    # It then has the root of the result. A copy of the result still brings what is missing.
    for cid in (delta, *itertools.chain(*map_levels(store, changes_root))):
        replica.put(cid, store[cid])
    if _outcome(apply_delta, replica, profile, basis, delta) != "ok" or result not in replica:
        yield "the replica does not replay the delta"
    if _outcome(verify_tree, replica, profile, result) != "missing":
        yield "the replica has the new content before it was copied"
    if not copy_closure(store, replica, result):
        yield "a copy stores nothing under a root that the target has"
    yield from _rejections("the copy of the result", verify_tree, replica, profile, result)
    # A store finds bytes by their hash, whatever the codec: one that holds the bytes of a
    # directory node as the content of a file has that node, and nothing of what it links to.
    other = BlockStore()
    as_content = other.put_raw(store[result])
    if as_content == result or result not in other:
        yield "a store does not find the bytes of a record that it holds as a raw block"
    copy_closure(store, other, result)
    yield from _rejections("the copy under a record held as content", verify_tree,
                           other, profile, result)
    # A raw block links to nothing, even when its bytes are those of a record.
    if copy_closure(store, BlockStore(), as_content) != [as_content]:
        yield "the copy of a raw block follows links in its bytes"


def _check_invalid():
    """The cases of invalid.golden.json: what a reader accepts, and how it rejects the rest."""
    if not os.path.exists(os.path.join(HERE, "invalid.golden.json")):
        yield "invalid.golden.json is missing"
        return
    yield from filter(None, map(disagreement, load_fixture("invalid.golden.json")["cases"]))


def selftest():
    """Run the checks; return the exit status."""
    checks = (
        ("BLAKE3 known answers (blake3-kat.json)", _check_blake3),
        ("CID text form (section 1.1)", _check_cid_text),
        ("DRISL, as written and as read (section 1.2)", _check_drisl),
        ("names and paths (section 3)", _check_names),
        ("file layout (sections 4.1 to 4.3, layout.json)", _check_layout),
        ("flat CIDs and manifests (section 4.4, layout.json and scenario.json)", _check_flat_cids),
        ("Prolly maps of several levels (section 5.2, prolly.json)", _check_prolly),
        ("trees and deltas (sections 5 to 9, scenario.json)", _check_acceptance),
        ("DRISL that is not what belongs in its place (sections 1.2 and 10)", _check_places),
        ("what a replay reads, and what it says it lacks (section 8.4)", _check_replay),
        ("copies between stores (section 11)", _check_copies),
        ("what a reader accepts and rejects (invalid.golden.json)", _check_invalid),
    )
    status = 0
    for title, check in checks:
        failures = list(check())
        print(("FAIL  " if failures else "ok    ") + title)
        for failure in failures:
            print("      " + failure)
        if failures:
            status = 1
    return status


# =============================================================================
# --emit and --check
# =============================================================================

MISMATCH_LINES = 20  # at most this many lines of differences are printed for a report


def _print_unmet(unmet):
    """Say which expectations of the scenario do not hold; return the exit status they call for."""
    for line in unmet:
        print(f"scenario.json: expectation not met: {line}")
    return 1 if unmet else 0


def emit(directory):
    """Write `<name>.report.json` for each report into `directory`; return the exit status."""
    reports, unmet = compute_reports()
    os.makedirs(directory, exist_ok=True)
    for name in REPORT_NAMES:
        path = os.path.join(directory, f"{name}.report.json")
        with open(path, "w", encoding="utf-8") as file:
            file.write(json.dumps(reports[name], indent=1, sort_keys=True) + "\n")
        print(f"wrote {path}")
    return _print_unmet(unmet)


def _brief(value):
    """A JSON value on a line, cut short."""
    text = json.dumps(value)
    return text if len(text) <= 72 else text[:69] + "..."


def differences(golden, computed, where=""):
    """Yield a line for each place where two JSON values differ. `blocks` come last."""
    if isinstance(golden, dict) and isinstance(computed, dict):
        for key in sorted(golden.keys() | computed.keys(), key=lambda key: (key == "blocks", key)):
            here = f"{where}.{key}" if where else key
            if key not in computed:
                yield f"{here}: only in the golden file"
            elif key not in golden:
                yield f"{here}: only computed here"
            else:
                yield from differences(golden[key], computed[key], here)
    elif isinstance(golden, list) and isinstance(computed, list):
        if len(golden) != len(computed):
            yield f"{where}: {len(golden)} items in the golden file, {len(computed)} computed here"
        for index, (golden_item, computed_item) in enumerate(zip(golden, computed)):
            yield from differences(golden_item, computed_item, f"{where}[{index}]")
    elif type(golden) is not type(computed) or golden != computed:
        yield f"{where}: golden {_brief(golden)}, computed {_brief(computed)}"


def compare_report(name, report):
    """Compare a report with its golden file: a summary, and a line for each difference."""
    lines = list(differences(load_fixture(f"{name}.golden.json"), report))
    if not lines:
        return f"equal to {name}.golden.json", []
    shown = lines[:MISMATCH_LINES]
    if len(lines) > MISMATCH_LINES:
        shown.append(f"... and {len(lines) - MISMATCH_LINES} more")
    return f"{len(lines)} differences from {name}.golden.json", shown


def compare_invalid():
    """Read every case of invalid.golden.json: a summary, and a line for each disagreement."""
    lines, agreeing, cases = [], {}, {}
    for case in load_fixture("invalid.golden.json")["cases"]:
        line = disagreement(case)
        what = case.get("what")
        cases[what] = cases.get(what, 0) + 1
        agreeing[what] = agreeing.get(what, 0) + (line is None)
        lines += [line] if line else []
    by_kind = ", ".join(f"{what} {agreeing[what]} of {count}" for what, count in cases.items())
    return (f"{sum(agreeing.values())} of {sum(cases.values())} cases agree with"
            f" invalid.golden.json ({by_kind})"), lines


def check():
    """Compare the reports and the reader with the golden files, a line each; return the status.

    The status is 2 if a golden file is missing, else 1 if anything disagrees, else 0.
    """
    reports, unmet = compute_reports()
    disagreed, missing = bool(_print_unmet(unmet)), False
    for name in (*REPORT_NAMES, "invalid"):
        if not os.path.exists(os.path.join(HERE, f"{name}.golden.json")):
            print(f"{name}: {name}.golden.json is missing")
            missing = True
            continue
        summary, lines = (compare_invalid() if name == "invalid"
                          else compare_report(name, reports[name]))
        print(f"{name}: {summary}")
        for line in lines:
            print("  " + line)
        disagreed = disagreed or bool(lines)
    return 2 if missing else 1 if disagreed else 0


def main():
    """Run the mode that the command line asks for; return the exit status."""
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--check", action="store_true",
                      help="compare the reports and the reader with the golden files (the default)")
    mode.add_argument("--emit", metavar="DIR",
                      help="write acceptance.report.json, layout.report.json and "
                           "prolly.report.json to DIR")
    mode.add_argument("--selftest", action="store_true",
                      help="check BLAKE3 against its known answers, and this script against itself")
    args = parser.parse_args()
    if args.selftest:
        return selftest()
    if args.emit is not None:
        return emit(args.emit)
    return check()


if __name__ == "__main__":
    sys.exit(main())
