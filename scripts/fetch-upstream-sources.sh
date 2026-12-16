#!/usr/bin/env bash
#
# Fetch the original Internxt node sources + the published CLI into ./upstream
# (the reference material this Rust port is based on).
#
# The Rust port is pinned to the upstream commits / versions recorded in TODO.md.
# This script checks out exactly those commits so `upstream/` matches what we ported from.
#
# Usage:  ./scripts/fetch-upstream-sources.sh
# Re-run safe: it skips repos already cloned (delete upstream/<name> to refresh).
set -euo pipefail

cd "$(dirname "$0")/.."
mkdir -p upstream
cd upstream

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

clone_pin cli     https://github.com/internxt/cli.git     614d2433655ea07316e4f5306186770cbcfabd8c  # v1.6.13
clone_pin inxt-js https://github.com/internxt/inxt-js.git d5e81255725f8f6a241279da86fd05aa54b59724  # v3.3.6
clone_pin lib     https://github.com/internxt/lib.git     76bb055332765beb65cb7cb519c9900a516af5a0  # v1.5.2
clone_pin sdk     https://github.com/internxt/sdk.git     1ef1cdd97e4226b1674af7e4864f0d9fc169d066  # v1.29.1 (what cli 1.6.13 pins)

# Published CLI + its runtime deps (gives upstream/node_modules/@internxt/* at the
# versions the released CLI actually runs).
echo "== installing @internxt/cli@1.6.13 into upstream/node_modules =="
npm install --no-save --prefix . @internxt/cli@1.6.13

echo "Done. Reference sources are in ./upstream (git-ignored)."
