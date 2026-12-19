#!/usr/bin/env bash
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
mode="${1:-build}"
case "$mode" in
  build|clippy|test) ;;
  *) printf 'Usage: bash scripts/build-hal.sh [build|clippy|test]\n' >&2; exit 2 ;;
esac

OUT_DIR="${OUT_DIR:-$root/target/hal}"
project="$OUT_DIR/hal-src"
mkdir -p "$project/src"
# Keep Cargo's source paths and mtimes stable across unchanged builds.
/usr/bin/rsync -c "$root/driver/manifest.toml" "$project/Cargo.toml"
/usr/bin/rsync -c "$root/driver/Cargo.lock" "$project/"
/usr/bin/rsync -rc --delete --exclude=/hal_protocol.rs "$root/driver/src/" "$project/src/"
/usr/bin/rsync -c "$root/src/hal_protocol.rs" "$project/src/"

export MACOSX_DEPLOYMENT_TARGET=14.2
if [[ "$mode" == clippy ]]; then
  cargo clippy --locked --all-targets --manifest-path "$project/Cargo.toml" -- -D warnings
  exit 0
elif [[ "$mode" == test ]]; then
  cargo test --locked --manifest-path "$project/Cargo.toml"
  exit 0
fi

CARGO="${CARGO:-cargo}"
TARGET="${TARGET:-$(rustc -vV | sed -n 's/^host: //p')}"
build="$(mktemp -d "$OUT_DIR/hal.XXXXXXXX")"
trap 'rm -rf "$build"' EXIT
bundle="$build/BTPipeOutput.driver"
mkdir -p "$bundle/Contents/MacOS"
cp "$root/driver/Info.plist" "$bundle/Contents/Info.plist"

cargo_target="$OUT_DIR/hal-target"
# The outer workspace's wrapper (e.g. clippy-driver) changes Cargo's crate hash.
unset RUSTC_WORKSPACE_WRAPPER
# Keep the nested Cargo invocation independent of the outer build's file locks.
CARGO_BUILD_BUILD_DIR="$OUT_DIR/hal-build" \
  "$CARGO" build --locked --release --lib --manifest-path "$project/Cargo.toml" \
  --target "$TARGET" --target-dir "$cargo_target"

# Omit the debug map: its OSO records embed the archive's absolute OUT_DIR
# in the Mach-O image, changing both the linker UUID and the signed CDHash.
xcrun clang -target "$TARGET" -bundle -mmacosx-version-min=14.2 -framework CoreFoundation \
  -Wl,-S,-dead_strip -Wl,-u,_BTPipeOutput_Create -Wl,-exported_symbol,_BTPipeOutput_Create \
  "$cargo_target/$TARGET/release/libbtpipe_hal.a" -o "$bundle/Contents/MacOS/BTPipeOutput"
codesign --force --sign - "$bundle"
codesign --display --verbose=3 "$bundle" 2>&1 |
  sed -n 's/^CDHash=//p' | grep -Ex '[0-9a-fA-F]{40}' > "$build/BTPipeOutput.cdhash"
/usr/bin/ditto -c -k --keepParent "$bundle" "$build/BTPipeOutput.driver.zip"

mv "$build/BTPipeOutput.cdhash" "$build/BTPipeOutput.driver.zip" "$OUT_DIR/"
