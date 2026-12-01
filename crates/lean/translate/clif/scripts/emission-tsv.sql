-- Export the `emission` table as tools/clif-lean/colore-emission.tsv (one row per vendored
-- file and emitter, plus one `skipped` row per file without a licence header):
--   sqlite3 colore.db < tools/clif-lean/scripts/emission-tsv.sql > tools/clif-lean/colore-emission.tsv
-- A module whose translation is partial (the parser dropped malformed items of its file, or of
-- a file in its import closure) has status `partial-<status>` (`partial-builds`, …) and the
-- column `partial` says what it lacks; the dropped items themselves are listed in the header
-- of the generated file.
.headers on
.mode tabs
SELECT path, emitter, module, status, partial, reason FROM (
  SELECT e.path, e.emitter, e.module,
         CASE WHEN e.partial IS NOT NULL AND e.status <> 'unsupported'
              THEN 'partial-' || e.status ELSE e.status END AS status,
         coalesce(e.partial, '') AS partial,
         coalesce(replace(replace(e.reason, char(10), ' '), char(9), ' '), '') AS reason, 0 AS k
    FROM emission e
  UNION ALL
  SELECT f.path, 'none', '', 'skipped', '', 'not vendored: no licence header', 1
    FROM file f WHERE f.vendored = 0
) ORDER BY k, path, emitter;
