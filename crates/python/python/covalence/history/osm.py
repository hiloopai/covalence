"""Query observed OSM versions and node/way membership at regional replication cuts."""

import json
import re
import subprocess
from dataclasses import dataclass
from typing import cast
from xml.etree import ElementTree as ET

from covalence import Cid, Value
from . import Projection, _count, _string
from ._parts import block, checked_manifest, inflate, root_types, stamp

_KINDS = {'node': b'n', 'way': b'w', 'relation': b'r'}
_BASE = 'osmium.pbf-snapshot/zlib-v1'
_DIFF = 'osmChange.0.6/gzip-v1'


def _varint(b, i):
    n = 0
    for shift in range(0, 32, 7):
        if i >= len(b):
            break
        v = b[i]
        n |= (v & 127) << shift
        i += 1
        if v < 128:
            return n, i
    raise ValueError('invalid PBF size')


def _pbf(data):
    # libosmium tolerates a partial final frame header. Consume every byte of
    # this deliberately narrow Geofabrik profile before passing it to osmium.
    i, frames, expanded = 0, 0, 0
    while i < len(data):
        n = int.from_bytes(data[i:i+4], 'big')
        hdr = data[i+4:i+4+n]
        prefix = b'\x0a\x09OSMHeader\x18' if not frames else b'\x0a\x07OSMData\x18'
        if not hdr.startswith(prefix) or len(hdr) != n:
            raise ValueError('invalid PBF frame header')
        size, end = _varint(hdr, len(prefix))
        i += 4+n
        blob = data[i:i+size]
        if len(blob) != size or end != n or not blob.startswith(b'\x10'):
            raise ValueError('unsupported PBF blob')
        raw_size, at = _varint(blob, 1)
        if blob[at:at+1] != b'\x1a' or raw_size > 32 << 20:
            raise ValueError('expected zlib PBF blob')
        length, at = _varint(blob, at+1)
        expanded += raw_size
        if expanded > 64 << 20 or len(blob) != at+length or len(inflate(blob[at:], 15, raw_size)) != raw_size:
            raise ValueError('invalid PBF blob length')
        i += size
        frames += 1
    if frames < 2:
        raise ValueError('missing OSM data frames')


def _osmium(data, *args):
    return subprocess.run(['osmium', *args, '-F', 'pbf', '-'], input=data, stdout=subprocess.PIPE,
                          check=True).stdout


def _positive(s):
    if not re.fullmatch(r'[1-9][0-9]*', s) or int(s) >= 1 << 63:
        raise ValueError('expected positive OSM ID or version')
    return int(s)


def _e7(s, maximum):
    if not re.fullmatch(r'-?[0-9]+(?:\.[0-9]{1,7})?', s):
        raise ValueError('invalid OSM coordinate')
    whole, _, frac = s.lstrip('-').partition('.')
    value = int(whole + frac.ljust(7, '0'))
    if value > maximum * 10**7:
        raise ValueError('coordinate outside world')
    return -value if s.startswith('-') else value


@dataclass(frozen=True)
class Osm:
    """Project one pinned regional baseline or change at its published sequence and UTC."""

    feed: str
    sequence: int
    utc: str
    baseline: bool
    translation = 'osm.regional-cut/v1'

    @property
    def input_schema(self):
        """Name the wire format expected for this part."""
        return _BASE if self.baseline else _DIFF

    @staticmethod
    def _validate_projection(schema, d):
        root_types(d, {'objects': 'dag-cbor', 'geometry': 'dag-cbor'})
        c = d.cursor
        if schema not in (_BASE, _DIFF) or c.keys() != {'boundary', 'sequence', 'utc', 'feed', 'objects'} or c['boundary'] != 'end-of-sequence':
            raise ValueError('expected a complete OSM cut')
        _count(c['objects'])
        _count(c['sequence'])
        stamp(c['utc'])
        if not _string(c['feed']).startswith('https://'):
            raise ValueError('expected regional replication feed URL')

    def derive(self, cas, data):
        """Retain observed versions and their source ordinals; PBF reads require osmium-tool."""
        stamp(self.utc)
        _count(self.sequence)
        if type(self.baseline) is not bool:
            raise ValueError('expected a boolean baseline selector')
        if self.baseline:
            _pbf(data)
            hdr = json.loads(_osmium(data, 'fileinfo', '-j'))['header']
            opt = hdr['option']
            if hdr['with_history'] or (opt['osmosis_replication_base_url'], opt['osmosis_replication_sequence_number'],
                    opt['osmosis_replication_timestamp']) != (self.feed, str(self.sequence), self.utc):
                raise ValueError('baseline differs from declared replication cut')
            xml = _osmium(data, 'cat', '-f', 'osm')
        else:
            xml = inflate(data)
        if b'<!DOCTYPE' in xml or b'\x00' in xml:
            raise ValueError('expected UTF-8 XML without a DTD')
        tree = ET.fromstring(xml.decode('utf-8'))
        if tree.tag != ('osm' if self.baseline else 'osmChange') or tree.get('version') != '0.6':
            raise ValueError('wrong OSM XML schema')
        groups = [('base', (e for e in tree if e.tag != 'bounds'))] if self.baseline else [(e.tag, e) for e in tree]
        records, geometry = {}, []
        ordinal = 0
        for action, group in groups:
            if action not in (('base',) if self.baseline else ('create', 'modify', 'delete')):
                raise ValueError('unknown replication action')
            for e in group:
                k, oid = _KINDS[e.tag], _positive(e.attrib['id'])
                version, ts = _positive(e.attrib['version']), stamp(e.attrib['timestamp'])
                if ts > self.utc:
                    raise ValueError('object timestamp after cut')
                live = action != 'delete' and e.get('visible', 'true') == 'true'
                if e.get('visible', 'true') not in ('true', 'false'):
                    raise ValueError('invalid visibility')
                shape = None
                if live and k == b'n':
                    shape = [_e7(e.attrib['lon'], 180), _e7(e.attrib['lat'], 90)]
                if live and k == b'w':
                    shape = [_positive(nd.attrib['ref']) for nd in e.findall('nd')]
                if live and k == b'r':
                    shape = [[m.attrib['type'], _positive(m.attrib['ref']), m.attrib['role']] for m in e.findall('member')]
                key = k + oid.to_bytes(8, 'big')
                rows = records.setdefault(key, [])
                if rows and version <= rows[-1][0]:
                    raise ValueError('non-increasing versions within a part')
                tags = [[t.attrib['k'], t.attrib['v']] for t in e.findall('tag')] if live else []
                rows.append([version, ts, live, shape, tags, ordinal])
                if k != b'r':
                    geometry.append([k.decode(), oid, shape])
                ordinal += 1
        objects = cas.put_map([(k, Value(v)) for k, v in sorted(records.items())])
        return Projection(dict(objects=str(objects), geometry=str(cas.put_value(geometry))),
                          dict(boundary='end-of-sequence', sequence=self.sequence, feed=self.feed,
                               utc=self.utc, objects=ordinal))


def _cuts(manifests, utc):
    stamp(utc)
    cuts = []
    for m in manifests:
        checked_manifest(m, Osm)
        c = m.derived.cursor
        if cuts:
            prev = cuts[-1]
            if m == prev:
                continue
            p = prev.derived.cursor
            if (m.input_schema != _DIFF or c['sequence'] != p['sequence'] + 1 or
                    c['feed'] != p['feed'] or c['utc'] <= p['utc']):
                raise ValueError('conflicting or missing regional sequence')
        elif m.input_schema != _BASE:
            raise ValueError('missing regional baseline')
        cuts.append(m)
    if not any(m.derived.cursor['utc'] == utc for m in cuts):
        raise ValueError('outside published cuts')
    return [m for m in cuts if m.derived.cursor['utc'] <= utc]


@dataclass(frozen=True)
class Version:
    """One observed object state, with its position in the raw baseline or change."""

    version: int
    timestamp: str
    visible: bool
    geometry: list | None
    tags: list
    ordinal: int
    raw_root: str


def history(cas, manifests, kind, oid, utc) -> list[Version]:
    """Read available versions through an exact cut; absence is not evidence of redaction."""
    key = _KINDS[kind] + _positive(str(oid)).to_bytes(8, 'big')
    out: list[Version] = []
    for m in _cuts(manifests, utc):
        rows = cas.map_get(Cid(m.derived.roots['objects']), key)
        if rows is not None:
            for version, ts, live, shape, tags, ordinal in rows.to_native():
                out.append(Version(version, ts, live, shape, tags, ordinal, m.raw_root))
    return out


@dataclass(frozen=True)
class Spatial:
    """Matching IDs and unresolved (way, node) references at a published cut."""

    nodes: list[int]
    ways: list[int]
    missing: list[tuple[int, int]]


def bbox(cas, manifests, utc, bounds) -> Spatial:
    """Select live nodes inside closed E7 bounds and ways with any such node."""
    west, south, east, north = bounds
    if (any(type(n) is not int for n in (west, south, east, north)) or
            not -1800000000 <= west <= east <= 1800000000 or not -900000000 <= south <= north <= 900000000):
        raise ValueError('invalid E7 bounding box')
    nodes: dict[int, list[int]] = {}
    ways: dict[int, list[int]] = {}
    for m in _cuts(manifests, utc):
        # verify() reproduces this schema from the source pin before querying.
        value = Value.decode(block(cas, Cid(m.derived.roots['geometry']))).to_native()
        for kind, oid, shape in cast(list[list], value):
            table = nodes if kind == 'n' else ways
            if shape is None:
                table.pop(oid, None)
            else:
                table[oid] = shape
    inside = {oid for oid, (x, y) in nodes.items() if west <= x <= east and south <= y <= north}
    return Spatial(sorted(inside), sorted(w for w, refs in ways.items() if any(n in inside for n in refs)),
                   sorted({(w, n) for w, refs in ways.items() for n in refs if n not in nodes}))
