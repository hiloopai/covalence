"""Index the main-slot text of a MediaWiki export-0.11 bzip2 part."""

import bz2
import re
from dataclasses import dataclass
from datetime import date
from xml.parsers import expat

from covalence import Cas, Cid, Value
from . import Manifest, Projection, _count

_NS = 'http://www.mediawiki.org/xml/export-0.11/'
_PAGE = ('mediawiki', 'page')
_REV = (*_PAGE, 'revision')
_UTC = re.compile(r'[0-9]{4}-[0-9]{2}-[0-9]{2}T(?:[01][0-9]|2[0-3]):[0-5][0-9]:[0-5][0-9]Z')


def _id(text: str) -> int:
    if not re.fullmatch('[0-9]+', text):
        raise ValueError(f'invalid numeric ID: {text!r}')
    n = int(text)
    if n >= 2**63:
        raise ValueError('ID exceeds manifest v1 integer range')
    return n


def _key(n: int) -> bytes:
    return n.to_bytes(8, 'big')


def _timestamp(text: str) -> str:
    if not _UTC.fullmatch(text):
        raise ValueError('expected whole-second UTC timestamp')
    date.fromisoformat(text[:10])
    return text


def _xml_chunks(data: bytes):
    """Yield bounded XML chunks; require a nonempty sequence of complete bzip2 members."""
    size = 64 * 1024
    decoder = None
    for offset in range(0, len(data), size):
        chunk = data[offset:offset + size]
        while chunk or (decoder is not None and not decoder.needs_input):
            if decoder is None:
                decoder = bz2.BZ2Decompressor()
            try:
                yield decoder.decompress(chunk, max_length=size)
            except OSError as exc:
                raise ValueError('invalid bzip2 member') from exc
            if decoder.eof:
                chunk, decoder = decoder.unused_data, None
            else:
                chunk = b''
    if not data or decoder is not None:
        raise ValueError('incomplete bzip2 part')


def _text(attrs: dict, text: str) -> bytes | str:
    if 'deleted' in attrs:
        return 'suppressed'
    data = text.encode('utf-8')
    size = int(attrs['bytes']) if 'bytes' in attrs else None
    if not data and ('location' in attrs or 'id' in attrs and size != 0 or (size or 0) > 0):
        return 'absent'
    # Export length describes upstream storage, not necessarily the UTF-8
    # encoding of XML character data (e.g. after XML end-of-line handling).
    return data


class _Index:
    def __init__(self, cas: Cas):
        self.cas = cas
        self.rows: list[tuple[bytes, Value]] = []
        self.pages = self.revisions = 0
        self.path: tuple[str, ...] = ()
        self.field: list[str] | None = None
        self.parser = expat.ParserCreate(namespace_separator=' ')
        self.parser.StartElementHandler = self.start
        self.parser.EndElementHandler = self.end
        self.parser.CharacterDataHandler = self.characters
        self.parser.StartDoctypeDeclHandler = self.doctype

    def doctype(self, *_):
        raise ValueError('DOCTYPE is outside export-0.11')

    def start(self, name, attrs):
        ns, _, local = name.rpartition(' ')
        if ns != _NS or self.field is not None:
            raise ValueError(f'unexpected element: {name}')
        parent = self.path
        self.path = (*parent, local)
        if not parent and (local != 'mediawiki' or attrs.get('version') != '0.11'):
            raise ValueError('expected export-0.11')
        if self.path == _PAGE:
            self.page = None
            self.timeline = []
            self.page_offset = self.parser.CurrentByteIndex
        elif self.path == _REV:
            self.rev = {}
            self.offset = self.parser.CurrentByteIndex
        elif parent == _REV and local in ('content', 'slots'):
            raise ValueError('additional content slots outside v1 translation')
        elif (parent == _PAGE and local == 'id') or (
            parent == _REV and local in ('id', 'parentid', 'timestamp', 'text')
        ):
            self.attrs = attrs
            self.field = []

    def characters(self, text):
        if self.field is not None:
            self.field.append(text)

    def end(self, _name):
        path, local = self.path, self.path[-1]
        self.path = path[:-1]
        if self.field is not None:
            text = ''.join(self.field)
            self.field = None
            if self.path == _PAGE:
                if self.page is not None or self.timeline:
                    raise ValueError('duplicate or late page ID')
                self.page = _id(text)
            else:
                if local in self.rev:
                    raise ValueError(f'duplicate revision field: {local}')
                if local == 'text':
                    self.rev[local] = _text(self.attrs, text)
                elif local == 'timestamp':
                    self.rev[local] = _timestamp(text)
                else:
                    self.rev[local] = _id(text)
        elif path == _REV:
            if self.page is None:
                raise ValueError('revision before page ID')
            rid, stamp = self.rev['id'], self.rev['timestamp']
            parent = self.rev.get('parentid')
            text = self.store_text(rid, parent, stamp, self.rev.get('text', 'absent'))
            record = Value([parent, stamp, self.offset, text])
            self.rows.append((_key(self.page) + _key(rid), record))
            self.timeline.append((stamp, rid))
            self.revisions += 1
        elif path == _PAGE:
            if self.page is None:
                raise ValueError('missing page ID')
            self.rows.append((_key(self.page), Value([self.page_offset, sorted(self.timeline)])))
            self.pages += 1


    def store_text(self, rid, parent, stamp, text):
        return self.cas.put(text) if isinstance(text, bytes) else text


def _project(index, data):
    try:
        for chunk in _xml_chunks(data):
            index.parser.Parse(chunk, False)
        index.parser.Parse(b'', True)
    finally:
        del index.parser  # callbacks hold index, including staged rows and store
    index.rows.sort(key=lambda row: row[0])
    return index.cas.put_map(index.rows)  # rejects duplicate page or revision keys


class Wikipedia:
    """Translate an entire part into one page/timeline and revision Prolly map."""

    input_schema = _NS
    translation = 'wikipedia.main-slot/v1'

    @staticmethod
    def _validate_projection(schema: str, derived: Projection):
        if schema != _NS or derived.roots.keys() != {'history'}:
            raise ValueError('expected an export-0.11 history root')
        cursor = derived.cursor
        if cursor.keys() != {'boundary', 'pages', 'revisions'} or cursor['boundary'] != 'end-of-part':
            raise ValueError('expected a completed Wikipedia part cursor')
        _count(cursor['pages'])
        _count(cursor['revisions'])

    def derive(self, cas: Cas, data: bytes) -> Projection:
        """Parse the XML incrementally; keep index rows, not historical text, in memory."""
        index = _Index(cas)
        root = _project(index, data)
        return Projection({'history': str(root)}, {'boundary': 'end-of-part', 'pages': index.pages,
                                                   'revisions': index.revisions})


@dataclass(frozen=True)
class Revision:
    """One indexed main-slot occurrence; bytes are None only for unavailable text."""

    page: int
    revision: int
    parent: int | None
    timestamp: str
    xml_offset: int
    state: str
    text: bytes | None


def _entry(cas: Cas, manifest: Manifest, key: bytes):
    if (manifest.schema, manifest.input_schema, manifest.translation) != (
        'covalence.history/v1', Wikipedia.input_schema, Wikipedia.translation
    ):
        raise ValueError('unsupported Wikipedia manifest')
    value = cas.map_get(Cid(manifest.derived.roots['history']), key)
    if value is None:
        raise KeyError(key.hex())
    return value.to_native()


def restore(cas: Cas, manifest: Manifest, page: int, revision: int) -> Revision:
    """Read one indexed revision through checked CAS reads; a missing key raises KeyError."""
    parent, ts, offset, value = _entry(cas, manifest, _key(page) + _key(revision))
    if isinstance(value, Cid):
        text = cas.get(value)
        if text is None:
            raise ValueError(f'missing revision text: {value}')
        state = 'present'
    elif value in ('absent', 'suppressed'):
        text, state = None, value
    else:
        raise ValueError('invalid revision text reference')
    return Revision(page, revision, parent, ts, offset, state, text)


def page_at(cas: Cas, manifest: Manifest, page: int, utc: str) -> Revision | None:
    """Read the latest revision at or before UTC in this part; larger ID breaks ties."""
    _timestamp(utc)
    _, timeline = _entry(cas, manifest, _key(page))
    for timestamp, revision in reversed(timeline):
        if timestamp <= utc:
            return restore(cas, manifest, page, revision)
    return None
