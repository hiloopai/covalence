#!/usr/bin/env bash
# Check SearchSegments.tla with TLC, then weaken each rule and require a counterexample.
#
#   check.sh <tla2tools.jar>
#
# Needs Java 11 or later and TLC 1.7.4:
# https://github.com/tlaplus/tlaplus/releases/download/v1.7.4/tla2tools.jar
set -euo pipefail

jar=$(realpath "${1:?usage: check.sh <tla2tools.jar>}")
echo "936a262061c914694dfd669a543be24573c45d5aa0ff20a8b96b23d01e050e88  $jar" | sha256sum --check --quiet
scratch=$(mktemp -d)
trap 'rm -rf -- "$scratch"' EXIT
cp -- "$(dirname -- "$(realpath "$0")")"/SearchSegments.{tla,cfg} "$(dirname -- "$(realpath "$0")")"/Live.cfg "$scratch"
cd -- "$scratch"

# expect <exit code> <text> <config> [<constant> <value>]
expect() {
    local want=$1 text=$2 config=$3 name="$3 ${4:-} ${5:-}" status=0
    if [[ -n ${4:-} ]]; then
        sed "s/^    $4 = .*/    $4 = $5/" "$config" > weakened.cfg
        ! cmp -s "$config" weakened.cfg || { echo "no constant $4 in $config" >&2; exit 1; }
        config=weakened.cfg
    fi
    java -XX:+UseParallelGC -cp "$jar" tlc2.TLC -workers auto -metadir "$scratch/states" \
        -config "$config" SearchSegments.tla > log 2>&1 || status=$?
    rm -rf "$scratch/states"
    if [[ $status != "$want" ]] || ! grep -Fq -- "$text" log; then
        tail -60 log >&2
        echo "$name: expected exit $want and: $text; got exit $status" >&2
        exit 1
    fi
    echo "$name: $text ($(grep -Eo '[0-9]+ distinct states' log | tail -1))"
}

expect 0 'No error has been found' SearchSegments.cfg
expect 0 'No error has been found' Live.cfg
expect 13 'Action property Forward is violated' SearchSegments.cfg Fence FALSE
expect 12 'Invariant Exact is violated' SearchSegments.cfg Rebase '"forget"'
expect 12 'Invariant Exact is violated' SearchSegments.cfg Rebase '"base"'
expect 12 'Invariant Exact is violated' SearchSegments.cfg Match '"content"'
expect 12 'Invariant Exact is violated' SearchSegments.cfg MoveReads '"older"'
expect 13 'Temporal properties were violated' Live.cfg Shrink FALSE
