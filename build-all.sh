#!/usr/bin/env bash
# Cross-compile pubquiz for Linux, macOS and Windows into dist/.
# Needs: rustup, zig (brew install zig / https://ziglang.org) and cargo-zigbuild (cargo install cargo-zigbuild).
# zig acts as the C compiler for the bundled SQLite.
set -euo pipefail
cd "$(dirname "$0")"

TARGETS=(
  x86_64-unknown-linux-musl
  aarch64-unknown-linux-musl
  x86_64-pc-windows-gnu
  aarch64-apple-darwin
  x86_64-apple-darwin
)
command -v cargo-zigbuild >/dev/null || { echo "install cargo-zigbuild first: cargo install cargo-zigbuild"; exit 1; }
command -v zig >/dev/null || { echo "install zig first (brew install zig)"; exit 1; }

rm -rf dist && mkdir -p dist
for t in "${TARGETS[@]}"; do
  echo "==> $t"
  rustup target add "$t" >/dev/null
  cargo zigbuild --release --target "$t"
  ext=""; [[ $t == *windows* ]] && ext=".exe"
  d="dist/pubquiz-$t"; mkdir -p "$d"
  cp "target/$t/release/pubquiz$ext" "$d/"
  cp quiz.json README.md pubquiz.1 "$d/"
  (cd dist && if [[ $t == *windows* ]]; then zip -qr "pubquiz-$t.zip" "pubquiz-$t"; else tar czf "pubquiz-$t.tar.gz" "pubquiz-$t"; fi)
done
echo "Done. See dist/"
