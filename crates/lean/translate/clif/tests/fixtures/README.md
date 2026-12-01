# Fixtures

Small handwritten CLIF texts (not COLORE content, so not under CC BY-SA) exercising every
construct the parser and emitters support. Lanes b and c add their unit fixtures here; tests over
real COLORE files read `vendor/colore/` instead.

- `poset.clif`: imports, comments, `forall`/`exists`, `if`/`iff`/`and`/`not`, `=`.
- `seq.clif`: sequence markers bound by quantifiers, variadic relation uses.
- `module.clif`: `cl-module` with an import inside, `cl:outdiscourse`, restricted quantification.
- `recover.clif` (lane b): deviations the parser recovers from with diagnostics: items after an
  early-closed `cl-text`, `cl-commennt`, typographic quotes, an apostrophe inside a quoted
  string, a free bare `...`, an unparenthesized binding, a stray closing parenthesis; also a
  nested `cl-text`, `cl-domain` with `cl-excludes`, `"…"` names, numerals and `//` comments.
