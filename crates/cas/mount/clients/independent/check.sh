#!/usr/bin/env bash
set -euo pipefail
here=$(cd -- "$(dirname -- "$0")" && pwd)
tmp=$(mktemp -d)
trap 'rm -rf -- "$tmp"' EXIT
export CASFS_TEST_CLIENTS="$tmp"
cc -std=c11 -O2 -Wall -Wextra -Werror -I "$here/../../include" "$here/casfs-client.c" -o "$tmp/independent"
cc -std=c11 -O2 -Wall -Wextra -Werror "$here/../casctl.c" -o "$tmp/casctl"
cargo test --locked -p covalence-cas-mount --test control -- --nocapture

if [[ ${1:-} == --lean ]]; then
    cp -r "$here/lean" "$tmp/project"
    cd "$tmp/project"
    lake build
    [[ $(lake env lean --run Check.lean) == 52164 ]]
fi
