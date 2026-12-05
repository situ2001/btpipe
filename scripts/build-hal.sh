#!/usr/bin/env bash
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
mode="${1:-build}"
case "$mode" in
  build) build="$(mktemp -d "$OUT_DIR/hal.XXXXXXXX")" ;;
  clippy) build="$(mktemp -d)" ;;
  *) printf 'Usage: bash scripts/build-hal.sh [build|clippy]\n' >&2; exit 2 ;;
esac
trap 'rm -rf "$build"' EXIT

project="$build/driver"
mkdir -p "$project"
cp "$root/driver/manifest.toml" "$project/Cargo.toml"
cp "$root/driver/Cargo.lock" "$project/Cargo.lock"
cp -R "$root/driver/src" "$project/"
cp "$root/src/hal_protocol.rs" "$project/src/hal_protocol.rs"

export MACOSX_DEPLOYMENT_TARGET=14.2
if [[ "$mode" == clippy ]]; then
  cargo clippy --locked --all-targets --manifest-path "$project/Cargo.toml" -- -D warnings
  exit 0
fi

bundle="$build/BTPipeOutput.driver"
mkdir -p "$bundle/Contents/MacOS"
cp "$root/driver/Info.plist" "$bundle/Contents/Info.plist"

cargo_target="$OUT_DIR/hal-target"
# Keep the nested Cargo invocation independent of the outer build's file locks.
CARGO_BUILD_BUILD_DIR="$OUT_DIR/hal-build" \
  "$CARGO" build --locked --release --lib --manifest-path "$project/Cargo.toml" \
  --target "$TARGET" --target-dir "$cargo_target"

xcrun clang -target "$TARGET" -bundle -mmacosx-version-min=14.2 -framework CoreFoundation \
  -Wl,-dead_strip -Wl,-u,_BTPipeOutput_Create -Wl,-exported_symbol,_BTPipeOutput_Create \
  "$cargo_target/$TARGET/release/libbtpipe_hal.a" -o "$bundle/Contents/MacOS/BTPipeOutput"
codesign --force --sign - "$bundle"
codesign --display --verbose=3 "$bundle" 2>&1 |
  sed -n 's/^CDHash=//p' | grep -Ex '[0-9a-fA-F]{40}' > "$build/BTPipeOutput.cdhash"
/usr/bin/ditto -c -k --keepParent "$bundle" "$build/BTPipeOutput.driver.zip"

mv "$build/BTPipeOutput.cdhash" "$build/BTPipeOutput.driver.zip" "$OUT_DIR/"
