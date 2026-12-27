# DualSense BT Audio

[![CI](https://github.com/Ememas07/dualsense-bt-audio/actions/workflows/ci.yml/badge.svg)](https://github.com/Ememas07/dualsense-bt-audio/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

Clone any Windows audio output device (headphones, speakers, default device) to a **Sony DualSense** or **DualSense Edge** controller's built-in **speaker** and **HD voice-coil haptics** over **USB or Bluetooth** — with **zero virtual audio drivers**, **zero admin rights**, and a single self-contained `.exe`.

## Features

- **USB & Bluetooth Auto-Detection:** Automatically uses uncompressed **4-channel 48 kHz WASAPI PCM** over wired USB (with HID `0x02` audio routing) and switches seamlessly to **Opus-over-HID** over Bluetooth (`0x31`/`0x32`/`0x35`).
- **Any Windows Audio Device:** Choose your default output device or pick any active render endpoint via WASAPI loopback (supports 32-bit float & 16-bit PCM, any sample rate).
- **Wireless Speaker Streaming (BT HID `0x35`):** Encodes mono audio with statically linked `libopus 1.5.2` (CELT `RestrictedLowDelay`, 160 kbps hard CBR, 480 samples / 200 bytes) over standard Win32 HID (`WriteFile` through `bthhid.sys`).
- **Audio-to-Haptics (`0x32` / `0x35`):** Real-time stereo low-pass bass extraction (adjustable `60–1000 Hz` crossover & `0–1000%` drive) streamed as 3 kHz 8-bit signed PCM directly to the left/right voice-coil actuators.
- **Speaker Conditioning & Controls:** Software volume (`0–1000%`), DualSense hardware speaker volume (`0–255`) & preamp (`0–7`), optional `200 Hz` high-pass filter, and auto-mute when 3.5 mm headphones are plugged into the controller.
- **Built-in Hardware Tests:** One-click **Test Tone (440 Hz)** and **Test Pulse (65 Hz)** buttons to verify speaker & haptics even without desktop audio playing.
- **Live Status & Telemetry:** Battery level, charging indicator, 3.5 mm jack detect, live VU meters, active report ID (`0x35` / `0x32` / `Standby`), packet rate, pacing jitter, and failure count.
- **Persistent Settings:** Automatically saves preferences to `%APPDATA%\DualSenseBTAudio\config.json` and restores the controller's audio path cleanly on exit.

## How It Works

### Wired USB
Over USB, the DualSense exposes a standard 4-channel 48 kHz USB Audio Class device alongside HID report `0x02`:
- **Ch 1–2:** Built-in speaker (or 3.5 mm jack) — sent uncompressed at full sample rate.
- **Ch 3–4:** Left/right voice-coil HD haptics — sent uncompressed at full sample rate (no 3 kHz downsampling).
- **`0x02`:** Audio routing (`Speaker` vs `Jack`), hardware speaker volume (`0–255`), preamp (`0–7`), and haptics mode flags (no CRC-32).

### Bluetooth (Audio-over-HID)
Over Bluetooth Classic, Sony does not expose A2DP/HFP audio profiles on the DualSense. Instead, audio and haptics are tunneled inside HID output reports protected by a trailing little-endian IEEE 802.3 CRC-32 seeded with `0xA2` (and zero-padded to Windows `HIDP_CAPS.OutputReportByteLength`, typically `547` bytes):

- **`0x31` (78 B body):** Audio routing (`Speaker` vs `Jack`), hardware speaker volume, preamp level, and haptics mode flags.
- **`0x32` (142 B body):** `0x91` sync header + `0x92` haptics payload (`32` stereo `i8` frames = 64 B @ `3 kHz`).
- **`0x35` (334 B body):** `0x91` sync header + optional `0x92` haptics + `0x93` Opus speaker payload (`200 B` CBR frame).

> **Important hardware timing detail:** The DualSense clocks one Bluetooth audio/haptics report every **`512 / 48,000 s` (`10.666667 ms`, `93.75 Hz`)**, playing each 480-sample Opus frame over that `10.667 ms` period (an effective speaker DAC rate of **`45,000 Hz`**). Streaming 48 kHz frames unresampled at 10.00 ms overflows the controller buffer and lowers pitch by `15/16`. This app continuously resamples capture audio from your device's sample rate to `45,000 Hz` via a cubic Catmull-Rom resampler and paces writes with `timeBeginPeriod(1)`.

## Building from Source

Requires Rust (MSVC toolchain on Windows 10/11). `libopus 1.5.2` is vendored and compiled automatically by `build.rs` — **no CMake or external SDK required**.

```powershell
cargo test
cargo build --release
```

The standalone executable is written to:

```text
target\release\dualsense-bt-audio.exe
```

## Notes & Troubleshooting

- **Slight delay (~30–60 ms):** Because audio is captured via WASAPI loopback, resampled, Opus-encoded, and sent over Bluetooth HID, the DualSense speaker slightly trails wired headphones.
- **Controller sharing conflicts:** If another tool or game (e.g., Steam Input, DS4Windows, DSX, or a game with native DualSense BT haptics) is actively writing `0x31`/`0x32` output reports at the same time, uncoordinated writes can overwrite audio flags or stutter. Close or disable competing BT DualSense writers while using this app.
- **Awaking the controller:** Paired-but-sleeping DualSense controllers are probed automatically every 1.5 seconds via feature report `0x05`; press the PS button to wake it up.

## License

- First-party code: [MIT License](LICENSE)
- Vendored `libopus 1.5.2`: BSD-3-Clause (see [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) and `third-party/opus-1.5.2/COPYING`)
