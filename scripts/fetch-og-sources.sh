#!/usr/bin/env bash
#
# Fetch the original Internxt node sources + the published CLI into ./og
# (the reference material this Rust port is based on).
#
# The Rust port is pinned to the upstream commits / versions recorded in TODO.md.
# This script checks out exactly those commits so `og/` matches what we ported from.
#
# Usage:  ./scripts/fetch-og-sources.sh
# Re-run safe: it skips repos already cloned (delete og/<name> to refresh).
set -euo pipefail

cd "$(dirname "$0")/.."
mkdir -p og
cd og

# repo  url  pinned-commit
clone_pin() {
  local name="$1" url="$2" commit="$3"
  if [ -d "$name/.git" ]; then
    echo "== $name already present, fetching =="
    git -C "$name" fetch --quiet origin
  else
    echo "== cloning $name =="
    git clone --quiet "$url" "$name"
  fi
  git -C "$name" checkout --quiet "$commit"
  echo "   $name -> $(git -C "$name" rev-parse --short HEAD)"
}

clone_pin cli     https://github.com/internxt/cli.git     a1d48924a3908ea6f775ad09b6da2c99265e8107  # v1.6.13
clone_pin inxt-js https://github.com/internxt/inxt-js.git d5e81255725f8f6a241279da86fd05aa54b59724  # v3.3.6
clone_pin lib     https://github.com/internxt/lib.git     3b185c8788e204b2ddaa75a96aedf8be6d1700b7  # v1.5.2
clone_pin sdk     https://github.com/internxt/sdk.git     6007aeb57786431363442ae50c7ec9e121fa8e5b  # v1.29.4

# Published CLI + its runtime deps (gives og/node_modules/@internxt/* at the
# versions the released CLI actually runs).
echo "== installing @internxt/cli@1.6.13 into og/node_modules =="
npm install --no-save --prefix . @internxt/cli@1.6.13

echo "Done. Reference sources are in ./og (git-ignored)."
