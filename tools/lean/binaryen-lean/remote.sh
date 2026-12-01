#!/usr/bin/env bash
# Run the prodigy build of `binaryen-lean` on local files.
#
#   tools/binaryen-lean/remote.sh IN.wasm -o OUT.wasm [driver flags...]
#   tools/binaryen-lean/remote.sh --batch DIR [driver flags...]
#
# Single mode copies one file each way (three ssh/scp round trips).
# Batch mode runs every DIR/*/in.wasm in ONE driver process and ONE ssh round trip:
# the inputs go over as a tar stream on stdin, the driver runs `--batch`, and a tar
# stream of DIR/*/lean.wasm plus DIR/batch.jsonl (one JSON line per input, in
# DIR/*/ order) comes back on stdout.
#
# The executable is the one plean.sh built for $BINARYEN_LEAN_BRANCH (default
# wasm/binaryen-exe-main): ~/silmaril-work/wt/<branch with / as __>/.lake/build/bin/.
# Everything on the remote side happens in a fresh /tmp directory, removed afterwards.
set -euo pipefail
branch="${BINARYEN_LEAN_BRANCH:-wasm/binaryen-exe-main}"
host="${BINARYEN_LEAN_HOST:-prodigy}"
exe="silmaril-work/wt/${branch//\//__}/.lake/build/bin/binaryen-lean"

if [[ "${1:-}" == "--batch" ]]; then
  dir="$2"; shift 2
  flags="$(printf ' %q' "$@")"
  names=()
  for f in "$dir"/*/in.wasm; do names+=("$(basename "$(dirname "$f")")"); done
  [[ ${#names[@]} -gt 0 ]] || { echo "remote.sh: no $dir/*/in.wasm" >&2; exit 2; }
  list=""
  for n in "${names[@]}"; do list+="$n/in.wasm $n/lean.wasm"$'\n'; done
  printf '%s' "$list" > "$dir/batch.list"
  # shellcheck disable=SC2029  # $flags and $exe are expanded locally on purpose
  (cd "$dir" && COPYFILE_DISABLE=1 tar --no-xattrs -cf - batch.list "${names[@]/%//in.wasm}") |
    ssh "$host" "set -e; t=\$(mktemp -d /tmp/binaryen-lean-batch.XXXXXX); cd \$t; tar xf -;
      \$HOME/$exe --batch batch.list$flags > batch.jsonl 2> batch.err || echo \$? > batch.exit;
      tar cf - batch.jsonl batch.err \$(ls batch.exit 2>/dev/null) */lean.wasm; cd /; rm -rf \$t" |
    (cd "$dir" && tar xf -)
  if [[ -s "$dir/batch.err" ]]; then cat "$dir/batch.err" >&2; fi
  if [[ -f "$dir/batch.exit" ]]; then
    code="$(cat "$dir/batch.exit")"; rm -f "$dir/batch.exit"
    # 1: some inputs failed, each reported on its JSON line; anything else is fatal.
    echo "remote.sh: driver exited with $code" >&2
    [[ "$code" == 1 ]] || exit 1
  fi
  exit 0
fi

in="$1"; shift
[[ "${1:-}" == "-o" ]] || { echo "usage: remote.sh IN.wasm -o OUT.wasm [flags] | remote.sh --batch DIR [flags]" >&2; exit 2; }
outf="$2"; shift 2
tmp="/tmp/binaryen-lean-remote-$$-$RANDOM"
ssh "$host" mkdir -p "$tmp"
scp -q "$in" "$host:$tmp/in.wasm"
ssh "$host" "\$HOME/$exe" "$tmp/in.wasm" -o "$tmp/out.wasm" "$@"
scp -q "$host:$tmp/out.wasm" "$outf"
ssh "$host" rm -rf "$tmp"
