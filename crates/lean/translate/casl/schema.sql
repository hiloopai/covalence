-- SQLite intermediate representation of imported CASL libraries (tools/casl-lean,
-- docs/HetsImport.md). Raw .casl (vendor/hets-lib) -> JSON ASTs -> this database -> Lean.
PRAGMA foreign_keys = ON;

-- Every vendored .casl file, as recorded in vendor/hets-lib/manifest.json.
CREATE TABLE file (
  path      TEXT PRIMARY KEY,             -- relative to the Hets-lib root, e.g. Basic/Algebra_I.casl
  sha256    TEXT NOT NULL CHECK (length(sha256) = 64),
  size      INTEGER NOT NULL,
  commit_id TEXT NOT NULL                 -- the pinned Hets-lib commit
);

-- Parse outcome per file.
CREATE TABLE parse (
  path       TEXT PRIMARY KEY REFERENCES file(path),
  status     TEXT NOT NULL CHECK (status IN ('ok', 'failed')),
  error      TEXT,
  roundtrip  INTEGER CHECK (roundtrip IN (0, 1)),   -- parse . print . parse = parse
  ast_json   TEXT                                   -- serde_json of ast::Library
);

-- Library items in order: spec and view definitions, downloads (`from L get …`).
CREATE TABLE item (
  id       INTEGER PRIMARY KEY,
  path     TEXT NOT NULL REFERENCES file(path),
  ordinal  INTEGER NOT NULL,
  kind     TEXT NOT NULL CHECK (kind IN ('spec', 'view', 'download', 'other')),
  name     TEXT,                            -- spec or view name; library name for downloads
  casl     TEXT NOT NULL,                   -- canonical print
  json     TEXT NOT NULL,                   -- serde_json of ast::LibItem
  supported INTEGER NOT NULL CHECK (supported IN (0, 1)),  -- within the imported fragment
  reason   TEXT,                            -- why not, when unsupported (coverage.rs)
  UNIQUE (path, ordinal)
);

-- Finite signatures (Lean `Hets.CASL.FinSig`): sorts, operations, predicates by position.
CREATE TABLE signature (
  id    INTEGER PRIMARY KEY,
  lean  TEXT NOT NULL UNIQUE               -- Lean name of the emitted `FinSig`
);

CREATE TABLE symbol (
  sig_id   INTEGER NOT NULL REFERENCES signature(id),
  kind     TEXT NOT NULL CHECK (kind IN ('sort', 'op', 'pred')),
  ordinal  INTEGER NOT NULL,              -- position among the symbols of this kind
  name     TEXT NOT NULL,                 -- CASL name, e.g. __*__
  profile  TEXT,                          -- JSON [args, result] of sort ordinals (NULL for sorts)
  PRIMARY KEY (sig_id, kind, ordinal)
);

-- Signature morphisms (Lean `FinSig.Mor`): index maps.
CREATE TABLE morphism (
  id      INTEGER PRIMARY KEY,
  src     INTEGER NOT NULL REFERENCES signature(id),
  tgt     INTEGER NOT NULL REFERENCES signature(id),
  sorts   TEXT NOT NULL,                  -- JSON array: image of each sort ordinal
  ops     TEXT NOT NULL,                  -- JSON array: image of each op ordinal
  preds   TEXT NOT NULL,                  -- JSON array: image of each pred ordinal
  lean    TEXT NOT NULL                   -- Lean term (`(Mor.id relSig).toHom`, `renLe.toHom`, …)
);

-- Development graph nodes (Hets static analysis, simplified: one node per named spec and per
-- anonymous union, renaming and extension).
CREATE TABLE node (
  id       INTEGER PRIMARY KEY,
  path     TEXT NOT NULL REFERENCES file(path),
  lean     TEXT NOT NULL,                 -- constructor of the emitted `Node` type
  spec     TEXT,                          -- the named spec, when the node is one
  kind     TEXT NOT NULL CHECK (kind IN ('basic', 'union', 'rename', 'extension', 'hide')),
  sig_id   INTEGER NOT NULL REFERENCES signature(id),
  rank     INTEGER NOT NULL,              -- links go from lower to higher rank
  UNIQUE (path, lean)
);

-- Local axioms of the nodes, including those expanded from operation attributes.
CREATE TABLE sentence (
  node_id  INTEGER NOT NULL REFERENCES node(id),
  ordinal  INTEGER NOT NULL,
  label    TEXT,                          -- %(label)%, or the attribute (assoc, comm, unit)
  origin   TEXT NOT NULL CHECK (origin IN ('axiom', 'attribute', 'implied')),
  casl     TEXT NOT NULL,                 -- canonical print
  json     TEXT NOT NULL,                 -- serde_json of the resolved ast::Formula
  lean     TEXT NOT NULL,                 -- Lean name of the emitted sentence
  PRIMARY KEY (node_id, ordinal)
);

-- Definition and theorem links. Theorem links are proof obligations: %implies/%cons/%def/%mono
-- annotations and views.
CREATE TABLE link (
  id        INTEGER PRIMARY KEY,
  src       INTEGER NOT NULL REFERENCES node(id),
  tgt       INTEGER NOT NULL REFERENCES node(id),
  morphism  INTEGER NOT NULL REFERENCES morphism(id),
  kind      TEXT NOT NULL CHECK (kind IN ('global_def', 'local_def', 'hiding_def',
                                          'global_thm', 'local_thm', 'hiding_thm')),
  origin    TEXT CHECK (origin IN ('implies', 'cons', 'def', 'mono', 'view')),
  view      TEXT,                         -- the view name, for origin = 'view'
  lean_goal TEXT                          -- Lean name of the emitted `ThmLink` goal
);

-- Lean emission and proof status per module and goal.
CREATE TABLE emission (
  module   TEXT NOT NULL,                 -- e.g. Silmaril.Logic.Institution.Hets.Lib.AlgebraI
  path     TEXT NOT NULL REFERENCES file(path),
  status   TEXT NOT NULL CHECK (status IN ('emitted', 'builds', 'failed')),
  PRIMARY KEY (module, path)
);

CREATE TABLE goal_status (
  link_id  INTEGER PRIMARY KEY REFERENCES link(id),
  status   TEXT NOT NULL CHECK (status IN ('open', 'derived', 'refuted')),
  theorem  TEXT                           -- Lean name of the `Derivable` (or refutation) theorem
);
