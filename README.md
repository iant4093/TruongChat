<div align="center">

<img src="public/app-icon.png" width="96" alt="TruongChat app icon">

# TruongChat

Private voice, text and screen sharing for small groups, with no server.

[![Download for macOS](https://img.shields.io/badge/Download_for_macOS-0A84FF?style=for-the-badge&logo=apple&logoColor=white)](https://github.com/iant4093/TruongChat/releases/latest/download/TruongChat-macOS.dmg)
[![Download for Windows](https://img.shields.io/badge/Download_for_Windows-0A84FF?style=for-the-badge&logo=windows&logoColor=white)](https://github.com/iant4093/TruongChat/releases/latest/download/TruongChat-Windows-Setup.exe)

[![CI](https://github.com/iant4093/TruongChat/actions/workflows/ci.yml/badge.svg)](https://github.com/iant4093/TruongChat/actions/workflows/ci.yml)
![Platforms](https://img.shields.io/badge/macOS_(Apple_Silicon)_%7C_Windows_x64-555555)

</div>

TruongChat is a desktop app for groups of up to 10 people. Everyone's computer connects directly to the others, so there is no central server, and messages, files and calls are encrypted end to end.

## Screenshots

<table>
  <tr>
    <td width="50%"><img src="docs/screenshots/1-chat.webp" alt="Group chat with two members and a packing list"><p align="center"><sub><b>Chat</b></sub></p></td>
    <td width="50%"><img src="docs/screenshots/2-voice.webp" alt="Voice channel with two people connected"><p align="center"><sub><b>Voice Channels</b></sub></p></td>
  </tr>
  <tr>
    <td width="50%"><img src="docs/screenshots/3-screen-share.webp" alt="Voice channel while a member shares their screen"><p align="center"><sub><b>Screen Sharing</b></sub></p></td>
    <td width="50%"><img src="docs/screenshots/4-share-picker.webp" alt="Choosing a screen or window, quality and sound"><p align="center"><sub><b>Share Picker</b></sub></p></td>
  </tr>
  <tr>
    <td width="50%"><img src="docs/screenshots/5-get-started.webp" alt="Welcome screen to create or join a group"><p align="center"><sub><b>Get Started</b></sub></p></td>
    <td width="50%"><img src="docs/screenshots/6-themes.webp" alt="Appearance settings with ten color themes"><p align="center"><sub><b>Themes</b></sub></p></td>
  </tr>
</table>

## Features

- **No server:** members connect directly over QUIC. Messages sync when people are back online, and the full history is searchable on your own computer.
- **End-to-end encryption:** messages, files, voice and video are encrypted and signed. Removing a member gives the group a new key, so they can't read anything sent afterward.
- **Voice channels:** Opus audio with echo cancellation, noise suppression, push-to-talk and a soundboard.
- **Screen sharing:** share a screen or a window at up to 4K 60 fps, with sound.
- **Groups:** invite links, text and voice channels, pinned messages, replies and file sharing.
- **Signed updates:** the app checks each update against its own key before installing it.

## Install

- **macOS** (Apple Silicon, macOS 14+): open the `.dmg` and drag TruongChat to Applications. The first time, open it from **System Settings › Privacy & Security › Open Anyway** (builds are ad-hoc signed, not notarized).
- **Windows** (x64, Windows 10 1809+ or 11): run the setup `.exe`. If SmartScreen appears, choose **More info › Run anyway**.

## Tech

| Area | Stack |
|---|---|
| Desktop app | Tauri 2 (Rust 1.94), React 19, TypeScript, Vite, Zustand |
| P2P & storage | `iroh` QUIC, `iroh-gossip`, `iroh-blobs`, Loro CRDT, SQLite FTS5, `interprocess` |
| Crypto | Ed25519, X25519, ChaCha20-Poly1305, BLAKE3, Argon2id, OS keyring |
| Media | `opus-pure`, `sonora-aec3`, `sonora-ns`, `nnnoiseless`, `cpal`, `wasapi`, `cidre`, `windows-capture`, WebCodecs |
| Delivery | GitHub Actions, `.dmg` and NSIS installers, signed updater (`latest.json`), `SHA256SUMS` |

## Build and test

Needs Node 22.12+, Rust 1.94+, and the [Tauri prerequisites](https://v2.tauri.app/start/prerequisites/).

```bash
npm install
npm run app:dev        # run with hot reload
npm test               # Vitest
npm run build          # TypeScript check + Vite production bundle
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace
```

CI runs checks, clippy, tests, installer builds, and launch smoke checks on macOS and Windows on every push to `main`. Releases are published by running **CI** on `main` with **publish** enabled; installed apps update automatically from that release.

TruongChat is licensed under the [MIT License](LICENSE).
