<div align="center">

<br />

<img alt="Quasar" src="assets/logo.png" width="104" height="104" />

<h1>Quasar</h1>

<p>
  A native macOS (Apple Silicon) Boosteroid client written in Rust with Metal rendering.<br />
  Built for lower input lag, steadier frame pacing, and quieter fans.
</p>

<p>
  <img alt="Platform" src="https://img.shields.io/badge/macOS-13%2B%20%28Apple%20Silicon%29-27272a?style=flat&logo=apple&logoColor=white&labelColor=18181b" />
  <img alt="Language" src="https://img.shields.io/badge/Rust-Native-27272a?style=flat&logo=rust&logoColor=white&labelColor=18181b" />
  <img alt="Graphics" src="https://img.shields.io/badge/Rendering-Metal-27272a?style=flat&labelColor=18181b" />
  <img alt="Codecs" src="https://img.shields.io/badge/Codecs-AV1%20%7C%20HEVC%20%7C%20H.264-27272a?style=flat&labelColor=18181b" />
  <a href="https://github.com/nnocte/quasar/releases"><img alt="Release" src="https://img.shields.io/github/v/release/nnocte/quasar?style=flat&label=Release&labelColor=18181b&color=2563eb" /></a>
</p>

<p>
  <sub>
    <a href="#why-quasar">Why Quasar</a> &nbsp;·&nbsp;
    <a href="#preview">Preview</a> &nbsp;·&nbsp;
    <a href="#key-highlights">Highlights</a> &nbsp;·&nbsp;
    <a href="#installation">Install</a> &nbsp;·&nbsp;
    <a href="#pipeline-architecture">Architecture</a> &nbsp;·&nbsp;
    <a href="#default-shortcuts-during-stream">Shortcuts</a> &nbsp;·&nbsp;
    <a href="#build-package--test">Build</a> &nbsp;·&nbsp;
    <a href="#workspace-layout">Workspace</a> &nbsp;·&nbsp;
    <a href="#why-i-built-quasar">Story</a> &nbsp;·&nbsp;
    <a href="#supporting">Support</a>
  </sub>
</p>

<br />

</div>

---

## Why Quasar?

Quasar is a native macOS client for Boosteroid built to make cloud gaming feel as close to local play as possible. Written in Rust directly on top of Apple's VideoToolbox, Metal, and CoreAudio frameworks, it removes the browser engines, cross-platform toolkits, and extra frame queues that add hidden lag and heat in other clients.

Incoming video is hardware-decoded straight to the GPU and presented the instant it's ready, while your mouse, keyboard, and controller inputs take a dedicated low-latency path. Paired with tuned networking and stutter-free audio, the result is sharper responsiveness and a noticeably lighter footprint on your Mac.

| Layer                     | Browser / Electron App | Official Client (Qt 6 + FFmpeg)  | **Quasar**                                             |
| :------------------------ | :--------------------- | :------------------------------- | :----------------------------------------------------- |
| **Video Decode**          | Browser media pipeline | FFmpeg bridge → VideoToolbox     | **Direct VideoToolbox (`IOSurface`, zero-copy)**       |
| **Frame Presentation**    | Browser compositor     | Qt scene graph + `CVDisplayLink` | **Direct-to-Display Metal (VSync off, or `CADisplayLink`)** |
| **Input Transport**       | DOM event loop         | Cross-platform abstraction       | **Dual-lane WebRTC SCTP + `TCP_NODELAY` WebSocket**    |
| **Audio Output**          | Web Audio stack        | Buffered toolkit backend         | **Wait-free CoreAudio (~2.7 ms) + instant RED recovery** |
| **In-Stream UI Overhead** | Full Chromium process  | Active toolkit scene graph       | **Suspended UI + single-pass Metal HUD**               |

---

## Preview

<div align="center">
<table>
  <tr>
    <td align="center" width="50%">
      <img src="assets/screenshot-1.png" alt="Quasar Game Library" width="100%" />
      <br />
      <sub><b>Browse, search, and filter your game library</b></sub>
    </td>
    <td align="center" width="50%">
      <img src="assets/screenshot-2.png" alt="Native AppKit In-Game Session Overlay" width="100%" />
      <br />
      <sub><b>Native in-game overlay for live stream and audio controls</b></sub>
    </td>
  </tr>
  <tr>
    <td align="center" width="50%">
      <img src="assets/screenshot-3.png" alt="Quasar Stream and Input Settings" width="100%" />
      <br />
      <sub><b>Stream, display, color grading, audio, and input settings</b></sub>
    </td>
    <td align="center" width="50%">
      <img src="assets/screenshot-4.png" alt="Regional Server Ping and Jitter Telemetry" width="100%" />
      <br />
      <sub><b>Live ping and jitter telemetry across Boosteroid regions</b></sub>
    </td>
  </tr>
</table>
</div>

---

## Key Highlights

### Zero-Copy Video & Direct-to-Display Metal
Automatically picks the best hardware-accelerated codec on your Mac (**AV1, HEVC, or H.264**) at **60 or 120 FPS** across **16:9** and native Mac **16:10** displays up to **4K**. Includes real-time color grading, an optional tear-free **VSync** mode, and a minimal on-screen performance HUD.

<details>
<summary><b>Technical details</b></summary>

- Zero-jitter-buffer RTP reorder queue and single-buffer H.264 / HEVC / AV1 depacketizers
- Hardware **VideoToolbox** decoding directly into GPU `IOSurface` memory (`NV12` / `P010`)
- Latest-frame-only handoff to a dedicated **Metal** presenter (`CAMetalLayer` Direct-to-Display with VSync off by default, or `CADisplayLink` VSync with automatic phase recovery)
- In-pass glyph-atlas **Metal HUD** rendered inside the same GPU pass with customizable metrics

</details>

### Responsive Input & Native Controls
Clicks, keys, and controller actions are sent immediately with no artificial pacing delay, while fast mouse movement stays crisp without flooding your connection. Supports true hardware mouse lock for 360° aiming, 5-button mice, full Mac-to-Windows key mapping, custom in-game cursors, and **1 kHz gamepad polling with rumble**.

<details>
<summary><b>Technical details</b></summary>

- Zero-allocation input serialization (`FastDeviceOp`)
- **Dual-lane transport**: discrete clicks, keys, and buttons fire immediately over both the `TCP_NODELAY` WebSocket and WebRTC SCTP, while continuous mouse and stick motion coalesces over unordered 0-retransmit SCTP
- Prevents macOS mouse-rate throttling and App Nap during active gameplay
- Off-thread decoding and caching for custom in-game cursors

</details>

### Lowest-Ping Routing, Wi-Fi QoS & AWDL Spike Suppression
Measure live ping and jitter across Boosteroid data centers, pin your preferred servers, and lock out distant regions so you aren't silently routed **+30–80 ms** farther away. Connects straight to the gateway co-located with your game VM, and includes an optional helper that pauses macOS AirDrop/Continuity Wi-Fi scans (`awdl0`) while you play and restores them on exit.

<details>
<summary><b>Technical details</b></summary>

- IPv4-first connections, enlarged UDP socket buffers, and co-located VM gateway pinning with sibling failover
- **DSCP EF** and macOS Wi-Fi WMM voice-queue priority (`AC_VO`) on a real-time WebRTC thread
- Fast NACK + TWCC packet-loss recovery
- Optional zero-polling background daemon (`SMAppService`) using `PF_ROUTE` at **0% CPU**

</details>

### Low-Latency Audio & Live Mic Switching
Clean stereo sound tuned for minimal buffering without crackles during brief Wi-Fi dips, plus mid-game headphone switching, microphone toggles, and mute without interrupting your stream.

<details>
<summary><b>Technical details</b></summary>

- **20 ms Opus** with lossless **RFC 2198 `audio/red`** recovery (bypasses reorder waits immediately whenever redundant blocks cover a lost packet, falling back to Opus FEC / PLC)
- Wait-free SPSC ring buffer inside CoreAudio's real-time `IOProc` (~2.7 ms / 128-frame buffer with adaptive drift sync)
- Persistent audio transceiver so mic toggles and device swaps require zero WebRTC renegotiation

</details>

### Lightweight UI & In-Game Overlay
Sign in via QR code or browser, browse and filter your library, track live server queues when busy, and use **Warm Disconnect** to detach and resume an active session later. Once a game starts, Quasar suspends its library UI completely so CPU, GPU, and thermals stay light—and built-in updates keep the app current from GitHub Releases.

Press <kbd>Ctrl</kbd> + <kbd>Esc</kbd> anytime for a native macOS overlay to adjust bitrate on the fly, toggle or customize the HUD, switch audio and mic devices, enable Idle Protection, remap shortcuts, or disconnect.

---

## Installation

1. Download the latest **`Quasar-*.zip`** from [GitHub Releases](https://github.com/nnocte/quasar/releases).
2. Unzip the archive and drag **`Quasar.app`** into **`/Applications`**.
3. **One-time first launch (clear macOS quarantine):** Open **Terminal** and run:
   ```bash
   xattr -cr /Applications/Quasar.app
   ```
4. Launch **Quasar** from `/Applications` or Spotlight.

> [!NOTE]
> **Why does macOS say Quasar is "damaged" or "cannot be verified"?**
> Quasar is an independent open-source app signed with a local ad-hoc signature rather than a paid Apple Developer ID certificate and notarization. Browsers attach a `com.apple.quarantine` flag to downloaded `.zip` files, which causes Gatekeeper to block first launch:
> - **macOS 15 (Sequoia)+:** Shows *"Quasar.app is damaged and can't be opened"* or *"Apple could not verify 'Quasar.app' is free of malware."*
> - **macOS 13–14:** Shows *"Quasar cannot be opened because the developer cannot be verified."*
>
> Running `xattr -cr /Applications/Quasar.app` simply removes the browser download flag—the app isn't damaged, and you only need to do this once per install.

<details>
<summary><b>Alternative without Terminal (if macOS says "not verified")</b></summary>

1. Double-click **`Quasar.app`** once and dismiss the prompt.
2. Open **System Settings → Privacy & Security**.
3. Scroll down to **Security** and click **Open Anyway** next to Quasar.

*(macOS 15 frequently shows the "damaged" prompt for ad-hoc signed apps, so `xattr -cr` above is the most reliable method.)*

</details>

---

## Pipeline Architecture

```mermaid
flowchart LR
    subgraph Net["Network & QoS (IPv4-first · DSCP EF · WMM AC_VO)"]
        UDP["Tuned UDP Sockets"]
        SCTP["WebRTC SCTP<br/>Unordered · 0-Retransmit"]
        WS["Control WebSocket<br/>TCP_NODELAY"]
    end

    subgraph Video["Zero-Copy Video Path"]
        RTP["RTP Reorder<br/>No Jitter Buffer"]
        DEP["Depacketizer<br/>AV1 / HEVC / H.264"]
        VT["VideoToolbox HW Decode<br/>IOSurface NV12 / P010"]
        SLOT["Latest-Frame Slot"]
        MTL["Single-Pass Metal + HUD<br/>Direct-to-Display"]
    end

    subgraph Audio["Wait-Free Audio Path"]
        ARED["Audio Reorder<br/>Instant RED Bypass"]
        OPUS["Opus 20 ms<br/>RED → FEC → PLC"]
        RING["Wait-Free SPSC Ring"]
        CA["CoreAudio IOProc<br/>~2.7 ms / 128 Frames"]
    end

    subgraph Input["Native Input"]
        HID["Mouse Lock · Mac→Win Keys<br/>1 kHz Gamepad + Rumble"]
    end

    UDP --> RTP --> DEP --> VT --> SLOT --> MTL
    UDP --> ARED --> OPUS --> RING --> CA
    HID -->|"Motion + Discrete"| SCTP
    HID -->|"Discrete"| WS
```

---

## Default Shortcuts During Stream

All shortcuts can be customized in **Settings → Keybinds** or inside the in-game overlay:

| Default Shortcut (macOS) | Action |
| :--- | :--- |
| <kbd>Ctrl</kbd> + <kbd>Esc</kbd> | Open / close native Session Overlay (releases cursor grab) |
| <kbd>Cmd</kbd> + <kbd>F3</kbd> | Toggle in-pass Metal performance HUD |
| <kbd>Cmd</kbd> + <kbd>Shift</kbd> + <kbd>M</kbd> | Mute / unmute microphone |
| <kbd>Cmd</kbd> + <kbd>Shift</kbd> + <kbd>I</kbd> | Toggle Idle Protection |

---

## Build, Package & Test

### Requirements
- **macOS 13+** (Apple Silicon)
- **Rust toolchain** (`rustup`)
- **Xcode Command Line Tools** (`xcode-select --install`)

### Commands

```bash
# Build release binaries and package Quasar.app
./scripts/package.sh

# Build signed Quasar.app + release .zip and .sha256 archive
NO_OPEN=1 RELEASE_ARCHIVE=1 ./scripts/package.sh

# Run directly in release mode
cargo run --release -p quasar

# Run workspace tests and Clippy lints
cargo test --workspace --all-targets
cargo clippy --workspace --all-targets
```

<details>
<summary><b>Diagnostic & smoke-test commands</b></summary>

```bash
# Synthetic presentation smoke test (exercises Metal pipeline without login)
QUASAR_SMOKE_STREAM=1 cargo run --release -p quasar

# Headless live session diagnostic probe for a catalog app ID
QUASAR_LIVE_PROBE=1 QUASAR_LIVE_APP_ID=<app_id> cargo run --release -p quasar
```

</details>

---

## Workspace Layout

| Crate                  | Path                 | Responsibility |
| :--------------------- | :------------------- | :------------- |
| `quasar-protocol`      | `crates/protocol`    | Wire-protocol logic: SDP codec/audio negotiation, input serialization, key/gamepad mapping, cursor decoding, and stream presets. |
| `quasar-media`         | `crates/media`       | RTP reorder & depacketization, VideoToolbox hardware decode, zero-copy Metal renderer (VSync-off & `CADisplayLink` VSync), in-pass HUD, and wait-free CoreAudio I/O. |
| `quasar-api`           | `crates/api`         | Boosteroid REST and WebSocket client: QR/browser sign-in, library, server playgrounds, VM queue tracking, and session launch/resume. |
| `quasar-stream`        | `crates/stream`      | Gateway pinning, QoS-tuned WebRTC transport, RED-aware audio loop, video decode loop, dual-lane input routing, and live stream controls. |
| `quasar`               | `crates/app`         | Native macOS app shell: `egui`/`wgpu` UI, AppKit stream view & overlay, input/gamepad capture, AWDL manager, and GitHub Releases self-updater. |
| `quasar-awdl-helper`   | `crates/awdl-helper` | Zero-polling `SMAppService` LaunchDaemon helper that disables `awdl0` during streaming and restores it on exit. |
| `rtc-turn` *(patched)* | `crates/rtc-turn`    | Vendored `rtc-turn 0.21.2` with a fix for upstream `webrtc#862`. |

---

## Why I Built Quasar

The official app and other open-source alternatives are built on cross-platform stacks, so they never felt quite as responsive on macOS as I wanted. You can't do much about server ping, but client-side input lag and overhead are a big part of the delay you actually can fix. So I built Quasar to push macOS and Metal as far as they can go, and made it open-source so everyone can benefit.

---

## Supporting

Quasar is completely free. Support is totally optional, always appreciated:

[![Buy Me a Coffee](https://img.shields.io/badge/Buy%20Me%20a%20Coffee-18181b?style=flat&logo=buymeacoffee&logoColor=FFDD00&labelColor=18181b)](https://buymeacoffee.com/nocte)

---

## License

Copyright © 2026 Nocte. Licensed under the [GNU General Public License v3.0](LICENSE).

[![License](https://img.shields.io/badge/License-GPL--3.0-27272a?style=flat&labelColor=18181b)](LICENSE)

---

## Disclaimer

> [!NOTE]
> Independent open-source community client, not affiliated with or endorsed by Boosteroid. Requires your own active Boosteroid account.
