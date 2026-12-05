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

1. In [situ2001/homebrew-tap](https://github.com/situ2001/homebrew-tap), update the source revision, version, and build steps in `Formula/btpipe.rb` on a branch.
2. Run the **Homebrew bottle** workflow in `btpipe` with that tap branch as `tap_ref`.
3. Download `btpipe-homebrew-bottle`. Copy the archive to `Bottles/` using the `filename` in the generated JSON. Update the bottle tag, cellar, rebuild number, and checksum in the formula from the same JSON.
4. Commit the formula and bottle together in `homebrew-tap`. Its workflow checks installation on macOS 15 and 26.
