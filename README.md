# stream-host-linux

[![CI](https://github.com/gegenbild/stream-host-linux/actions/workflows/ci.yml/badge.svg)](https://github.com/gegenbild/stream-host-linux/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

General-purpose Linux remote desktop host implementing the [`gegenbild/stream-wire`](https://github.com/gegenbild/stream-wire) v1 QUIC protocol. Compatible with [`gegenbild/stream-client-macos`](https://github.com/gegenbild/stream-client-macos) and [`gegenbild/stream-client-android`](https://github.com/gegenbild/stream-client-android).

For native `niri` compositor integration, see [`gegenbild/stream-host-niri`](https://github.com/gegenbild/stream-host-niri).

## Features

- **X11 and Wayland support**: Captures displays and injects keyboard, pointer, scroll, and multi-touch input across Xorg (`XRandR`, `MIT-SHM`, `XTest`, `XFixes`) and Wayland (`PipeWire`, `libei`, with automatic `xdg-desktop-portal` D-Bus input fallback when `libei` is unavailable, plus GNOME Mutter monitor and on-demand virtual displays).
- **Multi-GPU hardware and software encoding**: Encodes H.264 and HEVC in-process via `libavcodec` (`VA-API` with automatic `/dev/dri/renderD*` discovery and `QVBR -> VBR -> CBR` fallback for Intel & AMD, `NVENC`, and adaptive-thread `libx264`/`libx265`), selecting hardware encoders per negotiated codec with congestion-aware bitrate control and adaptive `RS-FEC`.
- **Separate cursor channel**: Streams cursor shape and position over the `EXT_CURSOR` extension on both X11 and Wayland.
- **Bidirectional audio**: Streams 48 kHz stereo Opus desktop audio with 4+2 RS-FEC via `parec` or `pw-record` (with optional exclusive virtual sink isolation) and accepts 48 kHz mono Opus microphone uplink via `pw-cat` or `pacat`.
- **QUIC transport and security**: Dual-stack IPv4/IPv6 UDP binding, P-256 single-use pairing invitations with terminal QR codes, TLS 1.3 0-RTT reconnection, same-client reconnect takeover, advisory `flock` state locking, and immediate live revocation over `revoke.sock`.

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
| `wayland` | Yes | Wayland PipeWire + `libei` / Portal / Mutter backend |
| `audio` | Yes | PipeWire / PulseAudio Opus audio downlink and microphone uplink |

```bash
# X11-only build
cargo build --release --no-default-features --features x11,audio

# Wayland-only build
cargo build --release --no-default-features --features wayland,audio
```

## Quick Start

### 1. Check Environment Readiness

```bash
stream-host-linux doctor
```

### 2. Start the Server

```bash
# Auto-detect display backend (Wayland when WAYLAND_DISPLAY is active, else X11 :0)
# and best hardware/software encoder per negotiated codec
stream-host-linux serve
```

Common options for `serve`:

| Flag | Default | Description |
| --- | --- | --- |
| `--bind <ADDR>` | `[::]:47990` | Dual-stack UDP listen address (auto-falls back to `0.0.0.0:47990` if IPv6 is disabled) |
| `--backend <MODE>` | `auto` | `auto`, `x11`, `wayland`, `mutter`, or `portal` |
| `--display <DISPLAY>` | `:0` | X11 `DISPLAY` (used by `--backend x11`) |
| `--encoder <ENC>` | `auto` | `auto`, `vaapi`, `nvenc`, or `software` |
| `--render-device <PATH>` | auto | Explicit DRM render node for VA-API (e.g. `/dev/dri/renderD129`) |
| `--name <NAME>` | system hostname | Host display name shown to clients |
| `--fec <MODE>` | `auto:20` | Fixed `0..=25` or loss-adaptive `auto` / `auto:MAX` video RS-FEC |
| `--local-audio` | `false` | Keep host speakers active instead of routing audio to an isolated virtual sink |
| `--audio-sink <NAME>` | default | Explicit PulseAudio / PipeWire sink or monitor source name |
| `--no-audio` | `false` | Disable desktop audio and microphone uplink |
| `--no-microphone` | `false` | Disable microphone uplink only |
| `--no-mode-switch` | `false` | Disable automatic XRandR resolution switching |
| `--virtual-display` | `false` | Expose an on-demand `Mutter-Virtual` monitor in GNOME Mutter mode |
| `--state-dir <DIR>` | `~/.local/state/stream-host` | Directory for host identity, TLS keys, lockfile, and paired clients |

### 3. Pair and Manage Clients

```bash
# Print a single-use sunshine://pair/v1/... URI and terminal QR code
stream-host-linux invite --host <HOST_IP_OR_DOMAIN> --port 47990 --qr

stream-host-linux info
stream-host-linux list
stream-host-linux revoke <PRINCIPAL_UUID>
```

`revoke` updates the credential store and signals the running server over `revoke.sock` to disconnect active sessions immediately.

## Running as a systemd User Service

Sample unit files are provided in [`contrib/systemd/`](contrib/systemd/):

```bash
install -Dm755 target/release/stream-host-linux ~/.local/bin/stream-host-linux
install -Dm644 contrib/systemd/stream-host-linux.service ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now stream-host-linux.service
```

For headless servers running a GPU-accelerated virtual GNOME Wayland desktop, see [`docs/headless-wayland.md`](docs/headless-wayland.md).

## Architecture & Testing

The workspace is organized into decoupled `stream-host-*` crates:

| Crate | Responsibility |
| --- | --- |
| `stream-host-core` | Core traits (`HostBackend`, `InputSink`), frame mailbox, HID-to-evdev mapping, and cursor wire encoding |
| `stream-host-encode` | In-process `libavcodec` encoder (`VA-API`, `NVENC`, software), bitrate controller, and dynamic FEC controller |
| `stream-host-audio` | Cross-distro PipeWire / PulseAudio 48 kHz Opus downlink (4+2 RS-FEC), virtual sink isolation, and microphone uplink |
| `stream-host-x11` | Pure-Rust X11 capture, XRandR mode control, XTest input, and XFixes cursor tracking |
| `stream-host-wayland` | Modular Wayland PipeWire capture, `libei` + Portal D-Bus input, and Mutter/Portal session negotiation |
| `stream-host-server` | Backend-agnostic QUIC v1 server, pairing store, live revocation, and media pipeline |

See [`docs/architecture.md`](docs/architecture.md) for crate boundaries, C module layout, and implementing custom backends.

```bash
# Run unit tests + hardware-free MockBackend end-to-end QUIC/video/input/revoke suite
cargo test --workspace

# Run real X11 backend integration tests under Xvfb
STREAM_TEST_XVFB=1 xvfb-run -a -s "-screen 0 1280x720x24 +extension RANDR +extension XTEST +extension XFIXES" \
  cargo test -p stream-host-x11 --test xvfb_integration
```

## License

MIT. See [`LICENSE`](LICENSE).
