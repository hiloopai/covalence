#!/bin/sh
# Rebuilds the example artefacts (see the README, "Examples"). Usage:
#   run-examples.sh OUT_DIR LEAN_PATH
# LEAN_PATH lists the search-path roots, `[package=]dir` entries separated by `:`.
# The facts cache is OUT_DIR/cache (shared by every run, project and commit);
# the database is $LG_DB (default OUT_DIR/all.sqlite).
set -eu
out=$1; lp=$2
here=$(cd "$(dirname "$0")" && pwd)
db=${LG_DB:-$out/all.sqlite}
lg="nice -n 10 $here/../target/release/lean-graph"
subj='["Silmaril.Compile.Core.Verified.compile"]'
root=Silmaril.Compile.Core.Verified.compile_sound
$lg extract --db "$db" --cache "$out/cache" --lean-path "$lp" --with-core 2> "$out/extract.log"
$lg analyze --db "$db" --filter "$here/silmaril.toml" --scope silmaril --roots $root \
  --trust-profile "$here/trust-mathlib-core.toml" \
  --param "cones.subjects=$subj" --param "dominators.subjects=$subj" --param "trust.subjects=$subj" \
  --summary "$out/silmaril-metrics.json" > "$out/silmaril-report.txt"
$lg analyze --db "$db" --filter "$here/mathlib.toml" --scope mathlib \
  --param betweenness.samples=16 --summary "$out/mathlib-metrics.json" > "$out/mathlib-report.txt"
$lg analyze --db "$db" --filter "$here/compiler.toml" --scope compiler --roots $root \
  --trust-profile "$here/trust-mathlib-core.toml" \
  --param "cones.subjects=$subj" --param "dominators.subjects=$subj" --param "trust.subjects=$subj" \
  --summary "$out/compiler-metrics.json" > "$out/compiler-report.txt"
# The reading surface of compile_sound relative to two trusted bases.
for t in trust-mathlib-core trust-core; do
  $lg analyze --db "$db" --filter "$here/silmaril.toml" --scope "$t" --roots $root \
    --analyses trust --trust-profile "$here/$t.toml" --param "trust.subjects=$subj" \
    --summary "$out/compile_sound.$t.json" > "$out/compile_sound.$t.txt"
done
$lg export --db "$db" --filter "$here/compiler.toml" --format json -o "$out/compiler.subgraph.json"
$lg export --db "$db" --filter "$here/compiler.toml" --format node-link -o "$out/compiler.node-link.json"
$lg export --db "$db" --filter "$here/compiler.toml" --format graphml -o "$out/compiler.graphml"
$lg export --db "$db" --filter "$here/compiler.toml" --format csv -o "$out/compiler"
$lg export --db "$db" --filter "$here/compiler.toml" --format modules -o "$out/compiler.modules.json"
$lg cone --db "$db" $root --mode statement --subject Silmaril.Compile.Core.Verified.compile --format json > "$out/compile_sound.statement.json"
$lg cone --db "$db" $root --mode statement --subject Silmaril.Compile.Core.Verified.compile --format sil-graph > "$out/compile_sound.statement.sil-graph.json"
$lg cone --db "$db" $root --mode statement --subject Silmaril.Compile.Core.Verified.compile \
  --trust-profile "$here/trust-mathlib-core.toml" --keep-core > "$out/compile_sound.statement.trusted.txt"
