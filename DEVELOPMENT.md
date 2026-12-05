# Development

Guide for building `btpipe` from source, running checks, and updating the Homebrew bottle.

## Prerequisites

- macOS 14.2 or later (Apple Silicon for Homebrew bottles)
- Rust toolchain
- Xcode Command Line Tools

## Build from source

Initialize the `libldac` submodule and build `btpipe`:

```sh
git submodule update --init -- vendor/libldac
cargo build --release --locked
```

Cargo builds and signs the Core Audio HAL driver and embeds the bundle in `btpipe`. Install the binary with `cargo install --path . --locked`.

Before running `stream` with the default HAL input, launch the TUI with `cargo run --release` and install the driver from **More actions → HAL driver**.

```sh
cargo run --release
cargo run --release -- list
cargo run --release -- stream --xpc --takeover 'Your headset'
cargo run --release -- test --xpc --takeover 'Your headset'
```

`cargo package --locked` builds from the extracted `.crate` to verify that the package contains the sources for both the CLI and the HAL driver.

## Verification & logging

```sh
cargo clippy --all-targets -- -D warnings
bash scripts/build-hal.sh clippy
cargo test
```

Enable trace logging for CLI subcommands via `RUST_LOG`:

```sh
RUST_LOG=btpipe=trace cargo run --release -- stream --xpc --takeover 'Your headset'
```

## Update the Homebrew bottle

1. In [situ2001/homebrew-tap](https://github.com/situ2001/homebrew-tap), update the source revision, version, and build steps in `Formula/btpipe.rb` on a branch.
2. Run the **Homebrew bottle** workflow in `btpipe` with that tap branch as `tap_ref`.
3. Download `btpipe-homebrew-bottle`. Copy the archive to `Bottles/` using the `filename` in the generated JSON. Update the bottle tag, cellar, rebuild number, and checksum in the formula from the same JSON.
4. Commit the formula and bottle together in `homebrew-tap`. Its workflow checks installation on macOS 15 and 26.
