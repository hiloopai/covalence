"""Shared validation for the bounded real-history profiles."""

import zlib

from covalence import Cid
from . import _string
from .wikipedia import _timestamp


def inflate(data, window=31, limit=32 << 20):
    decoder = zlib.decompressobj(window)
    try:
        raw = decoder.decompress(data, limit + 1)
    except zlib.error as e:
        raise ValueError('invalid compressed member') from e
    if len(raw) > limit or not decoder.eof or decoder.unused_data:
        raise ValueError('oversize, incomplete or trailing compressed bytes')
    return raw


def root_types(derived, expected):
    if derived.roots.keys() != expected.keys():
        raise ValueError('wrong derived roots')
    for name, codec in expected.items():
        cid = Cid(derived.roots[name])
        if (cid.codec.name, cid.hash.name, len(cid.digest)) != (codec, 'blake3', 32):
            raise ValueError('wrong derived CID kind')


def checked_manifest(manifest, cls):
    manifest._validate()
    if manifest.translation != cls.translation:
        raise ValueError('wrong history translation')


def stamp(value):
    return _timestamp(_string(value))


def block(cas, cid):
    value = cas.get(cid)
    if value is None:
        raise ValueError(f'missing block: {cid}')
    return value
