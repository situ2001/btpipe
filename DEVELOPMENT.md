# Development

Guide for building `btpipe` from source, running checks, and updating the Homebrew bottle.

## Prerequisites

- macOS 14.2 or later (Apple Silicon for Homebrew bottles)
- Rust toolchain
- Xcode Command Line Tools

## Build from source

Initialize the `libldac` submodule and build the Core Audio HAL driver bundle:

```sh
git submodule update --init -- vendor/libldac
bash scripts/build-hal.sh
```

`scripts/build-hal.sh` compiles `driver/` and writes `target/hal/BTPipeOutput.driver` (ad-hoc signed). Running `btpipe` from the checkout automatically discovers `target/hal/BTPipeOutput.driver` for in-TUI install and update prompts.

Run the TUI or CLI directly with Cargo:

```sh
cargo run --release
cargo run --release -- list
cargo run --release -- stream --xpc --takeover 'Your headset'
cargo run --release -- test --xpc --takeover 'Your headset'
```

To install or remove the HAL driver manually outside the TUI:

```sh
sudo ditto target/hal/BTPipeOutput.driver /Library/Audio/Plug-Ins/HAL/BTPipeOutput.driver
sudo killall coreaudiod
```

```sh
sudo rm -rf /Library/Audio/Plug-Ins/HAL/BTPipeOutput.driver
sudo killall coreaudiod
```

## Verification & logging

```sh
cargo clippy --all-targets -- -D warnings
cargo clippy --manifest-path driver/Cargo.toml --all-targets -- -D warnings
cargo test
```

Enable trace logging for CLI subcommands via `RUST_LOG`:

```sh
RUST_LOG=btpipe=trace cargo run --release -- stream --xpc --takeover 'Your headset'
```

## Update the Homebrew bottle

1. Update `revision` and `version` in `Formula/btpipe.rb` and push the commit to trigger `.github/workflows/homebrew.yml`.
2. Download the `btpipe-homebrew-bottle` workflow artifact.
3. Copy the bottle archive into `Bottles/` using the `filename` from the generated JSON.
4. Update the `bottle do` block (`root_url`, tag, cellar, rebuild, and `sha256`) in `Formula/btpipe.rb` from the JSON.
5. Commit `Formula/btpipe.rb` and the new bottle in `Bottles/` together and push.
