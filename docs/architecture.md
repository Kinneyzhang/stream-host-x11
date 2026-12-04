# Architecture & Crate Reuse

`stream-host-linux` is structured as a unidirectional Cargo workspace so individual capture, input, encoding, audio, and protocol layers can be reused across different Linux compositors and streaming tools.

## Dependency Graph

```text
stream-host-linux (CLI binary + feature selection + doctor)
 └── stream-host-server (QUIC v1 server, pairing, live revoke, media pacing)
      ├── stream-host-core (traits, display descriptors, mailbox, HID->evdev, cursor framing)
      ├── stream-host-encode (libavcodec VA-API/NVENC/software encoder + bitrate & FEC controllers)
      ├── stream-host-audio (optional: PipeWire/PulseAudio Opus audio, virtual sink, mic uplink)
      ├── stream-host-x11 (optional: pure-Rust x11rb backend)
      └── stream-host-wayland (optional: PipeWire + libei + Portal/Mutter backend)
```

## Implementing a Custom Backend

`stream-host-server` has no compile-time dependency on X11 or Wayland. Any display or compositor backend can plug into the full QUIC server, pairing flow, encoder, dynamic FEC, and audio pipeline by implementing `stream_host_core::HostBackend` and `stream_host_core::InputSink`:

1. Depend on `stream-host-core` and `stream-host-server`.
2. Implement `HostBackend::query_displays` and `HostBackend::open_capture`, pushing BGRA frames into a `stream_host_core::FrameMailbox`.
3. Set `CaptureHandle::event_driven` to `true` for damage-driven sources (such as PipeWire) or `false` for polled sources (such as X11 MIT-SHM).
4. Pass `Arc<dyn HostBackend>` into `stream_host_server::start_server` or `run_server`.

## Standalone C Modules in `stream-host-wayland`

Native code under `crates/stream-host-wayland/native/` is split into orthogonal C modules that can be embedded independently:

| Module | Role |
| --- | --- |
| `pw_capture.{h,c}` | PipeWire video stream receiver and `SPA_META_Cursor` metadata extractor |
| `ei_input.{h,c}` | `libei-1.0` sender client for pointer, button, scroll, keyboard, and multi-touch injection with multi-region matching |
| `dbus_common.{h,c}` | Shared D-Bus helpers for session paths and variant encoding |
| `dbus_mutter.{h,c}` | GNOME Mutter `ScreenCast` and `RemoteDesktop` D-Bus negotiation (`RecordMonitor` and on-demand `RecordVirtual`) |
| `dbus_portal.{h,c}` | Standard `xdg-desktop-portal` negotiation with restore tokens, stream geometry extraction, and D-Bus `Notify*` input fallback |
| `wayland_session.{h,c}` | Session coordinator binding a D-Bus negotiator to `pw_capture`, `ei_input`, and Portal fallback input |
