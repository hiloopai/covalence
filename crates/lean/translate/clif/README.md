# clif-lean

Parse Common Logic texts in CLIF (ISO/IEC 24707 Annex A), store them in SQLite, and emit deep
and shallow Lean, for the [COLORE](https://github.com/gruninger/colore) ontology repository
(issue #2367). Design, Lean side and licensing: [docs/CommonLogic.md](../../docs/CommonLogic.md).
Coverage over COLORE: [docs/CommonLogicCoverage.md](../../docs/CommonLogicCoverage.md).

The pipeline follows the knowledge-pipeline convention (raw → JSON → SQLite → Lean): pinned raw
`.clif` files in `vendor/colore/` → `ast::Document` (JSON) → one SQLite database
(`schema.sql`) → generated Lean under `Silmaril/Ontology/Colore/Generated/`. The parser and emitters are
untrusted; only the Lean kernel's check of the generated terms and proofs counts.

## Commands

Run from this directory with `cargo run --release -- <command>` (or `target/release/clif-lean`).

| Command | What it does |
|---|---|
| `parse FILE` | Parse one `.clif` file and print its `ast::Document` as JSON (path recorded relative to the last `ontologies/` component). |
| `roundtrip DIR` | Parse, print and re-parse every `.clif` file under `DIR`; prints `MISMATCH`/`FAIL` lines and a summary, exits non-zero on any parse failure or round-trip mismatch. |
| `db OUT` | Build the SQLite database `OUT` from `vendor/colore/` (`manifest.json` plus the vendored files). Refuses to overwrite `OUT`. Development override: `CLIF_LEAN_VENDOR=<dir>` reads another vendor directory. |
| `coverage DB` | Write `docs/CommonLogicCoverage.md` from the database. |
| `vendor CHECKOUT`, `vendor-check` | Vendoring (lane d): see `vendor/colore/README.md`. |
| `lean DB deep\|shallow [--family F]…`, `status DB LOG` | Lean emission and build status (lane c). |

Typical run, from a COLORE clone at the pinned commit in `/tmp` (never inside the repository):

```sh
cargo run --release -- roundtrip /tmp/colore/ontologies
cargo run --release -- db /tmp/colore.db
cargo run --release -- coverage /tmp/colore.db
```

The database (about 30 MB, mostly the JSON ASTs) is not checked in; it is regenerated from the
vendored files by `db`, which takes well under a second.

## Parser

`lexer.rs` tokenizes; `parser.rs` groups tokens into S-expressions and reads them as CLIF
(`ast.rs`). Supported: `cl-text` (named, anonymous, nested), `cl-imports`, `cl-comment`
(standalone, and attached `(cl-comment 'c' φ)`), `cl-module` and COLORE's `cl-domain` with
optional `(cl-excludes …)`, `cl:outdiscourse`, `forall`/`exists` with name, sequence-marker and
restricted `(x T)` bindings, `and`/`or` (n-ary), `not`, `if`, `iff`, `=`, atoms and function
terms with sequence-marker arguments (`...`, `...ROW`), quoted strings `'…'` and `"…"` and
typographic `‘…’`, numerals, and `/* … */` and `//` comments. The first block comment is the
document's `header` (the licence and contributors). A byte-order mark is skipped. Comment
openers count only at the start of a token, so `http://…` is a name.

Only a lexical error (an unterminated string or block comment) fails a file. Everything else is
recovered and recorded as an `ast::Diagnostic` (a `diagnostic` row; a file with any diagnostic
has parse status `recovered`):

| Deviation | Recovery | Diagnostic |
|---|---|---|
| items after an early-closed `cl-text` | attached to the preceding text | `ItemsAfterText` |
| unbalanced parentheses | open lists closed at end of file; stray `)` skipped | `UnbalancedParens` |
| `cl-commennt`; `cl:text`, `cl:comment`, `cl:imports`, `cl:module`, `cl:excludes`, `cl-outdiscourse` | read as the ISO keyword | `MisspeltKeyword` |
| a sequence marker not bound by an enclosing quantifier (bare `...`) | kept as an argument | `FreeSeqMarker` |
| typographic quotes `‘…’`, or `’…’` | read as a quoted string | `TypographicQuotes` |
| an apostrophe inside `'…'` (`it's`, `INT'th`, `'extended'` inside a comment) | kept in the string (see below) | `Other` |
| `(exists x φ)` without binding parentheses | read as `(exists (x) φ)` | `Other` |
| a quantifier with several body sentences | read as their conjunction | `Other` |
| a quoted string as a bound name | read as that name | `Other` |
| a bare name in sentence position | read as a nullary atom `(p)` | `Other` |
| a bare token at item level (prose, a backtick, an unparenthesized `cl-comment`) | ignored (no sentence is lost: CLIF sentences are parenthesized) | ``Other("ignored stray token at item level: `<token>`")`` |
| a malformed item (wrong arity of `not`/`if`/`iff`/`=`, a missing binding list or body) | dropped; the module is marked partial (docs/CommonLogic.md, "Partial translations") | ``Other("dropped malformed item: <defect> (line n) in `<item>`")``, spanning the item |

Quoted strings follow ISO escapes (`\'`, `\\`; `\"` in `"…"`; any other backslash is literal).
COLORE's prose comments contain unescaped apostrophes, so a quote that is directly followed by a
name character is read as an apostrophe when a proper closing quote (followed by whitespace, a
parenthesis or end of input) occurs later on the same line, or when it is followed by one or two
lowercase letters and then whitespace or punctuation (`it's probably`, across lines). After the
first such apostrophe, the string closes at the last proper closing quote of its line. A string
directly followed by a name (`'time interval't3`) keeps the ISO reading.

At the pinned commit all 2778 `.clif` files parse: 2640 cleanly and 138 with recovery
diagnostics; all round-trip.

## Printer and round trip

`printer.rs` prints a canonical layout: the header verbatim, each text as `(cl-text name` with
its items separated by blank lines, sentences on one line when they fit in 90 columns and
otherwise broken with two-space indentation, ASCII quotes with `\\` and `\'` escaped, and names
quoted only when they are not bare CLIF names. An anonymous first text prints as bare top-level
items. `strip_spans` zeroes spans and drops diagnostics; the round-trip property
(`printer::roundtrips`) is `strip_spans(parse(print(d))) == strip_spans(d)`.

## Database

`db.rs` builds `schema.sql`:

- `file`: every manifest entry (vendored or not), with family, licence and `vendored`;
- `parse`: status `ok`/`recovered`/`failed`, error, round-trip flag, and the AST as JSON
  (`load_document` reads it back; the emitters read only this);
- `diagnostic`: kind tag (`items_after_text`, `unbalanced_parens`, `misspelt_keyword`,
  `free_seq_marker`, `typographic_quotes`, `other`), line and detail;
- `text` (one row per `cl-text`, nested ones included, in preorder), `import` (with the
  resolved `target` file when the IRI is a COLORE IRI of a known file, and the enclosing module),
  `sentence` (canonical CLIF, JSON, line, the attached or immediately preceding `cl-comment`,
  enclosing module, and `first_order` = no sequence markers);
- `symbol`: per text, every free name with its role (`const`, `fn`, `rel`, `fn_var`/`rel_var` for
  uses with a sequence-marker argument, `module`), arity (`NULL` for constants, modules and
  variadic uses) and a Lean field name. A restricted binding `(x T)` counts as a unary `rel` use
  of `T`. This table is lane b's own inference for inspection; the shallow emitter's inference
  (`emit::symbols`) is authoritative for generated Lean;
- `relation`: one row per file under a `mappings/`, `interprets/`, `definitions/`,
  `consistency/` or `theorems/` directory (the innermost such directory gives the kind
  `mapping`/`interpretation`/`definition`/`consistency`/`theorem`), status `declared`, source =
  the file's IRI, target `NULL`, note = the file's imports (the theories the relation relates),
  or `not vendored: no licence header`. Proofs upgrade rows to `stated`/`proved` with `lean_decl`;
- `emission`: filled by the emitters and `status` (lane c); `dropped` counts the file's items the
  parser dropped and `partial` (NULL when complete) says what the translation lacks: the dropped
  items' lines and the partial files in the import closure (exported as status
  `partial-<status>`).

## Coverage

`coverage.rs` renders [docs/CommonLogicCoverage.md](../../docs/CommonLogicCoverage.md): a
summary, per-family files / vendored / ok / recovered / failed / round-trip and deep and shallow
emission status (builds/fails/emitted/unsupported, from `emission`), construct occurrences per
family, unsupported constructs and build failures (grouped `emission.reason`), parser
diagnostics per family, parse failures and round-trip mismatches, and declared relations.

## Tests

`cargo test`: unit tests in each module; `tests/parser.rs` runs `parse` and `roundtrip` on
`tests/fixtures/` (handwritten, not COLORE content); `tests/roundtrip.rs` round-trips
`vendor/colore/` and checks that the number of files equals the manifest's vendored count.
