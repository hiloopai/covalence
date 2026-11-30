"""Query OpenStreetMap history archives and regional replication cuts."""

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
_KIND_NAMES = {code: name for name, code in _KINDS.items()}
_BASE = 'osmium.pbf-snapshot/zlib-v1'
_DIFF = 'osmChange.0.6/gzip-v1'
_HISTORY = 'osmium.pbf-history/zlib-v1'
_SHARD_SIZE = 128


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


def _xml_tree(xml, root):
    if b'<!DOCTYPE' in xml or b'\x00' in xml:
        raise ValueError('expected UTF-8 XML without a DTD')
    tree = ET.fromstring(xml.decode('utf-8'))
    if tree.tag != root or tree.get('version') != '0.6':
        raise ValueError('wrong OSM XML schema')
    return tree


def _row(e, ordinal, through, *, deleted=False, keep_deleted_tags=False):
    kind, oid = _KINDS[e.tag], _positive(e.attrib['id'])
    version, ts = _positive(e.attrib['version']), stamp(e.attrib['timestamp'])
    if ts > through:
        raise ValueError('object timestamp after cut')
    visibility = e.get('visible', 'true')
    if visibility not in ('true', 'false'):
        raise ValueError('invalid visibility')
    live = not deleted and visibility == 'true'
    shape = None
    if live and kind == b'n':
        shape = [_e7(e.attrib['lon'], 180), _e7(e.attrib['lat'], 90)]
    if live and kind == b'w':
        shape = [_positive(nd.attrib['ref']) for nd in e.findall('nd')]
    if live and kind == b'r':
        shape = [[m.attrib['type'], _positive(m.attrib['ref']), m.attrib['role']] for m in e.findall('member')]
    tags = [[t.attrib['k'], t.attrib['v']] for t in e.findall('tag')] if live or keep_deleted_tags else []
    return kind, oid, [version, ts, live, shape, tags, ordinal]


def _key(kind, oid):
    return _KINDS[kind] + _positive(str(oid)).to_bytes(8, 'big')


def _identity(key):
    return _KIND_NAMES[key[:1]], int.from_bytes(key[1:], 'big')


def _bounds(bounds):
    west, south, east, north = bounds
    if (any(type(n) is not int for n in (west, south, east, north)) or
            not -1800000000 <= west <= east <= 1800000000 or not -900000000 <= south <= north <= 900000000):
        raise ValueError('invalid E7 bounding box')
    return west, south, east, north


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
        tree = _xml_tree(xml, 'osm' if self.baseline else 'osmChange')
        groups = [('base', (e for e in tree if e.tag != 'bounds'))] if self.baseline else [(e.tag, e) for e in tree]
        records, geometry = {}, []
        ordinal = 0
        for action, group in groups:
            if action not in (('base',) if self.baseline else ('create', 'modify', 'delete')):
                raise ValueError('unknown replication action')
            for e in group:
                k, oid, row = _row(e, ordinal, self.utc, deleted=action == 'delete')
                key = k + oid.to_bytes(8, 'big')
                rows = records.setdefault(key, [])
                if rows and row[0] <= rows[-1][0]:
                    raise ValueError('non-increasing versions within a part')
                rows.append(row)
                if k != b'r':
                    geometry.append([k.decode(), oid, row[3]])
                ordinal += 1
        objects = cas.put_map([(k, Value(v)) for k, v in sorted(records.items())])
        return Projection(dict(objects=str(objects), geometry=str(cas.put_value(geometry))),
                          dict(boundary='end-of-sequence', sequence=self.sequence, feed=self.feed,
                               utc=self.utc, objects=ordinal))


class SequenceError(ValueError):
    """Report the expected and received sequence for an invalid regional cut chain."""

    def __init__(self, reason: str, expected: int | None, received: int | None):
        """Record the failed sequence check and its positions."""
        self.reason = reason
        self.expected = expected
        self.received = received
        super().__init__(f'{reason} (expected {expected}, received {received})')


def _cuts(manifests, utc):
    stamp(utc)
    cuts, seen = [], {}
    for m in manifests:
        checked_manifest(m, Osm)
        c = m.derived.cursor
        seq = c['sequence']
        if seq in seen:
            if m != seen[seq]:
                raise SequenceError('conflicting regional sequence', seq, seq)
            continue
        if cuts:
            p = cuts[-1].derived.cursor
            expected = p['sequence'] + 1
            if seq != expected:
                raise SequenceError('missing regional sequence', expected, seq)
            if m.input_schema != _DIFF or c['feed'] != p['feed'] or c['utc'] <= p['utc']:
                raise SequenceError('invalid regional change', expected, seq)
        elif m.input_schema != _BASE:
            raise SequenceError('missing regional baseline', None, seq)
        cuts.append(m)
        seen[seq] = m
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


@dataclass(frozen=True)
class OsmHistory:
    """Index one bounded zlib PBF history through the source's declared UTC cutoff."""

    through: str
    input_schema = _HISTORY
    translation = 'osm.full-history/v1'

    @staticmethod
    def _validate_projection(schema, derived):
        root_types(derived, {'history': 'dag-cbor'})
        cursor = derived.cursor
        if (schema != _HISTORY or cursor.keys() != {'boundary', 'through', 'objects', 'versions'}
                or cursor['boundary'] != 'end-of-archive'):
            raise ValueError('expected a complete OSM history archive')
        stamp(cursor['through'])
        _count(cursor['objects'])
        _count(cursor['versions'])
        if not 0 < cursor['objects'] <= cursor['versions']:
            raise ValueError('invalid OSM history counts')

    def derive(self, cas, data):
        """Keep each observed version and index it for point reads and scans."""
        stamp(self.through)
        _pbf(data)
        if not json.loads(_osmium(data, 'fileinfo', '-j'))['header']['with_history']:
            raise ValueError('expected a PBF history header')
        tree = _xml_tree(_osmium(data, 'cat', '-f', 'osh'), 'osm')
        records = {}
        versions = 0
        for e in tree:
            if e.tag == 'bounds':
                continue
            kind, oid, row = _row(e, versions, self.through, keep_deleted_tags=True)
            if kind == b'r' and row[3] is not None and any(m[0] not in _KINDS for m in row[3]):
                raise ValueError('unknown OSM relation member type')
            rows = records.setdefault(kind + oid.to_bytes(8, 'big'), [])
            if rows and row[0] <= rows[-1][0]:
                raise ValueError('OSM history versions out of order')
            rows.append(row)
            versions += 1
        entries = sorted(records.items())
        index, shards = [], []
        for start in range(0, len(entries), _SHARD_SIZE):
            part = entries[start:start + _SHARD_SIZE]
            shard = cas.put_value(part)
            shards.append(shard)
            index.extend((key, Value([shard, offset])) for offset, (key, _) in enumerate(part))
        root = cas.put_value([cas.put_map(index), shards], profile='bdasl')
        return Projection({'history': str(root)}, dict(boundary='end-of-archive', through=self.through,
                                                       objects=len(records), versions=versions))


@dataclass(frozen=True)
class ObjectState:
    """An observed visible or deleted version, an absent object, or an uncertain gap.

    States are `visible`, `deleted`, `absent`, and `version-gap`. A gap carries
    the inclusive range of missing version numbers and no object data.
    """

    state: str
    observed: Version | None = None
    gap: tuple[int, int] | None = None


class MissingReferenceError(ValueError):
    """Report a live way or relation whose target cannot be resolved at the query time."""

    def __init__(self, source: tuple[str, int], target: tuple[str, int], state: str):
        """Record the referring object, target, and target's `ObjectState` status."""
        self.source = source
        self.target = target
        self.state = state
        super().__init__(f'{source} refers to {target}: {state}')


@dataclass(frozen=True)
class Snapshot:
    """Visible versions, unresolved references, and uncertain objects at one time."""

    objects: dict[tuple[str, int], Version]
    missing: list[MissingReferenceError]
    gaps: dict[tuple[str, int], tuple[int, int]]

    def require_references(self):
        """Raise the first `MissingReferenceError` if any live reference is unresolved."""
        if self.missing:
            raise self.missing[0]


@dataclass(frozen=True)
class HistorySpatial:
    """Live node and way versions in bounds, with coordinates and reference diagnostics.

    `vertices` lists positions in way-node order; null positions have unresolved
    targets. `missing` and `gaps` report uncertainty across the full snapshot.
    """

    nodes: dict[int, Version]
    ways: dict[int, Version]
    vertices: dict[int, list[list[int] | None]]
    missing: list[MissingReferenceError]
    gaps: dict[tuple[str, int], tuple[int, int]]


def _native(cas, cid):
    return Value.decode(block(cas, cid)).to_native()


def _version(row, raw_root):
    version, timestamp, live, shape, tags, ordinal = row
    return Version(version, timestamp, live, shape, tags, ordinal, raw_root)


def _shape(version: Version) -> list:
    """Read the geometry of a version from the visible snapshot."""
    assert version.geometry is not None
    return version.geometry


def _at(rows, utc):
    previous, following = None, None
    for row in reversed(rows):
        if row[1] <= utc:
            previous = row
            break
        following = row
    if following is not None:
        lower = 1 if previous is None else previous[0] + 1
        if lower < following[0] and (previous is None or previous[1] < utc):
            return 'version-gap', None, (lower, following[0] - 1)
    if previous is None:
        return 'absent', None, None
    return ('visible' if previous[2] else 'deleted'), previous, None


class Archive:
    """Read the CAS indexes of an OSM archive after verifying its manifest."""

    def __init__(self, cas, manifest):
        """Open the archive described by a manifest checked with `history.verify`."""
        checked_manifest(manifest, OsmHistory)
        self._cas = cas
        self._raw = manifest.raw_root
        self._through = manifest.derived.cursor['through']
        self._index, self._shards = _native(cas, Cid(manifest.derived.roots['history']))

    def _rows(self, kind, oid):
        key = _key(kind, oid)
        position = self._cas.map_get(self._index, key)
        if position is None:
            return []
        shard, offset = position.to_native()
        stored_key, rows = _native(self._cas, shard)[offset]
        if stored_key != key:
            raise ValueError('OSM history index points to the wrong object')
        return rows

    def _check_time(self, utc):
        if stamp(utc) > self._through:
            raise ValueError('query follows the archive cutoff')

    def object_version(self, kind, oid, version) -> ObjectState:
        """Read an exact version, reporting missing versions in the observed range."""
        version = _positive(str(version))
        previous = 0
        for row in self._rows(kind, oid):
            if version == row[0]:
                return ObjectState('visible' if row[2] else 'deleted', _version(row, self._raw))
            if version < row[0]:
                return ObjectState('version-gap', gap=(previous + 1, row[0] - 1))
            previous = row[0]
        return ObjectState('absent')

    def object_at(self, kind, oid, utc) -> ObjectState:
        """Read an object at an inclusive UTC time or report deletion, absence or a gap."""
        self._check_time(utc)
        state, row, gap = _at(self._rows(kind, oid), utc)
        return ObjectState(state, _version(row, self._raw) if row is not None else None, gap)

    def snapshot(self, utc) -> Snapshot:
        """Read all live versions and report uncertain versions and unresolved references."""
        self._check_time(utc)
        objects, deleted, gaps = {}, set(), {}
        for shard in self._shards:
            for key, rows in _native(self._cas, shard):
                state, row, gap = _at(rows, utc)
                if state == 'visible':
                    objects[_identity(key)] = _version(row, self._raw)
                elif state == 'deleted':
                    deleted.add(_identity(key))
                elif state == 'version-gap':
                    gaps[_identity(key)] = gap

        missing = []
        for source, version in objects.items():
            if source[0] == 'node':
                continue
            shape = _shape(version)
            refs = (('node', oid) for oid in shape) if source[0] == 'way' else (
                (kind, oid) for kind, oid, _ in shape)
            for target in dict.fromkeys(refs):
                if target not in objects:
                    state = 'deleted' if target in deleted else 'version-gap' if target in gaps else 'absent'
                    missing.append(MissingReferenceError(source, target, state))
        return Snapshot(objects, missing, gaps)

    def bbox(self, utc, bounds) -> HistorySpatial:
        """Read live nodes in closed E7 bounds and ways with a live vertex in bounds."""
        west, south, east, north = _bounds(bounds)
        snapshot = self.snapshot(utc)
        nodes = {oid: version for (kind, oid), version in snapshot.objects.items() if kind == 'node'}
        positions = {oid: _shape(version) for oid, version in nodes.items()}
        inside = {oid: nodes[oid] for oid, (x, y) in positions.items()
                  if west <= x <= east and south <= y <= north}
        ways = {oid: version for (kind, oid), version in snapshot.objects.items()
                if kind == 'way' and any(n in inside for n in _shape(version))}
        vertices = {oid: [positions.get(n) for n in _shape(version)]
                    for oid, version in ways.items()}
        return HistorySpatial(inside, ways, vertices, snapshot.missing, snapshot.gaps)


def history(cas, manifests, kind, oid, utc) -> list[Version]:
    """Read available versions through an exact cut; absence is not evidence of redaction."""
    key = _key(kind, oid)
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
    west, south, east, north = _bounds(bounds)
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
