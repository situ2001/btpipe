# btpipe

Stream macOS system audio to paired Bluetooth headsets over **LDAC** using your Mac's built-in Bluetooth controller — no USB dongle, and SIP stays enabled.

![macOS 15+ Apple Silicon](https://img.shields.io/badge/macOS-15%2B%20Apple%20Silicon-000000?style=flat-square&logo=apple&logoColor=white)
![SIP enabled](https://img.shields.io/badge/SIP-enabled-22c55e?style=flat-square)
[![macOS build](https://img.shields.io/github/actions/workflow/status/situ2001/btpipe/macos.yml?branch=main&label=build&style=flat-square)](https://github.com/situ2001/btpipe/actions/workflows/macos.yml)
[![License: Apache-2.0](https://img.shields.io/badge/license-Apache--2.0-3b82f6?style=flat-square)](LICENSE)

![btpipe interactive TUI streaming 96 kHz LDAC to WH-1000XM5](assets/tui-demo.svg)

## Highlights

- **Built-in Bluetooth, SIP enabled**: Streams over your Mac's internal Bluetooth controller without a USB dongle, kernel extensions, or modifying system binaries.
- **High-resolution LDAC**: `44.1 / 48 / 88.2 / 96 kHz`, `16-bit` (TPDF dither), `24-bit`, or `Float32` PCM input, `Stereo` or `Dual` channel mode, and adaptive bitrate (ABR) up to `990 kbps` (or fixed `330–990 kbps` presets).
- **Two audio capture paths**: **btpipe Output** Core Audio HAL virtual device (with automatic sample-rate following, automatic output routing, AVDTP delay reporting, and AVRCP hardware volume sync) or **Process Tap** (no administrator access or driver install required).
- **Live TUI & crossfeed**: Real-time `96 kHz` spectrum analyzer (including `>20 kHz` ultrasonic energy), L/R RMS/Peak/Peak-Hold meters with clip detection, live LDAC bitrate and media submit latency charts, and optional **BS2B** headphone crossfeed.

## Install

Requires an Apple Silicon Mac running macOS 15 or later and a paired LDAC-capable headset. Enable LDAC in your headset's companion app if needed.

```sh
brew install situ2001/tap/btpipe
btpipe
```

The Homebrew bottle includes `btpipe` and the **btpipe Output** Core Audio HAL driver.

## Usage

Run `btpipe` to open the TUI.

1. Select a headset with **↑/↓** and press **Enter** to start or stop streaming.
2. If prompted, install or update **btpipe Output** (requires administrator access and briefly restarts Core Audio), or choose **Use Process Tap instead**.
3. Press **Tab** to switch between **Devices**, **Playback** and **More actions**. In **Playback**, use **↑/↓** to select a setting, **←/→** to adjust it and **Enter** to apply.

Grant Bluetooth access if macOS prompts (and System Audio Recording access when using Process Tap). When **Auto output** is off, select **btpipe Output** in System Settings → Sound or in your player.

**Audio stuttering?** Press **?** to lower the bitrate or try **Pause AWDL** (off by default). Pausing AWDL can reduce Wi-Fi interference but may interrupt AirDrop, AirPlay and Sidecar during playback. The helper requires administrator access to install and lets any local user pause AWDL.

## How it works

```text
macOS audio (Core Audio HAL or Process Tap)
  → optional BS2B crossfeed → AOSP libldac encoder + Rust ABR
  → AVDTP signaling & L2CAP media stream (CoreBluetooth Classic SPI)
  → paired LDAC headset
```

**More actions → Takeover** lets btpipe release the headset's existing macOS A2DP connection before streaming.

## Uninstall

1. Stop streaming. If you installed the AWDL helper, choose **More actions → AWDL helper → Uninstall**.
2. If you installed the HAL driver, choose **More actions → HAL driver → Uninstall driver** and authorize the Core Audio restart.
3. Run `brew uninstall btpipe`.

## Development & license

- Building from source, testing, and updating Homebrew bottles: [DEVELOPMENT.md](DEVELOPMENT.md)
- btpipe is licensed under [Apache 2.0](LICENSE).
- Third-party code: uses [AOSP libldac 2.0.2](https://android.googlesource.com/platform/external/libldac/+/eeee1a3f5f8df1282e3a6d297085885fd886737b) under Apache 2.0.
