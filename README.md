# stream-host-linux

General-purpose Linux remote desktop host speaking the [`gegenbild/stream-wire`](https://github.com/gegenbild/stream-wire) v1 QUIC protocol. Interoperates with [`gegenbild/stream-client-macos`](https://github.com/gegenbild/stream-client-macos) and [`gegenbild/stream-client-android`](https://github.com/gegenbild/stream-client-android).

## Scope & Ecosystem Position

Within the `gegenbild` organization:

- **`gegenbild/stream-host-niri`** integrates directly with the `niri` Wayland compositor internals.
- **`gegenbild/stream-host-linux`** (this repository) targets general Linux desktop and headless server environments across **X11** (`MIT-SHM` + `XRandR` + `XTest` + `XFixes`) and **Wayland** (`PipeWire` + `libei` via universal `xdg-desktop-portal` or zero-prompt headless GNOME Mutter D-Bus).

## Workspace Architecture

The repository is structured as a unidirectional Cargo workspace so individual Linux capture, input, encoding, audio, or server layers can be reused independently across different desktop environments and compositors:

```text
stream-host-linux (thin CLI + feature wiring)
 └── sh-server (QUIC v1 + pairing + control RPC + media pacing; backend-agnostic)
      ├── sh-types (zero-C core traits: HostBackend, InputSink, FrameMailbox, HID->evdev, cursor wire)
      ├── sh-encode (in-process libavcodec NVENC / VA-API / x264-x265 + congestion bitrate controller)
      ├── sh-audio (optional: PipeWire/PulseAudio 48 kHz Opus downlink w/ 4+2 RS-FEC + mic uplink)
      ├── sh-backend-x11 (optional: pure-Rust x11rb XRandR + MIT-SHM + XTest + XFixes; zero C headers)
      └── sh-backend-wayland (optional: modular C primitives + Rust HostBackend)
           ├── native/pw_capture.{h,c}    # PipeWire video + SPA_META_Cursor receiver
           ├── native/ei_input.{h,c}      # libei-1.0 sender input injector
           ├── native/dbus_mutter.{h,c}   # Headless GNOME Mutter D-Bus negotiator
           ├── native/dbus_portal.{h,c}   # Universal xdg-desktop-portal negotiator
           └── native/wayland_session.{h,c}
```

### Reusing Crates in Custom Hosts

- Implement `sh_types::HostBackend` and `sh_types::InputSink` for any custom Linux compositor or KMS capture pipeline, then pass `Arc<dyn HostBackend>` directly into `sh_server::run_server`.
- Reuse `sh-encode` standalone for low-latency BGRA-to-H.264/HEVC encoding (adaptive multi-threaded `libswscale` BT.709 NV12 conversion, VA-API, NVENC, and zero-latency software x264/x265) with its transport-agnostic `BitrateController`.
- Reuse `sh-backend-wayland/native/pw_capture.{h,c}` and `ei_input.{h,c}` directly from C or Rust in other Wayland streaming tools.

## Features & Build Matrix

Cargo features on the root crate (default enables all):

| Feature | Default | Dependencies | Use Case |
| --- | --- | --- | --- |
| `x11` | yes | Pure Rust (`x11rb`) | Xorg desktops, virtual Xorg (`dummy` driver), Debian/Ubuntu LTS |
| `wayland` | yes | `libpipewire-0.3-dev`, `libei-dev`, `libdbus-1-dev` (auto-detected via `pkg-config`) | GNOME, KDE Plasma, Hyprland, Sway, headless `gnome-shell --wayland --headless` |
| `audio` | yes | Runtime `libopus` + `pw-record` / `pw-play` (or `parec` / `pacat`) | 48 kHz Opus stereo downlink (4+2 RS-FEC) and mono microphone uplink |

When Wayland C development headers are absent on an X11-only host, the default build automatically compiles without Wayland C bindings rather than failing. You can also opt in explicitly:

```bash
# Full build (X11 + Wayland + audio)
cargo build --release

# Minimal X11-only build (zero Wayland/D-Bus headers)
cargo build --release --no-default-features --features x11,audio

# Wayland-only build
cargo build --release --no-default-features --features wayland,audio
```

### Build Dependencies (Debian / Ubuntu)

```bash
# Encoder headers (always required)
sudo apt-get install -y pkg-config clang libavcodec-dev libavutil-dev libswscale-dev

# Optional: Wayland capture + libei input
sudo apt-get install -y libpipewire-0.3-dev libei-dev libdbus-1-dev

# Optional: runtime audio & terminal QR codes
sudo apt-get install -y libopus0 pipewire-audio qrencode
```

## Protocol & Media Highlights

- **QUIC v1 (`quinn`)**: `sunshine-pair/1` (P-256 single-use invite enrollment) and `sunshine-stream/1` (cold 1-RTT `PROOF_FIRST` and 0-RTT `HELLO_FIRST` admission).
- **Zero-subprocess video pipeline**: In-process `libavcodec` (`NVENC` / `VA-API` / `libx264` / `libx265`) with decoupled sender pacing, RS-FEC (`0..=25%`), and RTT/CWND/loss-driven adaptive bitrate control.
- **Separate cursor stream**: Negotiates `EXT_CURSOR` (`0x0334`) on both X11 (`XFixes`) and Wayland (`SPA_META_Cursor`).
- **Seamless stream replacement**: Supports `PREPARE_REPLACEMENT` / `COMMIT_REPLACEMENT` for live resolution and frame-rate switching without dropping the QUIC connection.

## Usage

### 1. Start the Host

```bash
# Auto-detect display server (Wayland if WAYLAND_DISPLAY is active, else X11 :0)
# and best available encoder (VA-API -> NVENC -> software)
stream-host-linux serve --bind 0.0.0.0:47990 --backend auto --encoder auto

# Explicitly select headless GNOME Mutter + NVENC
stream-host-linux serve --bind 0.0.0.0:47990 --backend mutter --encoder nvenc

# Explicitly select X11 :0 + VA-API
stream-host-linux serve --bind 0.0.0.0:47990 --backend x11 --display :0 --encoder vaapi
```

### 2. Pair a Client

```bash
# Print sunshine://pair/v1/... URI and render a terminal QR code (requires qrencode)
stream-host-linux invite --host 192.168.1.50 --port 47990 --qr

# Manage enrolled clients
stream-host-linux info
stream-host-linux list
stream-host-linux revoke <principal-uuid>
```

Host identity, self-signed TLS credentials, and enrolled client records live under `~/.local/state/stream-host` (override with `--state-dir`).

### 3. Systemd User Units (Including Headless GPU Wayland)

Ready-to-use user units are provided in [`contrib/systemd/`](contrib/systemd/):

- `contrib/systemd/stream-host-linux.service`: runs `stream-host-linux serve` inside the user session.
- `contrib/systemd/headless-gnome-wayland.service`: runs a headless GNOME Wayland virtual monitor (`2560x1600@60`) backed by Mutter without a physical display attached.

On headless NVIDIA systems, ensure `nvidia-drm.modeset=1` is active (for example via `/etc/modprobe.d/`) and your user belongs to the `video` and `render` groups so Mutter renders on the hardware GPU rather than falling back to `llvmpipe`.

## License

MIT. See [`LICENSE`](LICENSE).
