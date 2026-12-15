"""Compare manifest roots, offsets, checked readback and text states at the client boundary."""

import bz2
import json
from dataclasses import asdict, replace
from hashlib import sha256
from pathlib import Path

import pytest
from covalence import Cas, Cid
from covalence.history import Manifest, Projection, load, verify
from covalence.history.wikipedia import Wikipedia, page_at, restore

from .history_fixture import FIXTURE, fixture, generate, xml

VECTORS = Path(__file__).resolve().parents[3] / 'prototypes/cas-provider-laws/vectors/history-text.json'
INPUTS = json.loads(VECTORS.with_name('history-input.json').read_text())


def test_manifest_and_text_vectors(tmp_path):
    expected = json.loads(FIXTURE.read_text())
    assert generate() == expected
    source, data = fixture(xml())
    manifest = Manifest.from_dict(expected['manifest'])
    path = tmp_path/'store'
    assert load(Cas.sqlite(path), source, Wikipedia(), data) == manifest
    db = Cas.sqlite(path)
    verify(db, source, Wikipedia(), manifest)
    for rid, (state, text) in enumerate(json.loads(VECTORS.read_text()), 1):
        r = restore(db, manifest, 7, rid)
        assert (r.parent, r.state, r.text) == (rid-1, state, text.encode() if text is not None else None)
        assert xml()[r.xml_offset:].startswith(f'<revision><id>{rid}</id>'.encode())
    assert page_at(db, manifest, 7, '2003-01-01T00:00:00Z').revision == 4
    assert page_at(db, manifest, 7, '2002-12-31T23:59:59Z') is None
    with pytest.raises(KeyError):
        restore(db, manifest, 8, 4)


def test_verify_fails_without_repair():
    source, data = fixture(xml())
    db = Cas.memory()
    m = load(db, source, Wikipedia(), data)
    with pytest.raises(ValueError, match='differs from replay'):
        verify(db, source, Wikipedia(), replace(m, translation='other'))
    # Keep the valid raw and tiny Prolly leaf, but lose every text block.
    damaged = Cas.memory()
    damaged.put(data)
    root = Cid(m.derived.roots['history'])
    damaged.put(db.get(root))
    with pytest.raises(ValueError, match='missing revision text'):
        restore(damaged, m, 7, 3)
    with pytest.raises(ValueError, match='missing derived block'):
        verify(damaged, source, Wikipedia(), m)
    assert restore(damaged, m, 7, 2).state == 'suppressed'
    assert not damaged.has(Cid.of(b''))


def test_custom_adapter_replays_in_scratch_and_preserves_exceptions():
    source, data = fixture(xml())
    db = Cas.memory()
    marker = db.put(b'local only')
    stores = []

    class Adapter:
        input_schema = 'example/raw'
        translation = 'example/reversed'

        def derive(self, cas, part):
            stores.append(cas)
            assert cas.has(Cid.of(part))
            return Projection({'reverse': str(cas.put(part[::-1]))}, {'offset': len(part)})

    manifest = load(db, source, Adapter(), data)
    verify(db, source, Adapter(), manifest)
    original, scratch = stores
    assert original is db
    assert not scratch.has(marker)

    failure = RuntimeError('callback interrupted')

    class Interrupted(Adapter):
        def derive(self, cas, part):
            raise failure

    with pytest.raises(RuntimeError) as caught:
        verify(db, source, Interrupted(), manifest)
    assert caught.value is failure


def test_pin_schema_and_duplicate_id_refusal():
    source, data = fixture(xml())
    db = Cas.memory()
    with pytest.raises(ValueError, match='differs from pin'):
        load(db, source, Wikipedia(), data + b'x')
    assert not db.has(Cid.of(data + b'x'))
    for broken in [xml().replace(b'<id>4</id>', b'<id>3</id>'),
                   xml().replace(b'version="0.11"', b'version="0.10"'),
                   xml().replace(b'<text bytes="4">', b'<content/><text bytes="4">')]:
        source, data = fixture(broken)
        with pytest.raises(ValueError):
            load(db, source, Wikipedia(), data)


def test_stubs_and_pre_xml_byte_count():
    doc = xml().replace(b'bytes="0"', b'id="30" bytes="18"').replace(b'bytes="4"', b'bytes="5"')
    source, data = fixture(doc)
    db = Cas.memory()
    m = load(db, source, Wikipedia(), data)
    assert restore(db, m, 7, 3).state == 'absent'
    assert restore(db, m, 7, 4).text == 'α&\n'.encode()


@pytest.mark.parametrize('token,valid', INPUTS['pages'])
def test_typed_cursor_decode_and_replay(token, valid):
    source, data = fixture(xml())
    db = Cas.memory()
    m = load(db, source, Wikipedia(), data)
    m.derived.cursor['pages'] = json.loads(token)
    if valid:
        assert Manifest.from_dict(asdict(m)) == m
        if m.derived.cursor['pages'] == 1:
            verify(db, source, Wikipedia(), m)
        else:
            with pytest.raises(ValueError, match='differs from replay'):
                verify(db, source, Wikipedia(), m)
    else:
        with pytest.raises(ValueError):
            Manifest.from_dict(asdict(m))
        with pytest.raises(ValueError):
            verify(db, source, Wikipedia(), m)


@pytest.mark.parametrize('path,value', [
    ('schema', 1), ('source', []), ('source.size', 264.0), ('source.size', -1),
    ('source.sha256', 'xyz'), ('source.attribution', None), ('source.version', 1),
    ('source.upstream', []), ('input_schema', False), ('translation', {}),
    ('raw_root', 'not-a-cid'), ('derived', []), ('derived.roots', []),
    ('derived.roots.history', 1), ('derived.roots.other', 'extra'), ('derived.cursor', []),
    ('derived.cursor.revisions', '4'), ('derived.cursor.boundary', 'partial'),
    ('derived.cursor.extra', 1), ('source.extra', 1), ('extra', True),
])
def test_malformed_v1_envelope(path, value):
    wire = json.loads(FIXTURE.read_text())['manifest']
    parent = wire
    *keys, last = path.split('.')
    for key in keys:
        parent = parent[key]
    parent[last] = value
    with pytest.raises(ValueError):
        Manifest.from_dict(wire)


def test_missing_fields_and_direct_source_type():
    source, data = fixture(xml())
    db = Cas.memory()
    m = load(db, source, Wikipedia(), data)
    wire = asdict(m)
    del wire['derived']['cursor']['pages']
    with pytest.raises(ValueError):
        Manifest.from_dict(wire)
    malformed = replace(source, size=float(source.size))
    with pytest.raises(ValueError):
        verify(db, source, Wikipedia(), replace(m, source=malformed))
    with pytest.raises(ValueError):
        load(db, malformed, Wikipedia(), data)


@pytest.mark.parametrize('parts,valid', INPUTS['utc'])
def test_calendar_on_import_and_query(parts, valid):
    stamp = '{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z'.format(*parts)
    source, data = fixture(xml().replace(b'2003-01-01T00:00:00Z', stamp.encode()))
    db = Cas.memory()
    if valid:
        m = load(db, source, Wikipedia(), data)
        assert page_at(db, m, 7, stamp).timestamp == stamp
    else:
        with pytest.raises(ValueError):
            load(db, source, Wikipedia(), data)
        pin, good = fixture(xml())
        m = load(db, pin, Wikipedia(), good)
        with pytest.raises(ValueError):
            page_at(db, m, 7, stamp)


@pytest.mark.parametrize('members,valid', INPUTS['members'])
def test_pinned_bzip2_boundaries(members, valid):
    source, _ = fixture(xml())
    # Partition one valid XML across complete members. A bad suffix is itself pinned.
    n = members.count('complete')
    doc = xml()
    chunks = iter(bz2.compress(doc[i*len(doc)//n:(i+1)*len(doc)//n]) for i in range(n))
    truncated = bz2.compress(b'' if n else doc)[:-1]
    data = b''.join(next(chunks) if m == 'complete' else
                    truncated if m == 'truncated' else b'not a bzip2 member'
                    for m in members)
    source = replace(source, size=len(data), sha256=sha256(data).hexdigest())
    db = Cas.memory()
    if valid:
        m = load(db, source, Wikipedia(), data)
        assert asdict(m.derived) == json.loads(FIXTURE.read_text())['manifest']['derived']
    else:
        with pytest.raises(ValueError, match='bzip2'):
            load(db, source, Wikipedia(), data)
