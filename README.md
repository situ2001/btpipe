# ldac-mac

A Rust CLI that streams macOS system audio over LDAC using the Mac's built-in Bluetooth controller. It sends audio directly to a paired headset and works with SIP enabled.

## Install with Homebrew

The tap uses this repository. Configure Git access to the repository, then run the following on an Apple Silicon Mac with Homebrew.

```sh
brew tap situ2001/ldac-mac https://github.com/situ2001/ldac-mac.git
brew install situ2001/ldac-mac/ldac-mac
ldac-mac
```

The bottle includes the CLI and Core Audio HAL driver. Install a matching bottle to run the CLI without Rust or Xcode Command Line Tools. When you start a HAL stream or open **More actions → HAL driver**, the TUI checks the installed driver against the bundled build and lets you install, update, reload, or uninstall it. To stream without the HAL driver, run `ldac-mac stream --input tap 'Your headset'`.

## Quick start

Requires macOS 14.2 or later, Rust, and Xcode Command Line Tools. Pair an LDAC-capable headset in System Settings and enable LDAC on the headset if needed.

Run `ldac-mac` to open the TUI. Use **↑/↓** to select a headset and **Enter** to start or stop streaming. Press **Tab** to cycle focus through **Playback** settings and **More actions**, then **Enter** to open the menu. Use **↑/↓** and **Enter** to choose an action, **Esc** to return, and **Ctrl+C** to quit. The menu includes LDAC probing, a test tone, input/backend toggles, and HAL setup. HAL installation requires macOS administrator authorization. Keep the driver next to the executable from the ZIP, or build it with `bash scripts/build-hal.sh` in the checkout.

Press **Tab** (or choose **More actions → LDAC settings**) to edit LDAC settings. Use **↑/↓** to select a setting and **←/→** to adjust it; changes apply immediately while idle, or press **Enter** to apply while streaming. Changing the sample rate restarts the media stream and can briefly interrupt audio. Bit depth sets the PCM format at the encoder input; it is not a Bluetooth setting. The HAL still captures at 48 kHz and resamples when you select another rate.

Initialize the submodule and install the Core Audio HAL plug-in for the default input.

```sh
git submodule update --init -- vendor/libldac
bash scripts/build-hal.sh
sudo ditto target/hal/LDACMacOutput.driver /Library/Audio/Plug-Ins/HAL/LDACMacOutput.driver
sudo killall coreaudiod
```

Run `stream` with the paired name or Bluetooth address from `list`.

```sh
cargo run --release -- list
cargo run --release -- stream --xpc --takeover 'Your headset'
```

Select **ldac-mac Output** in Sound settings or in your player when prompted. Grant Bluetooth access if prompted. Press **Ctrl-C** to stop.

`stream` defaults to 48 kHz, Float32 PCM, and adaptive bitrate (ABR). Use `--sample-rate <Hz>`, `--bit-depth <16|24|float32>`, or `--bitrate <kbps>` to change these settings at startup. Use `--input tap` to capture system audio through Process Tap without installing the HAL plug-in. Grant System Audio Recording access if prompted.

The example uses Apple's private Classic Bluetooth XPC backend, which supports headset volume sync through AVRCP Absolute Volume with HAL. `--takeover` can interrupt playback or calls by releasing the headset's system connection. The CLI defaults to public `IOBluetooth` when you omit both flags.

To remove the system driver, stop streaming and choose **More actions → HAL driver → Uninstall driver**, then authorize the Core Audio restart. If you also want to remove the Homebrew package, run `brew uninstall ldac-mac` after uninstalling HAL.

## Test a headset

Play a two-second test tone directly on a paired headset over LDAC.

```sh
cargo run --release -- test --xpc --takeover 'Your headset'
```

## Update the Homebrew bottle

Update the source revision and version in `Formula/ldac-mac.rb`. Push the change to build the `ldac-mac-homebrew-bottle` artifact. Copy the bottle to `Bottles/` using the `filename` from the generated JSON. Update the bottle tag, cellar, rebuild number, and checksum in the formula from the same JSON. Commit the formula and the new bottle together.

## Third-party code

The encoder uses [AOSP libldac 2.0.2](https://android.googlesource.com/platform/external/libldac/+/eeee1a3f5f8df1282e3a6d297085885fd886737b) under Apache 2.0.
