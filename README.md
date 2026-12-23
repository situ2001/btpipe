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

Run `btpipe` to open the interactive TUI:

1. Select a headset with **↑/↓** and press **Enter** to start or stop streaming.
2. When starting a HAL stream for the first time (or after an upgrade), `btpipe` prompts to install or update the **btpipe Output** driver (requires macOS administrator authorization and briefly restarts Core Audio). To stream without administrator access or the HAL driver, choose **Use Process Tap instead**.
3. Press **Tab** to move between **Devices**, **Playback** settings (**↑/↓** select, **←/→** adjust, **Enter** apply live), and **More actions** (probe LDAC capabilities, play a test tone, change the input, auto-output, rate-follow and takeover settings, manage the HAL driver).

Grant Bluetooth access if macOS prompts (and System Audio Recording access when using Process Tap). When **Auto output** is off, select **btpipe Output** in System Settings → Sound or in your player.

### Optional AWDL suppression

If audio stutters, press **?** to adjust the bitrate or try **Pause AWDL** during playback. Pausing AWDL may help when peer-to-peer Wi-Fi interferes with LDAC. You can also turn it on under **More actions → Pause AWDL** while idle. The first use prompts for administrator access to install a system-wide helper. This setting defaults to off. For a single CLI session, use `btpipe stream --pause-awdl 'Your headset'` or `btpipe test --pause-awdl 'Your headset'` with the helper installed.

During active playback, btpipe brings down `awdl0` and `nan0`, which can interrupt AirDrop, AirPlay and Sidecar. The helper restores the interfaces when playback pauses, stops or crashes.

`launchd` starts the helper on demand. The helper exits 15 seconds after the last client disconnects. Any local user can request suppression while the helper is installed. Manage it under **More actions → AWDL helper**.

## How it works

```text
macOS audio (Core Audio HAL or Process Tap)
  → optional BS2B crossfeed → AOSP libldac encoder + Rust ABR
  → AVDTP signaling & L2CAP media stream (CoreBluetooth Classic SPI)
  → paired LDAC headset
```

`btpipe` captures system PCM audio, encodes it in userspace with AOSP `libldac`, and opens AVDTP signaling and L2CAP media channels directly through macOS Bluetooth APIs (with optional takeover to release the system's existing A2DP connection). Because everything runs in userspace without patching system Bluetooth daemons, System Integrity Protection (SIP) stays enabled.

## Uninstall

1. Stop streaming. If you installed the AWDL helper, choose **More actions → AWDL helper → Uninstall**.
2. If you installed the HAL driver, choose **More actions → HAL driver → Uninstall driver** and authorize the Core Audio restart.
3. Remove `btpipe` with `brew uninstall btpipe`.

## Development & license

- Building from source, testing, and updating Homebrew bottles: [DEVELOPMENT.md](DEVELOPMENT.md)
- btpipe is licensed under [Apache 2.0](LICENSE).
- Third-party code: uses [AOSP libldac 2.0.2](https://android.googlesource.com/platform/external/libldac/+/eeee1a3f5f8df1282e3a6d297085885fd886737b) under Apache 2.0.
