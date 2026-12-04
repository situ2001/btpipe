#!/usr/bin/env bash
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
output="$root/target/hal"
bundle_name=LDACMacOutput.driver
bundle="$output/$bundle_name"
mkdir -p "$output"
build="$(mktemp -d "$output/.build.XXXXXXXX")"
trap 'rm -rf "$build"' EXIT

contents="$build/$bundle_name/Contents"
mkdir -p "$contents/MacOS"
cp "$root/driver/Info.plist" "$contents/Info.plist"

target="$(rustc -vV | sed -n 's/^host: //p')"
cargo_target="$output/cargo"
MACOSX_DEPLOYMENT_TARGET=14.2 cargo build --locked --release --lib \
  --manifest-path "$root/driver/Cargo.toml" --target "$target" --target-dir "$cargo_target"

xcrun clang -bundle -mmacosx-version-min=14.2 -framework CoreFoundation \
  -Wl,-dead_strip -Wl,-u,_LDACMacOutput_Create -Wl,-exported_symbol,_LDACMacOutput_Create \
  "$cargo_target/$target/release/libldac_mac_hal.a" -o "$contents/MacOS/LDACMacOutput"
codesign --force --sign - "$build/$bundle_name"

rm -rf "$bundle"
mv "$build/$bundle_name" "$bundle"
printf '%s\n' "$bundle"
