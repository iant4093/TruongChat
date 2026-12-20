<div align="center">

<img src="public/app-icon.png" width="96" alt="TruongChat app icon">

# TruongChat

Serverless P2P voice, text, and 4K60 screen sharing for tight-knit groups

[![Download for macOS](https://img.shields.io/badge/Download_for_macOS-0A84FF?style=for-the-badge&logo=apple&logoColor=white)](https://github.com/iant4093/TruongChat/releases/latest/download/TruongChat-macOS.dmg)
[![Download for Windows](https://img.shields.io/badge/Download_for_Windows-0A84FF?style=for-the-badge&logo=windows&logoColor=white)](https://github.com/iant4093/TruongChat/releases/latest/download/TruongChat-Windows-Setup.exe)

[![CI](https://github.com/iant4093/TruongChat/actions/workflows/ci.yml/badge.svg)](https://github.com/iant4093/TruongChat/actions/workflows/ci.yml)
![Platforms](https://img.shields.io/badge/macOS_(Apple_Silicon)_%7C_Windows_x64-555555)

</div>

TruongChat is a desktop chat, voice, and screen-sharing app for small groups of up to 10 people with no central application server. Peers connect directly over QUIC (`iroh`), sync chat history offline-first with Loro CRDTs and SQLite FTS5, and encrypt every message, gossip frame, file blob, and media stream end-to-end.

## Features

- **Serverless P2P groups (10-member cap):** direct QUIC mesh with offline-first CRDT message sync and SQLite FTS5 full-text search (`iroh`, `loro`, `rusqlite`).
- **Defense-in-depth open-internet E2EE:** mutual TLS 1.3 transport auth plus domain-separated ChaCha20-Poly1305 AEAD and Ed25519 signatures across CRDT deltas, gossip envelopes (`TCGE`), encrypted file blobs (`TCEB`), sync RPC access control, and voice/video media.
- **Instant revocation & forward secrecy:** kicking a member rotates the group to a fresh 256-bit epoch key wrapped exclusively for remaining active peers over X25519, immediately locking out revoked nodes.
- **48 kHz Opus voice engine:** real-time lock-free capture/playback pipeline with AEC3 echo cancellation, RNNoise / Sonora noise suppression, studio mode, push-to-talk, and soundboard (`cpal`, `wasapi`, `opus-pure`, `sonora-aec3`, `nnnoiseless`).
- **4K60 screen sharing:** hardware-accelerated capture and MoQ-style prioritized GoP streaming over a `k=2` relay fan-out tree with WebCodecs playback and keyframe-resync backpressure (ScreenCaptureKit/`cidre`, WGC/NVENC).
- **Scaled storage & UI:** incremental CRDT delta journaling with gzip cold-shard archiving, LRU shard caching, virtualized message lists, and burst event coalescing.
- **Signed auto-updates:** signed updates from GitHub Releases verified against the app's bundled public key (`latest.json`, `SHA256SUMS`).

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
