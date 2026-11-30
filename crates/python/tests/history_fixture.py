"""Regenerate the v1 encoding vector with the local covalence package installed."""

import bz2
import hashlib
import json
from dataclasses import asdict
from pathlib import Path

from covalence import Cas
from covalence.history import Source, load
from covalence.history.wikipedia import Wikipedia, restore

FIXTURE = Path(__file__).with_name('history-v1.json')


def xml():
    fields = ['', '<text deleted="deleted">hidden</text>', '<text bytes="0"/>',
              '<text bytes="4">α&amp;\r\n</text>']
    rows = ''.join(f'<revision><id>{i}</id><parentid>{i-1}</parentid>'
                   f'<timestamp>2003-01-01T00:00:00Z</timestamp>{f}</revision>'
                   for i, f in enumerate(fields, 1))
    return (f'<mediawiki xmlns="{Wikipedia.input_schema}" version="0.11"><page><id>7</id>'
            f'{rows}</page></mediawiki>').encode()


def fixture(data):
    data = bz2.compress(data)
    return Source('urn:example:history-text', 'sample-1', len(data), hashlib.sha256(data).hexdigest(),
                  'Synthetic test, CC0'), data


def generate():
    cas = Cas.memory()
    source, data = fixture(xml())
    m = load(cas, source, Wikipedia(), data)
    digests = []
    for rid in range(1, 5):
        text = restore(cas, m, 7, rid).text
        digests.append(None if text is None else hashlib.sha256(text).hexdigest())
    return {'manifest': asdict(m), 'revision_sha256': digests}


if __name__ == '__main__':
    FIXTURE.write_text(json.dumps(generate(), indent=2, sort_keys=True) + '\n')
