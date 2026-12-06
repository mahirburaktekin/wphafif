#!/usr/bin/env bash
# Keeps a compiled `target/` between cloud sessions in the shared project
# folder, so a new session builds in ~1 min instead of ~4.
#   scripts/cloud-cache.sh restore   # before `cargo build`
#   scripts/cloud-cache.sh save      # after a successful `cargo build`
# The cache is keyed by rustc version + Cargo.lock; a stale key just means a
# normal full build. Also installs the apt packages the build needs. Files are split into 400 MB parts (the folder has a
# ~500 MB per-file limit).
set -euo pipefail
cd "$(dirname "$0")/.."
DIR="${HAFIF_CACHE_DIR:-/mnt/project-files/hafif/build-cache}"
KEY="$( { rustc -V; cat Cargo.lock; } | sha256sum | cut -c1-16)"
# zstd + the Linux libraries the build needs (missing in a fresh container).
pkgs="zstd libasound2-dev libfontconfig-dev libxkbcommon-dev libdbus-1-dev pkg-config"
if ! dpkg -s $pkgs >/dev/null 2>&1; then
  sudo apt-get update -q >/dev/null 2>&1 || true
  sudo apt-get install -y -q $pkgs >/dev/null
fi
case "${1:-}" in
  restore)
    if ls "$DIR/$KEY/part."* >/dev/null 2>&1; then
      rm -rf target
      cat "$DIR/$KEY/part."* | tar -I zstd -xf -
      echo "cache restored ($KEY)"
    else
      echo "no cache for $KEY, full build needed"
    fi ;;
  save)
    [ -d target/debug ] || { echo "build first"; exit 1; }
    tmp="$(mktemp -d)"
    tar -I 'zstd -T0 -3' -cf "$tmp/t.tar.zst" target/debug
    mkdir -p "$DIR"
    find "$DIR" -mindepth 1 -maxdepth 1 -type d ! -name "$KEY" -exec rm -rf {} +
    rm -rf "$DIR/$KEY.new" && mkdir "$DIR/$KEY.new"
    split -b 400M -d "$tmp/t.tar.zst" "$DIR/$KEY.new/part."
    rm -rf "$DIR/$KEY" && mv "$DIR/$KEY.new" "$DIR/$KEY"
    rm -rf "$tmp"; echo "cache saved ($KEY)" ;;
  *) echo "usage: $0 restore|save"; exit 2 ;;
esac
