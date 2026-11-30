"""Look up exact WARC records in a bounded selection of Common Crawl CDXJ ranges."""

import base64
import hashlib
import json
import re
from dataclasses import dataclass

from covalence import Cid, Value
from . import Projection, _count, _string
from ._parts import block, checked_manifest, inflate, root_types, stamp


def _headers(data):
    first, *lines = data.split(b'\r\n')
    headers = {}
    for line in lines:
        key, sep, value = line.partition(b':')
        key = key.decode('ascii').lower()
        if not sep or not re.fullmatch('[a-z0-9-]+', key) or key in headers:
            raise ValueError('invalid or duplicate WARC header')
        headers[key] = value.strip(b' \t').decode('utf-8')
    return first, headers


def _digest(data):
    return 'sha1:' + base64.b32encode(hashlib.sha1(data).digest()).decode()


@dataclass(frozen=True)
class CommonCrawl:
    """Index one complete gzip WARC member using its pinned CDX block and row."""

    cdx: bytes
    line: int  # zero-based line in decompressed CDXJ member
    filename: str
    offset: int
    input_schema = 'commoncrawl.cdxj+warc-response-revisit/1'
    translation = 'commoncrawl.capture/v1'

    @staticmethod
    def _validate_projection(schema, d):
        root_types(d, {'captures': 'dag-cbor', 'cdx': 'raw'})
        if schema != CommonCrawl.input_schema or d.cursor.keys() != {'boundary', 'filename', 'offset', 'length', 'line', 'utc'}:
            raise ValueError('invalid Common Crawl projection')
        c = d.cursor
        if c['boundary'] != 'end-of-member' or not re.fullmatch(r'crawl-data/CC-MAIN-[0-9]{4}-[0-9]{2}/segments/[0-9.]+/warc/[A-Za-z0-9-]+\.warc\.gz', _string(c['filename'])):
            raise ValueError('expected complete crawl-data WARC range')
        for k in ('offset', 'length', 'line'):
            _count(c[k])
        if not c['length']:
            raise ValueError('empty range')
        stamp(c['utc'])

    def derive(self, cas, data):
        """Check record framing, CDX identity and digests before publishing the index."""
        _count(self.line)
        _count(self.offset)
        lines = inflate(self.cdx).splitlines()
        _, timestamp, text = lines[self.line].split(b' ', 2)
        row = json.loads(text)
        record = inflate(data)
        header, sep, body = record.partition(b'\r\n\r\n')
        version, h = _headers(header)
        length = h['content-length']
        if (not sep or version not in (b'WARC/1.0', b'WARC/1.1') or not re.fullmatch('[0-9]+', length)
                or len(body) != int(length) + 4 or body[-4:] != b'\r\n\r\n'):
            raise ValueError('invalid WARC framing')
        body = body[:-4]
        utc, url, kind = stamp(h['warc-date']), h['warc-target-uri'], h['warc-type']
        if (row['filename'], row['offset'], row['length'], row['url'], timestamp.decode(), 'sha1:' + row['digest']) != (
                self.filename, str(self.offset), str(len(data)), url, re.sub('[-:TZ]', '', utc), h['warc-payload-digest']):
            raise ValueError('CDX does not describe this range/record')
        if _digest(body) != h['warc-block-digest']:
            raise ValueError('wrong WARC block digest')
        payload = None
        if kind == 'response':
            http, sep, payload = body.partition(b'\r\n\r\n')
            if not sep or not http.startswith(b'HTTP/') or _digest(payload) != h['warc-payload-digest']:
                raise ValueError('unsupported HTTP framing or wrong payload digest')
        elif kind != 'revisit':
            raise ValueError('expected WARC response or revisit')
        ref_date = h.get('warc-refers-to-date')
        if ref_date is not None:
            stamp(ref_date)
        value = [utc, kind, h['warc-record-id'], h['warc-payload-digest'], cas.put(record),
                 None if payload is None else cas.put(payload), h.get('warc-refers-to'),
                 h.get('warc-refers-to-target-uri'), ref_date]
        return Projection({'captures': str(cas.put_map([(url.encode(), Value(value))])),
                           'cdx': str(cas.put(self.cdx))},
                          dict(boundary='end-of-member', filename=self.filename, offset=self.offset,
                               length=len(data), line=self.line, utc=utc))


@dataclass(frozen=True)
class Capture:
    """An exact decompressed record; payload is absent for an unresolved revisit."""

    utc: str
    record_id: str
    record: bytes
    state: str
    payload: bytes | None


def lookup(cas, manifests, url: str, utc: str) -> Capture | None:
    """Find the latest exact URL at or before UTC; record ID breaks timestamp ties."""
    stamp(utc)
    manifests = tuple(manifests)

    def rows(target):
        for m in manifests:
            checked_manifest(m, CommonCrawl)
            v = cas.map_get(Cid(m.derived.roots['captures']), target.encode())
            if v is not None:
                yield v.to_native()

    entry = max((r for r in rows(url) if r[0] <= utc), key=lambda r: (r[0], r[2]), default=None)
    if entry is None:
        return None
    ts, kind, rid, digest, raw, payload, ref_id, ref_url, ref_ts = entry
    state = 'response'
    if kind == 'revisit':
        state = 'unresolved-revisit'
        for r in rows(ref_url or url):
            if (r[1] == 'response' and r[3] == digest and (not ref_id or r[2] == ref_id)
                    and (not ref_ts or r[0] == ref_ts) and (ref_id or (ref_url and ref_ts))):
                payload, state = r[5], 'resolved-revisit'
                break
    return Capture(ts, rid, block(cas, raw), state, None if payload is None else block(cas, payload))
