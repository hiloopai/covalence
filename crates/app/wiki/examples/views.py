"""Three small, offline consumers of an admitted commit in a local SQLite CAS."""

import argparse
from html import escape
import json
from pathlib import Path

from covalence import Cas, Cid, Value


def record(cas, cid):
    """Read one checked DRISL record."""
    data = cas.get(cid)
    if data is None:
        raise KeyError(str(cid))
    return Value.decode(data).to_native()


def notebook(cas, commit, paper_id):
    """Open a paper and its note and annotation target, all at the supplied commit."""
    state = record(cas, record(cas, commit)['state'])

    def resolve(object_id):
        link = cas.map_get(state['objects'], object_id)
        if link is None:
            raise KeyError(object_id.hex())
        cid = link.to_native()
        return cid, record(cas, cid)

    paper_cid, paper = resolve(paper_id)
    note_cid, note = resolve(paper['note'])
    article_cid, article = resolve(note['target'])
    result = article['result']['row']
    if (paper['kind'], note['kind'], article['kind'], result['revision']) != (
        'paper', 'note', 'article', note['revision']
    ):
        raise ValueError('invalid paper, note or revision target')
    return dict(commit=str(commit), paper=str(paper_cid), paper_id=paper_id.hex(),
                title=paper['title'], pdf=str(paper['pdf']), note_id=paper['note'].hex(),
                note=str(note_cid), body=note['text'], article=str(article_cid),
                article_id=note['target'].hex(), result=result)


def project(cas, view, directory):
    """Project a checked selection to Typst source, JSON data and the exact PDF bytes."""
    directory.mkdir()
    if cas.get_file(Cid(view['pdf']), directory / 'paper.pdf') is None:
        raise KeyError(view['pdf'])
    (directory / 'selection.json').write_text(json.dumps(view, indent=2) + '\n')
    (directory / 'note.typ').write_text(
        '#let s = json("selection.json")\n'
        '#heading(s.title)\n#s.body\n\n'
        'Revision #s.result.revision: #s.result.bytes bytes.\n'
        '#link("paper.pdf")[Source PDF]\n'
    )


def wiki_page(view, compact=False):
    """Render an HTML article with pinned identity and escaped note and result fields."""
    attrs = ' '.join(f'data-{k.replace("_", "-")}="{escape(view[k], quote=True)}"'
                     for k in ('commit', 'paper_id', 'paper', 'note_id', 'note',
                               'article_id', 'article', 'pdf'))
    heading = 'h2' if compact else 'h1'
    return (f'<!doctype html><meta charset="utf-8"><article {attrs}>'
            f'<{heading}>{escape(view["title"])}</{heading}><p>{escape(view["body"])}</p>'
            f'<pre>{escape(json.dumps(view["result"], sort_keys=True))}</pre></article>\n')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('mode', choices=['notebook', 'files', 'wiki', 'wiki-compact'])
    parser.add_argument('database', type=Path)
    parser.add_argument('commit', type=Cid)
    parser.add_argument('paper_id', type=bytes.fromhex)
    parser.add_argument('output', type=Path)
    args = parser.parse_args()
    cas = Cas.sqlite(args.database)
    view = notebook(cas, args.commit, args.paper_id)
    if args.mode == 'notebook':
        args.output.write_text(json.dumps(view, indent=2) + '\n')
    elif args.mode == 'files':
        project(cas, view, args.output)
    else:
        args.output.write_text(wiki_page(view, compact=args.mode == 'wiki-compact'))


if __name__ == '__main__':
    main()
