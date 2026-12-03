# stream-host-x11

Standalone Linux X11 + PipeWire remote desktop host speaking the `0WD0/stream-*` v1 QUIC protocol with Intel/AMD VA-API, NVIDIA NVENC, and CPU x264/x265 video backends. Interoperates with `stream-client-macos` (`StreamClient.app`) and `0WD0/stream-client-android`.

## Architecture

- **Transport & Security**: QUIC v1 + RFC 9221 Datagrams (`quinn` + `rustls` TLS 1.3), ALPN `sunshine-pair/1` and `sunshine-stream/1`, SPKI pinning, ECDSA P-256 Low-S proof verification, single-use `sunshine://pair/v1/...` invitations, and 0-RTT (`HELLO_FIRST`) resumption.
- **Video**: `ffmpeg -f x11grab` supporting `--encoder auto|vaapi|nvenc|software` (`h264_vaapi`/`hevc_vaapi`, `h264_nvenc`/`hevc_nvenc`, `libx264`/`libx265`), Annex-B frame splitting with cached VPS/SPS/PPS on every IDR, `stream-wire` `VideoPacketizer` + Cauchy RS-FEC, automatic XRandR resolution matching (with dynamic `cvt -r` custom modes and restore on disconnect), and seamless display/profile replacement (`PREPARE/COMMIT/CANCEL_REPLACEMENT`).
- **Audio**: 48 kHz stereo capture via `parec` from the default PipeWire/PulseAudio monitor, runtime-loaded `libopus.so.0` (`libloading`, zero compile-time C headers) encoding 4×5 ms LowDelay CBR 96 kbps into 4+2 Cauchy RS-FEC datagrams, plus optional channel-8 mono Opus microphone playback via `pw-cat`.
- **X11 Display, Input & Cursor**: Pure-Rust `x11rb` for XRandR monitor enumeration, XTest USB HID → evdev+8 keyboard / absolute pointer / 5-button / scroll injection with automatic key/button release on disconnect, and XFixes `0x0334` premultiplied BGRA cursor overlay.

## Video Encoding & Pacing

- **Encoder probe order (`--encoder auto|vaapi|nvenc|software`)**: In `auto` mode (default), the host probes backends in order `vaapi -> nvenc -> software` (testing `/dev/dri/renderD128` with `h264_vaapi`, then `/dev/nvidia0` with `h264_nvenc`, before falling back to CPU encoding).
- **Software encoder zero-latency design**: In `software` mode, when the client offers both HEVC and H.264, the host selects H.264 (`libx264` with `sliced-threads=1:rc-lookahead=0:sync-lookahead=0`, `-filter_threads 4`, `-fflags nobuffer`, `-flush_packets 1`) to avoid distro ARM64 `libx265` (`noasm`) CPU saturation and multi-frame buffering. When the client offers only HEVC, the software HEVC fallback configures `libx265` with `frame-threads=1:rc-lookahead=0`.
- **Frame-budgeted WAN burst pacing**: Pacing activates only for keyframes and large frames (`>12` packets) at target bitrates `<= 12 Mbps`. Total per-frame pacing sleep is capped within the frame interval budget (`2/3` of the frame interval for non-keyframes, up to `45 ms` for keyframes) so `ffmpeg` stdout never backs up at 60 fps.

## Usage

```bash
# Build
cargo build --release

# Run host daemon (encoder defaults to auto: vaapi -> nvenc -> software)
stream-host-x11 serve --bind 0.0.0.0:47990 --display :0 --encoder auto

# Generate single-use pairing URI (LAN or public relay port)
stream-host-x11 invite --host host.example.com --port 47990 --ttl 300

# Inspect state / enrolled clients
stream-host-x11 info
stream-host-x11 list
stream-host-x11 revoke <principal-uuid>
```
