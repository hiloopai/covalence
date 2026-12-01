-- SQLite intermediate representation of COLORE (tools/clif-lean, docs/CommonLogic.md).
-- Rows derived from COLORE content are CC BY-SA 4.0 derivatives (vendor/colore/README.md).
PRAGMA foreign_keys = ON;

-- Every .clif file at the pinned commit, vendored or not.
CREATE TABLE file (
  path      TEXT PRIMARY KEY,           -- relative to the COLORE root, e.g. ontologies/between/bet.clif
  sha256    TEXT NOT NULL CHECK (length(sha256) = 64),
  size      INTEGER NOT NULL,
  family    TEXT NOT NULL,              -- first directory under ontologies/
  licence   TEXT,                       -- 'CC-BY-SA-4.0' or NULL (no licence header)
  vendored  INTEGER NOT NULL CHECK (vendored IN (0, 1)),
  CHECK (vendored = 0 OR licence = 'CC-BY-SA-4.0')
);

-- Parse outcome per file.
CREATE TABLE parse (
  path         TEXT PRIMARY KEY REFERENCES file(path),
  status       TEXT NOT NULL CHECK (status IN ('ok', 'recovered', 'failed')),
  error        TEXT,
  roundtrip    INTEGER CHECK (roundtrip IN (0, 1)),
  ast_json     TEXT                     -- serde_json of ast::Document (spans included)
);

CREATE TABLE diagnostic (
  path   TEXT NOT NULL REFERENCES file(path),
  kind   TEXT NOT NULL,
  line   INTEGER NOT NULL,
  detail TEXT
);

-- Texts (normally one per file).
CREATE TABLE text (
  id    INTEGER PRIMARY KEY,
  path  TEXT NOT NULL REFERENCES file(path),
  iri   TEXT,                           -- the cl-text name
  ordinal INTEGER NOT NULL,
  UNIQUE (path, ordinal)
);

CREATE TABLE import (
  text_id  INTEGER NOT NULL REFERENCES text(id),
  ordinal  INTEGER NOT NULL,
  iri      TEXT NOT NULL,
  target   TEXT REFERENCES file(path),  -- NULL when unresolved
  module   TEXT,                        -- enclosing cl-module name, if any
  PRIMARY KEY (text_id, ordinal)
);

CREATE TABLE sentence (
  text_id  INTEGER NOT NULL REFERENCES text(id),
  ordinal  INTEGER NOT NULL,
  module   TEXT,                        -- enclosing cl-module name, if any
  comment  TEXT,                        -- attached or preceding cl-comment
  clif     TEXT NOT NULL,               -- canonical print
  json     TEXT NOT NULL,               -- serde_json of ast::Sentence
  line     INTEGER NOT NULL,
  first_order INTEGER NOT NULL CHECK (first_order IN (0, 1)),  -- no sequence markers
  PRIMARY KEY (text_id, ordinal)
);

-- Inferred symbol table per text: how each free name is used.
CREATE TABLE symbol (
  text_id  INTEGER NOT NULL REFERENCES text(id),
  name     TEXT NOT NULL,
  role     TEXT NOT NULL CHECK (role IN ('const', 'fn', 'rel', 'fn_var', 'rel_var', 'module')),
  arity    INTEGER,                     -- NULL for const/module and variadic (sequence-marker) uses
  lean     TEXT NOT NULL,               -- mangled Lean field name
  PRIMARY KEY (text_id, name, role, arity)
);

-- Declared metatheoretic relations (directories mappings/, interprets/, definitions/,
-- consistency/, theorems/), as semi-formal rows upgraded to Lean theorems when proved.
CREATE TABLE relation (
  id        INTEGER PRIMARY KEY,
  kind      TEXT NOT NULL CHECK (kind IN ('mapping', 'interpretation', 'definition',
                                          'consistency', 'theorem', 'import')),
  family    TEXT NOT NULL,
  source    TEXT,                       -- IRI or path of the source theory
  target    TEXT,                       -- IRI or path of the target theory
  file      TEXT REFERENCES file(path), -- the file declaring it
  status    TEXT NOT NULL CHECK (status IN ('declared', 'stated', 'proved', 'refuted')),
  lean_decl TEXT,                       -- fully qualified Lean name when stated/proved
  note      TEXT
);

-- Lean emission and build status per file and emitter.
CREATE TABLE emission (
  path     TEXT NOT NULL REFERENCES file(path),
  emitter  TEXT NOT NULL CHECK (emitter IN ('deep', 'shallow', 'correspond')),
  module   TEXT NOT NULL,               -- Lean module name
  status   TEXT NOT NULL CHECK (status IN ('emitted', 'unsupported', 'builds', 'fails')),
  reason   TEXT,
  -- Number of items of this file the parser dropped as malformed (`diagnostic` rows whose
  -- detail starts with "dropped malformed item: "): the module lacks them.
  dropped  INTEGER NOT NULL DEFAULT 0,
  -- NULL when the translation is complete; otherwise what it lacks: the dropped items' lines
  -- and the partial files in the import closure. Exported as status `partial-<status>`.
  partial  TEXT,
  PRIMARY KEY (path, emitter)
);
