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

1. Set `revision` and `version` in `Formula/btpipe.rb` and align the Formula's build steps with that revision. Push the commit to trigger `.github/workflows/homebrew.yml`.
2. Download the `btpipe-homebrew-bottle` workflow artifact.
3. Copy the bottle archive into `Bottles/` using the `filename` from the generated JSON.
4. Update the `bottle do` block (`root_url`, tag, cellar, rebuild, and `sha256`) in `Formula/btpipe.rb` from the JSON.
5. Commit `Formula/btpipe.rb` and the new bottle in `Bottles/` together and push.
