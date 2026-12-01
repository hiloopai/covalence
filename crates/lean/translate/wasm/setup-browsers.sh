#!/bin/sh
# Install the SpiderMonkey shell (Firefox's engine) for the opt-in browser
# engines of the conformance harness (#634). JavaScriptCore (Safari's engine)
# needs no install on macOS: its shell ships with the OS at
#   /System/Library/Frameworks/JavaScriptCore.framework/Versions/A/Helpers/jsc
#
# Usage: tools/wasm-lean/setup-browsers.sh
#   JSSHELL_DIR   install directory (default $HOME/.cache/covalence/lean/jsshell)
#   JSSHELL_VERSION / JSSHELL_SHA256   override the pinned release and checksum
#
# The archive is Mozilla's official `jsshell-mac.zip` of a Firefox release
# (a universal x86_64/arm64 binary), checked against the SHA-256 recorded here
# (the same value as the release's SHA256SUMS file). run-spidermonkey.mjs finds
# the shell at $SPIDERMONKEY, else $JSSHELL_DIR/js.
set -eu
VERSION="${JSSHELL_VERSION:-157.0}"
SHA256="${JSSHELL_SHA256:-4bae41d92fbabf87885fb69725c1c5a691ea88bb32e059f56cc81fae025f7bd5}"
DIR="${JSSHELL_DIR:-$HOME/.cache/covalence/lean/jsshell}"
URL="https://archive.mozilla.org/pub/firefox/releases/$VERSION/jsshell/jsshell-mac.zip"

if [ -x "$DIR/js" ] && [ "$(cat "$DIR/VERSION" 2>/dev/null)" = "$VERSION" ]; then
  echo "SpiderMonkey $VERSION already installed at $DIR/js"
else
  tmp="$(mktemp -d)"
  trap 'rm -rf "$tmp"' EXIT
  echo "downloading $URL"
  curl -sSfL -o "$tmp/jsshell-mac.zip" "$URL"
  got="$(shasum -a 256 "$tmp/jsshell-mac.zip" | cut -d' ' -f1)"
  if [ "$got" != "$SHA256" ]; then
    echo "SHA-256 mismatch: expected $SHA256, got $got" >&2
    exit 1
  fi
  mkdir -p "$DIR"
  unzip -oq "$tmp/jsshell-mac.zip" -d "$DIR"
  # curl sets no quarantine attribute; clear it anyway in case the archive
  # came from a browser download.
  xattr -dr com.apple.quarantine "$DIR" 2>/dev/null || true
  echo "$VERSION" > "$DIR/VERSION"
  echo "installed SpiderMonkey $VERSION at $DIR/js"
fi
"$DIR/js" --version || true

JSC=/System/Library/Frameworks/JavaScriptCore.framework/Versions/A/Helpers/jsc
if [ -x "$JSC" ]; then echo "JavaScriptCore shell: $JSC"; else echo "JavaScriptCore shell not found at $JSC" >&2; fi
