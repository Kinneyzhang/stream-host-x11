# stream-host-x11

Standalone Linux X11 + Intel VA-API + PipeWire remote desktop host speaking the `0WD0/stream-*` v1 QUIC protocol. Interoperates with `stream-client-macos` (`StreamClient.app`) and `0WD0/stream-client-android`.

## Architecture

- **Transport & Security**: QUIC v1 + RFC 9221 Datagrams (`quinn` + `rustls` TLS 1.3), ALPN `sunshine-pair/1` and `sunshine-stream/1`, SPKI pinning, ECDSA P-256 Low-S proof verification, single-use `sunshine://pair/v1/...` invitations, and 0-RTT (`HELLO_FIRST`) resumption.
- **Video**: Intel VA-API (`h264_vaapi` / `hevc_vaapi`) via `ffmpeg -f x11grab`, Annex-B AUD frame splitting with cached VPS/SPS/PPS on every IDR, `stream-wire` `VideoPacketizer` + Cauchy RS-FEC, and seamless display/profile replacement (`PREPARE/COMMIT/CANCEL_REPLACEMENT`).
- **Audio**: 48 kHz stereo capture via `parec` from the default PipeWire/PulseAudio monitor, runtime-loaded `libopus.so.0` (`libloading`, zero compile-time C headers) encoding 4×5 ms LowDelay CBR 96 kbps into 4+2 Cauchy RS-FEC datagrams, plus optional channel-8 mono Opus microphone playback via `pw-cat`.
- **X11 Display, Input & Cursor**: Pure-Rust `x11rb` for XRandR monitor enumeration, XTest USB HID → evdev+8 keyboard / absolute pointer / 5-button / scroll injection with automatic key/button release on disconnect, and XFixes `0x0334` premultiplied BGRA cursor overlay.

## Usage

```bash
# Build
cargo build --release

# Run host daemon
stream-host-x11 serve --bind 0.0.0.0:47990 --display :0

# Generate single-use pairing URI (LAN or public relay port)
stream-host-x11 invite --host host.example.com --port 47990 --ttl 300

# Inspect state / enrolled clients
stream-host-x11 info
stream-host-x11 list
stream-host-x11 revoke <principal-uuid>
```
