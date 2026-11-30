#!/usr/bin/env bash
set -euo pipefail

if (( $# < 2 )); then
    printf 'Usage: bash run.sh CONTAINERD_CHECKOUT SCRATCH [generate DIRECTORY | check DIRECTORY | snapshot LAYER.tar...]\n' >&2
    exit 2
fi

reference=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
upstream=$(cd -- "$1" && pwd)
mkdir -p -- "$2"
scratch=$(cd -- "$2" && pwd)
shift 2
pin=207ad711eabd375a01713109a8a197d197ff6542

if [[ $(git -C "$upstream" rev-parse HEAD) != "$pin" ]] ||
    [[ -n $(git -C "$upstream" status --porcelain --untracked-files=all) ]]; then
    printf 'Expected a clean containerd checkout at %s\n' "$pin" >&2
    exit 1
fi

export CGO_ENABLED=0 GOENV=off GOFLAGS= GOOS=linux GOPROXY=off GOSUMDB=off GOTOOLCHAIN=local GOWORK=off
export GOCACHE="$scratch/go-cache" GOPATH="$scratch/go-path" TMPDIR="$scratch"
if [[ $(go env GOVERSION) != go1.23.2 ]]; then
    printf 'The reference fixtures use Go 1.23.2\n' >&2
    exit 1
fi

build=$(mktemp -d "$scratch/reference-build.XXXXXXXX")
trap 'rm -rf -- "$build"' EXIT
(
    cd -- "$upstream"
    go build -buildvcs=false -mod=vendor -trimpath -o "$build/reference" \
        "$reference/main_linux.go" "$reference/fixtures_linux.go"
)
if (( $# == 0 )); then
    set -- generate "$scratch/fixtures"
fi
"$build/reference" "$@"
