# stream-host-linux

[![CI](https://github.com/gegenbild/stream-host-linux/actions/workflows/ci.yml/badge.svg)](https://github.com/gegenbild/stream-host-linux/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

General-purpose Linux remote desktop host implementing the [`gegenbild/stream-wire`](https://github.com/gegenbild/stream-wire) v1 QUIC protocol. Compatible with [`gegenbild/stream-client-macos`](https://github.com/gegenbild/stream-client-macos) and [`gegenbild/stream-client-android`](https://github.com/gegenbild/stream-client-android).

For native `niri` compositor integration, see [`gegenbild/stream-host-niri`](https://github.com/gegenbild/stream-host-niri).

## Features

- **X11 and Wayland support**: Captures displays and injects input on Xorg (`XRandR`, `MIT-SHM`, `XTest`, `XFixes`) and Wayland (`PipeWire`, `libei`) via universal `xdg-desktop-portal` or headless GNOME Mutter.
- **Hardware and software encoding**: Encodes H.264 and HEVC in-process via `libavcodec` (`NVENC`, `VA-API`, `libx264`, `libx265`) with adaptive bitrate control and forward error correction (`RS-FEC`).
- **Separate cursor channel**: Streams cursor shape and position over the `EXT_CURSOR` extension on both X11 and Wayland.
- **Bidirectional audio**: Streams 48 kHz stereo Opus desktop audio with 4+2 RS-FEC and accepts 48 kHz mono Opus microphone uplink via PipeWire or PulseAudio.
- **QUIC transport and pairing**: Supports P-256 single-use pairing invitations (with optional terminal QR codes), TLS 1.3 0-RTT reconnection, and live resolution/frame-rate switching.

## Requirements

### Build Dependencies (Debian / Ubuntu)

```bash
# Required
sudo apt-get install -y pkg-config clang libavcodec-dev libavutil-dev libswscale-dev

# Optional: Wayland capture and libei input
sudo apt-get install -y libpipewire-0.3-dev libei-dev libdbus-1-dev
```

### Runtime Dependencies (Optional)

```bash
# Desktop audio / microphone uplink and terminal QR codes
sudo apt-get install -y libopus0 pipewire-audio qrencode
```

## Building

```bash
git clone https://github.com/gegenbild/stream-host-linux.git
cd stream-host-linux
cargo build --release
```

The binary is built at `target/release/stream-host-linux`.

### Cargo Features

All features are enabled by default. On X11-only hosts without Wayland development headers, the default build automatically skips Wayland C bindings.

| Feature | Default | Description |
| --- | --- | --- |
| `x11` | Yes | Pure-Rust X11 backend (`x11rb`) |
| `wayland` | Yes | Wayland PipeWire + `libei` backend (`xdg-desktop-portal` & Mutter) |
| `audio` | Yes | PipeWire / PulseAudio Opus audio downlink and microphone uplink |

```bash
# X11-only build
cargo build --release --no-default-features --features x11,audio

# Wayland-only build
cargo build --release --no-default-features --features wayland,audio
```

## Quick Start

### 1. Start the Server

```bash
# Auto-detect display backend (Wayland when WAYLAND_DISPLAY is active, else X11 :0)
# and video encoder (VA-API -> NVENC -> software)
stream-host-linux serve --bind 0.0.0.0:47990
```

Common options for `serve`:

| Flag | Default | Description |
| --- | --- | --- |
| `--bind <ADDR>` | `0.0.0.0:47990` | UDP listen address |
| `--backend <MODE>` | `auto` | `auto`, `x11`, `wayland`, `mutter`, or `portal` |
| `--display <DISPLAY>` | `:0` | X11 `DISPLAY` (used by `--backend x11`) |
| `--encoder <ENC>` | `auto` | `auto`, `vaapi`, `nvenc`, or `software` |
| `--name <NAME>` | system hostname | Host display name shown to clients |
| `--fec <PCT>` | `15` | Initial video RS-FEC parity percentage (`0..=25`) |
| `--no-audio` | `false` | Disable desktop audio and microphone uplink |
| `--no-mode-switch` | `false` | Disable automatic XRandR resolution switching |
| `--state-dir <DIR>` | `~/.local/state/stream-host` | Directory for host identity, TLS keys, and paired clients |

### 2. Pair a Client

```bash
# Print a single-use sunshine://pair/v1/... URI and terminal QR code
stream-host-linux invite --host <HOST_IP_OR_DOMAIN> --port 47990 --qr
```

Scan the QR code or paste the URI into your client. Invitations expire after 300 seconds by default (configurable via `--ttl`, read-only access via `--view-only`).

### 3. Manage Enrolled Clients

```bash
stream-host-linux info
stream-host-linux list
stream-host-linux revoke <PRINCIPAL_UUID>
```

## Running as a systemd User Service

Sample unit files are provided in [`contrib/systemd/`](contrib/systemd/):

```bash
install -Dm755 target/release/stream-host-linux ~/.local/bin/stream-host-linux
install -Dm644 contrib/systemd/stream-host-linux.service ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now stream-host-linux.service
```

For headless servers running a GPU-accelerated virtual GNOME Wayland desktop, see [`docs/headless-wayland.md`](docs/headless-wayland.md).

## Architecture

The project is organized as a Cargo workspace with decoupled crates so display backends, encoding, audio, and protocol layers can be reused independently:

| Crate | Responsibility |
| --- | --- |
| `sh-types` | Core traits (`HostBackend`, `InputSink`), frame mailbox, HID-to-evdev mapping, and cursor wire encoding |
| `sh-encode` | In-process `libavcodec` encoder (`NVENC`, `VA-API`, software) and congestion-aware bitrate controller |
| `sh-audio` | PipeWire / PulseAudio 48 kHz Opus audio downlink (4+2 RS-FEC) and microphone uplink |
| `sh-backend-x11` | Pure-Rust X11 capture, XRandR mode control, XTest input, and XFixes cursor tracking |
| `sh-backend-wayland` | Modular Wayland PipeWire capture, `libei` input, and D-Bus session negotiation (Portal & Mutter) |
| `sh-server` | Backend-agnostic QUIC v1 server, pairing store, control RPCs, and video/audio pipeline |

See [`docs/architecture.md`](docs/architecture.md) for crate boundaries, C module layout, and implementing custom backends.

## License

MIT. See [`LICENSE`](LICENSE).
