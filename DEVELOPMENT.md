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
bash scripts/build-hal.sh test
```

Enable trace logging for CLI subcommands via `RUST_LOG`:

```sh
RUST_LOG=btpipe=trace cargo run --release -- stream --xpc --takeover 'Your headset'
```

## Update the Homebrew bottle

Pushes to `main` run **Homebrew bottle** unless all changes are confined to `README.md`, `DEVELOPMENT.md`, `assets/**`, or `.github/workflows/macos.yml`. Publication runs are serialized separately from manual previews.

The workflow uses the Formula in [situ2001/homebrew-tap](https://github.com/situ2001/homebrew-tap). It pins the source commit, builds a bottle, and pushes the updated Formula and archive together to a tap branch. The tap opens a PR after verifying that the bottle installs on macOS 15 and 26.

To try a Formula change, run **Homebrew bottle** with the tap branch as `tap_ref` and download the `btpipe-homebrew-bottle` artifact. Enable `publish` to send the result to the tap. Publication requires a source commit on `main`.

Both repositories must be public for the build. The submit job uses the tap's write-enabled deploy key stored as `HOMEBREW_TAP_WRITE_KEY` in `btpipe`.
