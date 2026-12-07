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

Quasar is a native macOS client for Boosteroid built to make cloud gaming feel as close to local play as possible. Written in Rust and powered directly by Apple's native video and graphics frameworks, it strips away every unnecessary layer between the game server and your screen.  
Most cloud-gaming clients, including Electron wrappers and the official cross-platform app, route your stream through heavy browser engines or multi-stage rendering pipelines that add hidden delay, frame pacing hiccups, and extra CPU load. Quasar takes a direct path: incoming video is hardware-decoded and pushed straight to your Mac's display via Metal the moment it arrives, while your mouse, keyboard, and controller inputs are sent at up to 1000 Hz with zero queueing delay. Paired with tuned networking and stutter-free audio, the result is sharper responsiveness, lower perceived lag, and a noticeably lighter footprint on your Mac.

| Layer                     | Browser / Electron App | Official Client (Qt 6 + FFmpeg)     | **Quasar**                                               |
| :------------------------ | :--------------------- | :---------------------------------- | :------------------------------------------------------- |
| **Video Decode**          | Browser media pipeline | Software / generic FFmpeg bridge    | **Hardware VideoToolbox (`IOSurface` NV12/P010)**        |
| **Frame Presentation**    | Browser compositor     | `CVDisplayLink`-quantized swapchain | **Direct-to-Display `CAMetalLayer` (VSync off default)** |
| **Input Transport**       | DOM event loop         | Cross-platform abstraction          | **1000 Hz zero-alloc SCTP + `TCP_NODELAY` control**      |
| **Audio Output**          | Web Audio stack        | Buffered toolkit backend            | **Wait-free CoreAudio `IOProc` (~2.7 ms / 128 frames)**  |
| **In-Stream UI Overhead** | Full Chromium process  | Active toolkit scene graph          | **Suspended `egui`/`wgpu` + in-pass Metal HUD**          |

---

## Preview

<div align="center">
<table>
  <tr>
    <td align="center" width="50%">
      <img src="assets/screenshot-1.png" alt="Quasar Game Library" width="100%" />
      <br />
      <sub><b>Browse, search, and filter your entire game library with ease</b></sub>
    </td>
    <td align="center" width="50%">
      <img src="assets/screenshot-2.png" alt="Native AppKit In-Game Session Overlay" width="100%" />
      <br />
      <sub><b>In-game menu for adjusting your session on the fly</b></sub>
    </td>
  </tr>
  <tr>
    <td align="center" width="50%">
      <img src="assets/screenshot-3.png" alt="Quasar Stream and Input Settings" width="100%" />
      <br />
      <sub><b>Plenty of settings to customize and tweak your stream</b></sub>
    </td>
    <td align="center" width="50%">
      <img src="assets/screenshot-4.png" alt="Regional Server Ping and Jitter Telemetry" width="100%" />
      <br />
      <sub><b>Detailed server telemetry across regions to pick the best connection</b></sub>
    </td>
  </tr>
</table>
</div>

---

## Key Highlights

### Zero-Copy Video & Direct-to-Display Metal
Automatically picks the best hardware-supported codec on your Mac (**AV1 → HEVC → H.264**), with **60 / 120 FPS** and both **16:9** and native Mac **16:10** presets up to **3840×2400**. Frames appear the instant they finish decoding, with no frame backlog and zero extra subviews over the video surface.

<details>
<summary><b>Technical details</b></summary>

- **0 ms in-order 64-slot RTP reorder queue** (no video jitter buffer) → **single-buffer depacketizers**
- Real-time hardware **VideoToolbox** decoding directly into `IOSurface` (`NV12` / `P010`)
- Latest-frame-only `FrameSlot` handoff to **single-pass Metal** (`CAMetalLayer` Direct-to-Display, VSync off by default)
- Prebaked **glyph-atlas performance/network HUD** rendered inside the exact same GPU shader pass

</details>

### 1000 Hz Zero-Stall Input & Native Controls
Mouse, keyboard, and controller actions are captured and transmitted immediately without queueing behind older packets. Supports true hardware mouse lock for unclipped 360° camera movement, 5-button mice, full Mac-to-Windows key mapping, cached custom in-game cursors, and **1 kHz gamepad polling with rumble**.

<details>
<summary><b>Technical details</b></summary>

- Stack-typed, **zero-allocation** input serialization (`FastDeviceOp`)
- Sent over an **unordered, 0-retransmit WebRTC SCTP data channel** paired with a `TCP_NODELAY` control WebSocket
- **GZIP/Zlib cursor caching** for custom `.cur`/`.ico`/PNG in-game cursors
- `NSActivity` user-interactive priority to prevent macOS App Nap throttling during gameplay

</details>

### Lowest-Ping Routing, Wi-Fi QoS & AWDL Spike Suppression
Measure live ping and jitter across all Boosteroid data centers, lock out distant regions so you never get rerouted **+30–80 ms** away, and connect straight to the gateway co-located with your game VM (with automatic rack-sibling failover). Includes an optional background helper that suppresses macOS `awdl0` (AirDrop/Continuity) radio scans while you play and restores them automatically on exit.

<details>
<summary><b>Technical details</b></summary>

- **IPv4-first** connections with **8 MB UDP receive / 2 MB send buffers**
- **DSCP EF** + macOS Wi-Fi WMM `AC_VO` voice-queue priority on a `UserInteractive` WebRTC thread
- **5 ms NACK + 25 ms TWCC** packet-loss recovery
- Zero-polling **`SMAppService` LaunchDaemon** (`PF_ROUTE`) consuming **0% CPU**

</details>

### Wait-Free CoreAudio & Live Mic Switching
Delivers crisp stereo sound without sluggish packet batching or audio crackles during brief Wi-Fi dips, and lets you hot-swap headphones, toggle your mic, or mute mid-game without interrupting the stream.

<details>
<summary><b>Technical details</b></summary>

- **20 ms ptime Opus** with 3-tier loss recovery: **RFC 2198 `audio/red` redundant blocks → Opus in-band FEC → PLC**
- Wait-free **SPSC ring buffer** inside the real-time CoreAudio `IOProc` (**~2.7 ms / 128-frame buffer**, anti-click ramp, **±250 ppm** clock-drift lock)
- Persistent **`Sendrecv` transceiver** so mic toggles and device swaps require **zero WebRTC renegotiation**

</details>

### Zero-Overhead Native UI & Mid-Game Session Overlay
Sign in via **QR code or browser** (Google, Steam, Apple, or email) with atomic `0600` session storage and **Warm Disconnect** to detach and resume active sessions later. Once a stream starts, Quasar suspends its `egui`/`wgpu` library UI completely so CPU, GPU, and thermals stay ultra-light.

Press <kbd>Ctrl</kbd> + <kbd>Esc</kbd> anytime for a native **AppKit** overlay featuring:
- Live bitrate presets (**Auto**, **Data Saver**, **Balanced**, **Ultra**)
- Toggleable in-pass **Metal HUD** (<kbd>Cmd</kbd> + <kbd>F3</kbd>)
- **Idle Protection** (<kbd>Cmd</kbd> + <kbd>Shift</kbd> + <kbd>I</kbd>)
- Live audio & microphone controls and custom keybinds
- Built-in **GitHub Releases** self-updater

---

## Installation

1. Download the latest **`Quasar.zip`** from [GitHub Releases](https://github.com/nnocte/quasar/releases).
2. Unzip the archive and drag **`Quasar.app`** into your **`/Applications`** folder.
3. **One-time first launch (clear macOS quarantine):** Open **Terminal** and run:
   ```bash
   xattr -cr /Applications/Quasar.app
   ```
4. Launch **Quasar** from `/Applications` or Spotlight as usual.

> [!NOTE]
> **Why does macOS say Quasar is "damaged" or "cannot be verified"?**
> Quasar is an independent open-source app signed with a local ad-hoc signature rather than a paid Apple Developer ID certificate and Apple notarization. When you download an unnotarized `.zip` in a browser, macOS automatically attaches a `com.apple.quarantine` flag that triggers a Gatekeeper block on first launch:
> - **macOS 15 (Sequoia)+:** Shows *"Quasar.app is damaged and can't be opened"* (a misleading macOS prompt for quarantined ad-hoc apps) or *"Apple could not verify 'Quasar.app' is free of malware."*
> - **macOS 13–14:** Shows *"Quasar cannot be opened because the developer cannot be verified."*
>
> Running `xattr -cr /Applications/Quasar.app` simply removes the browser download flag—the app is not actually damaged, and you only need to do this once per install.

<details>
<summary><b>Alternative without Terminal (if macOS says "not verified")</b></summary>

If macOS shows *"cannot be verified"* instead of *"damaged"*:
1. Double-click **`Quasar.app`** once and dismiss the warning.
2. Open **System Settings → Privacy & Security**.
3. Scroll down to the **Security** section and click **Open Anyway** next to Quasar.

*(macOS 15 removed the old Right-Click → Open shortcut and frequently shows the "damaged" prompt for ad-hoc signed apps, so the `xattr -cr` command above is the most reliable method.)*

</details>

---

## Pipeline Architecture

```mermaid
flowchart LR
    subgraph Net["Network & QoS (IPv4-first · DSCP EF · WMM AC_VO)"]
        UDP["Tuned UDP Sockets<br/>8 MB Rx / 2 MB Tx"]
        SCTP["WebRTC SCTP<br/>Unordered · 0-Retransmit"]
        WS["Control WebSocket<br/>TCP_NODELAY"]
    end

    subgraph Video["Zero-Copy Video Path"]
        RTP["64-Slot RTP Reorder<br/>0 ms · No Jitter Buffer"]
        DEP["Single-Buffer Depacketizer<br/>AV1 / HEVC / H.264"]
        VT["VideoToolbox HW Decode<br/>IOSurface NV12 / P010"]
        SLOT["FrameSlot<br/>Latest-Frame-Only"]
        MTL["Single-Pass Metal + HUD<br/>CAMetalLayer Direct-to-Display"]
    end

    subgraph Audio["Wait-Free Audio Path"]
        OPUS["Opus 20 ms<br/>RED → FEC → PLC"]
        RING["LockFree SPSC Ring<br/>±250 ppm Drift Lock"]
        CA["CoreAudio IOProc<br/>~2.7 ms / 128 Frames"]
    end

    subgraph Input["1 kHz Native Input"]
        HID["Mouse Lock · Mac→Win VK<br/>1 kHz Gamepad + Rumble"]
    end

    UDP --> RTP --> DEP --> VT --> SLOT --> MTL
    UDP --> OPUS --> RING --> CA
    HID --> SCTP
    HID --> WS
```

---

## Default Shortcuts During Stream

All four shortcuts are customizable in **Settings → Keybinds** and inside the in-game **Session Overlay**:

| Default Shortcut (macOS) | Action |
| :--- | :--- |
| <kbd>Ctrl</kbd> + <kbd>Esc</kbd> | Open / close native Session Overlay (releases cursor grab) |
| <kbd>Cmd</kbd> + <kbd>F3</kbd> | Toggle in-pass Metal performance/network HUD |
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
# Build release binaries and package Quasar.app bundle (macOS)
./scripts/package.sh

# Build ad-hoc signed Quasar.app + GitHub Release .zip and .sha256 archive
NO_OPEN=1 RELEASE_ARCHIVE=1 ./scripts/package.sh

# Run directly in release mode
cargo run --release -p quasar

# Synthetic presentation smoke test (exercises FrameSlot -> MetalRenderer -> CAMetalLayer without login)
QUASAR_SMOKE_STREAM=1 cargo run --release -p quasar

# Headless live session diagnostic probe for a specific catalog app ID
QUASAR_LIVE_PROBE=1 QUASAR_LIVE_APP_ID=<app_id> cargo run --release -p quasar

# Run all workspace unit tests and Clippy lints
cargo test --workspace --all-targets
cargo clippy --workspace --all-targets -- -D warnings
```

---

## Workspace Layout

| Crate                  | Path                 | Responsibility                                                                                                                                                                                                                                                                                                          |
| :--------------------- | :------------------- | :---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `quasar-protocol`      | `crates/protocol`    | Pure wire-protocol logic: launch token/query extraction, `v_7.4.50` SDP codec/TWCC/Opus-RED/HEVC filtering, `FastDeviceOp` input serialization, macOS → Windows VK map, gamepad diffing, GZIP/Zlib/Deflate `.cur`/`.ico`/PNG cursor parser, stream presets.                                                             |
| `quasar-media`         | `crates/media`       | 64-slot RTP reorder queue, single-buffer H.264/HEVC/AV1 depacketizers + ISO `av1C` builder, VideoToolbox FFI & `FrameSlot`, zero-copy `MetalRenderer` with in-pass glyph-atlas HUD, Opus FEC/PLC + wait-free `LockFreeAudioRing` CoreAudio I/O.                                                                         |
| `quasar-api`           | `crates/api`         | Boosteroid REST & IPv4-first `wss://` realtime client: QR / Browser sign-in with automatic expiration, `auth-api v2` token & `Authorization-Data` rotation, profile & active subscription parsing, server playgrounds & region routing, launch & warm-resume orchestration.                                             |
| `quasar-stream`        | `crates/stream`      | Co-located VM gateway pinning + sibling failover + RTT ranking, `LowLatencyRuntime` socket QoS, WebRTC peer connection & dormant `Sendrecv` audio transceiver, RFC 2198 RED audio loop, video decode loop, dual-transport input, live bitrate/audio/mic control, anti-idle pulses.                                      |
| `quasar`               | `crates/app`         | `winit` event loop, 0 Hz idle-settling `egui`/`wgpu` library/servers/account/settings UI, GitHub Releases self-updater (`nnocte/quasar`), native AppKit/`CAMetalLayer` stream view & detached Session Overlay, `NSActivityOptions::UserInteractive`, locked/absolute input capture, 1 kHz `gilrs` thread, AWDL manager. |
| `quasar-awdl-helper`   | `crates/awdl-helper` | Zero-polling `SMAppService` LaunchDaemon helper that toggles `awdl0` over XPC during streaming and restores it automatically on exit.                                                                                                                                                                                   |
| `rtc-turn` *(patched)* | `crates/rtc-turn`    | Vendored `rtc-turn 0.21.2` patched via `[patch.crates-io]` for upstream `webrtc#862`.                                                                                                                                                                                                                                   |

---

## Why I Built Quasar

The official app and other open-source alternatives are built on cross-platform stacks, so they never felt quite as responsive on macOS as I wanted. You can't do much about server ping, but client-side input lag and overhead are a big part of the delay that you actually can fix. So I built Quasar to push macOS and Metal as far as they can go, and made it open-source so everyone can benefit.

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