#!/usr/bin/env bash
set -euo pipefail

stage=$(mktemp -d)
cleanup() {
    if mountpoint -q "$stage/scratch"; then
        umount "$stage/scratch"
    fi
    rm -rf "$stage"
}
trap cleanup EXIT
mkdir "$stage/scratch"
case "$CAS_OVERLAY_BACKING" in
    ext4)
        truncate -s 1G "$stage/ext4.img"
        mkfs.ext4 -q -O verity "$stage/ext4.img"
        mount -o loop,noatime "$stage/ext4.img" "$stage/scratch"
        ;;
    tmpfs)
        mount -t tmpfs -o noatime tmpfs "$stage/scratch"
        ;;
    *) exit 2 ;;
esac

export CAS_OVERLAY_SCRATCH="$stage/scratch"
if [ "$CAS_OVERLAY_BASE" = fuse ]; then
    "$1" --ignored --nocapture --test-threads=1 mounted_fuse_preserves_copy_up_times
fi

"$1" --ignored --nocapture --test-threads=1 mounted_epochs_and_posix
