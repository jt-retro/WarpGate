# WarpGate

A lightweight, native Windows desktop app built with **Rust + Tauri v2** that turns your phone into a local Wi-Fi AirDrop, clipboard sync, precision trackpad, live screen viewer, per-app volume mixer, wireless headphones receiver, and Stream Deck for your PC — with zero cloud servers and zero phone app installs required.

![WarpGate Demo](assets/WarpGate.gif)

## Features

- **Native Windows App & System Tray** — No browser tabs, no black CMD window, and a built-in **Server On / Off** switch in the top bar and tray menu.
- **Bi-Directional Wi-Fi AirDrop (`WarpDrop`)** — Drag & drop files anywhere, paste screenshots (`Ctrl+V`), preview photos/videos/audio inline, and sync Explorer changes automatically.
- **Live Synced Clipboard & 1-Tap "Open on PC"** — Copy on PC → appears on phone; send text/links from phone → copies to PC or opens directly in your PC browser.
- **Precision Trackpad & Air Mouse** — Multi-touch laptop gestures (tap, double-tap, tap-and-drag for Paint/windows, 2-finger scroll & right-click, hold-left drag, Drag lock) plus gyroscope Air Mouse.
- **Toggleable Live PC Screen** — Multi-monitor live view with tap, drag, right-click, double-click, keyboard input, and edge-to-edge fullscreen mode.
- **Per-App Windows Volume Mixer** — Control Master Volume and individual app sliders & mute (`Discord`, `Spotify`, `Chrome`, games, etc.) right from your phone.
- **PC Audio → Phone** — Stream your PC's live Windows audio (WASAPI loopback) directly to your phone over Wi-Fi.
- **Customizable Stream Deck** — Add, edit in-place, or delete hotkey, URL, app launch, and system action buttons synced live to your phone.
- **Document Scanner & Wireless Camera** — Snap & auto-enhance documents directly to your PC clipboard, or stream live phone video into the PC Camera tab.
- **Power Controls & Timer** — Lock, Sleep, or Shut down your PC immediately or on a live synced countdown timer.
- **Local-First Security** — Restricted to your physical home LAN subnet (blocks VPN adapters), random 6-character pairing code, 5-attempt brute-force lockout, first-time PC **Allow / Deny** device approval, per-device **Revoke**, and built-in HTTPS with an optional local Root CA certificate.
- **Installable Phone PWA** — Tap **Add to Home Screen** on Android or iPhone for a fullscreen app icon.

## Quick Start (Windows)

1. Download **`WarpGate.exe`** from [Releases](../../releases) (no installer or Python required).
2. Double-click **`WarpGate.exe`** on your Windows 10/11 PC.
3. Point your phone's camera at the QR code on the same Wi-Fi, tap the link, and click **Allow** on your PC.

> **Wi-Fi Firewall Note:** If your phone can't load the page, expand **Network & Security** inside WarpGate and click **Allow Wi-Fi Firewall** once.

## Building From Source

Requirements: Windows 10/11, [Rust](https://rustup.rs/), and Visual Studio C++ Build Tools.

```powershell
cd src-tauri
cargo build --release
```

The standalone portable binary is built at `target/release/warpgate.exe`. To build an optional NSIS installer instead, run `cargo install tauri-cli --version "^2"` followed by `cargo tauri build`.

## License

MIT
