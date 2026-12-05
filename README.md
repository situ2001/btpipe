# btpipe

Stream macOS system audio to paired Bluetooth headsets (currently over LDAC) using the Mac's built-in Bluetooth controller. Works with SIP enabled.

## Install

Requires an Apple Silicon Mac (macOS 15 or later for the Homebrew bottle) and a paired LDAC-capable headset. Enable LDAC in your headset's companion app if needed.

### Homebrew

Configure Git access to [situ2001/homebrew-tap](https://github.com/situ2001/homebrew-tap), then install:

```sh
brew install situ2001/tap/btpipe
btpipe
```

The Homebrew bottle includes `btpipe` and the **btpipe Output** Core Audio HAL driver.

### Cargo

Install Rust and the Xcode Command Line Tools, then run the following commands.

```sh
cargo install --locked btpipe
btpipe
```

Cargo compiles `btpipe` and embeds the Core Audio HAL driver in the executable.

## Usage

Run `btpipe`:

1. Select a headset with **↑/↓** and press **Enter** to start or stop streaming.
2. When starting a HAL stream for the first time (or after an upgrade), `btpipe` prompts to install or update the **btpipe Output** driver (requires macOS administrator authorization and briefly restarts Core Audio). To stream without administrator access or the HAL driver, choose **Use Process Tap instead**.
3. Press **Tab** to move between **Devices**, **Playback** settings (**↑/↓** select, **←/→** adjust, **Enter** apply while streaming), and **More actions** (probe LDAC, play a test tone, toggle input/auto-output/rate-follow/backend, manage HAL).

Grant Bluetooth access if macOS prompts (and System Audio Recording access when using Process Tap). When **Auto output** is off, select **btpipe Output** in System Settings → Sound or in your player.

## Uninstall

1. Stop streaming, open **More actions → HAL driver → Uninstall driver**, and authorize the Core Audio restart.
2. Remove `btpipe` with `brew uninstall btpipe` or `cargo uninstall btpipe`, depending on how you installed it.

## Development & license

- Building from source, testing, and updating Homebrew bottles: [DEVELOPMENT.md](DEVELOPMENT.md)
- btpipe is licensed under [Apache 2.0](LICENSE).
- Third-party code: uses [AOSP libldac 2.0.2](https://android.googlesource.com/platform/external/libldac/+/eeee1a3f5f8df1282e3a6d297085885fd886737b) under Apache 2.0.
