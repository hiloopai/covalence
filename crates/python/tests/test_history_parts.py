"""Replay Lean's cut, lookup and geometry cases at the CAS reader boundary."""

import base64
import gzip
import json
from dataclasses import asdict, replace
from hashlib import sha1, sha256
from pathlib import Path

import pytest
from covalence import Cas, Cid
from covalence.history import Manifest, Source, load, verify
from covalence.history.commoncrawl import CommonCrawl, lookup
from covalence.history.osm import Osm, bbox, history, _pbf

V = json.loads((Path(__file__).resolve().parents[3] / 'prototypes/cas-provider-laws/vectors/history-parts.json').read_text())
URL = 'http://example.org/'
FEED = 'https://example.org/monaco/updates'
FILE = 'crawl-data/CC-MAIN-2024-10/segments/1.2/warc/CC-MAIN-1.warc.gz'


def utc(n):
    return f'2024-02-29T00:00:0{n}Z'


def pin(data):
    return Source(URL, 'part', len(data), sha256(data).hexdigest(), 'test')


def archive(n, revisit=False, trailing=b'', date=None):
    def digest(data):
        return base64.b32encode(sha1(data).digest()).decode()
    body = b'HTTP/1.1 200 OK\r\n\r\n' + (b'' if revisit else b'payload')
    h = {'WARC-Type': 'revisit' if revisit else 'response', 'WARC-Date': date or utc(n),
         'WARC-Record-ID': f'<urn:test:{n}>', 'WARC-Target-URI': URL,
         'WARC-Payload-Digest': 'sha1:'+digest(b'payload'), 'WARC-Block-Digest': 'sha1:'+digest(body),
         'Content-Length': str(len(body))}
    if revisit:
        h['WARC-Refers-To'] = '<urn:test:1>'
    raw = ('WARC/1.0\r\n'+''.join(f'{k}: {v}\r\n' for k,v in h.items())+'\r\n').encode()+body+b'\r\n\r\n'+trailing
    data = gzip.compress(raw, mtime=0)
    row = dict(filename=FILE, offset='0', length=str(len(data)), url=URL, digest=digest(b'payload'))
    cdx = gzip.compress(f'org,example)/ 2024022900000{n} {json.dumps(row)}\n'.encode(), mtime=0)
    return CommonCrawl(cdx, 0, FILE, 0), data


def test_captures_and_revisit():
    cas = Cas.memory()
    a, data = archive(1)
    one = load(cas, pin(data), a, data)
    b, revisit = archive(2, True)
    two = load(cas, pin(revisit), b, revisit)
    for t, expected in V['capture']:
        capture = lookup(cas, [two, one], URL, utc(t))
        if expected is None:
            assert capture is None
        else:
            assert capture.record == gzip.decompress([data, revisit][expected-1])
            assert capture.payload == b'payload'
            assert capture.state == ('response' if expected == 1 else 'resolved-revisit')
    unresolved = lookup(cas, [two], URL, utc(2))
    assert unresolved.payload is None and unresolved.state == 'unresolved-revisit'
    verify(cas, pin(revisit), b, Manifest.from_dict(asdict(two)))
    for wrong in (False, 0.0, '0'):
        wire = asdict(two)
        wire['derived']['cursor']['offset'] = wrong
        with pytest.raises(ValueError):
            Manifest.from_dict(wire)


def test_archive_boundaries():
    a, good = archive(1)
    for adapter, raw in [archive(1, trailing=b'x'), archive(1, date='2024-02-30T00:00:00Z'),
                         (a, good[:-1]), (a, good+b'\0'), (a, good+good), (replace(a, offset=1), good),
                         (replace(a, cdx=a.cdx+b'\0'), good)]:
        with pytest.raises(ValueError):
            load(Cas.memory(), pin(raw), adapter, raw)


def change(cas, seq, xml, feed=FEED, cut=None):
    data = gzip.compress(f'<osmChange version="0.6">{xml}</osmChange>'.encode(), mtime=0)
    return load(cas, pin(data), Osm(feed, seq, cut or utc(seq), False), data)


def test_osm_cut_and_geometry_vectors():
    cas = Cas.memory()
    # A decoded baseline projection with the same schema as the osmium-backed
    # external fixture. No system osmium binary is required by these unit cases.
    nodes = ''.join(f'<node id="{i}" version="1" timestamp="{utc(1)}" lon="0.000000{x}" lat="0.000000{y}"/>'
                    for i, ((x,y), _) in enumerate(V['bbox'], 1))
    way = f'<way id="12" version="1" timestamp="{utc(1)}"><nd ref="1"/></way>'
    base = replace(change(cas, 1, '<create>'+nodes+way+'</create>'), input_schema=Osm(FEED, 1, utc(1), True).input_schema)
    for seq, identical, same_feed, later, ok in V['sequence']:
        diff = base if identical else change(cas, seq, '', FEED if same_feed else FEED+'/other', utc(2 if later else 1))
        if ok:
            assert history(cas, [base,diff], 'way', 12, diff.derived.cursor['utc'])[0].version == 1
        else:
            with pytest.raises(ValueError):
                history(cas, [base,diff], 'way', 12, utc(1))
    deleted = change(cas, 2, f'<delete><node id="1" version="2" timestamp="{utc(2)}"/></delete>')
    before = bbox(cas, [base,deleted], utc(1), (0,0,2,2))
    assert before.nodes == [i for i, (_,valid) in enumerate(V['bbox'], 1) if valid]
    assert before.ways == [12] and not before.missing
    after = bbox(cas, [base,deleted,deleted], utc(2), (0,0,2,2))
    assert after.nodes == before.nodes[1:] and not after.ways and after.missing == [(12,1)]
    assert [v.visible for v in history(cas, [base,deleted], 'node', 1, utc(2))] == [True,False]
    wire = asdict(deleted)
    wire['derived']['cursor']['sequence'] = 2.0
    with pytest.raises(ValueError):
        Manifest.from_dict(wire)
    wire = asdict(deleted)
    wire['derived']['roots']['objects'] = str(Cid.of(b''))
    with pytest.raises(ValueError):
        Manifest.from_dict(wire)


def test_osm_framing():
    import zlib
    blob = b'\x10\x01\x1a\x09'+zlib.compress(b'x')
    def frame(kind):
        header = b'\x0a'+bytes([len(kind)])+kind+b'\x18'+bytes([len(blob)])
        return len(header).to_bytes(4,'big')+header+blob
    framed = frame(b'OSMHeader')+frame(b'OSMData')
    _pbf(framed)
    for bad in (framed[:-1], framed+b'x', framed+b'\0\0\0\0'):
        with pytest.raises(ValueError):
            _pbf(bad)
    a = Osm(FEED, 1, utc(1), False)
    for data in [gzip.compress(b'<osmChange version="0.6"/>')+b'\0',
                 gzip.compress(b'<osmChange version="0.6"/>x'),
                 gzip.compress(b'<osmChange version="0.6"><create><node id="1" version="1" timestamp="2024-02-30T00:00:00Z"/></create></osmChange>')]:
        with pytest.raises((ValueError, SyntaxError)):
            load(Cas.memory(), pin(data), a, data)
