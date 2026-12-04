# Architecture & Crate Reuse

`stream-host-linux` is structured as a unidirectional Cargo workspace so individual capture, input, encoding, audio, and protocol layers can be reused across different Linux compositors and streaming tools.

## Dependency Graph

```text
stream-host-linux (CLI binary + feature selection)
 └── sh-server (QUIC v1 server, pairing, control RPC, media pacing)
      ├── sh-types (traits, display descriptors, mailbox, HID->evdev, cursor framing)
      ├── sh-encode (libavcodec NVENC/VA-API/software encoder + bitrate controller)
      ├── sh-audio (optional: PipeWire/PulseAudio Opus audio + mic)
      ├── sh-backend-x11 (optional: pure-Rust x11rb backend)
      └── sh-backend-wayland (optional: PipeWire + libei + Portal/Mutter backend)
```

## Implementing a Custom Backend

`sh-server` has no compile-time dependency on X11 or Wayland. Any display or compositor backend can plug into the full QUIC server, pairing flow, encoder, FEC, and audio pipeline by implementing `sh_types::HostBackend` and `sh_types::InputSink`:

1. Depend on `sh-types` and `sh-server`.
2. Implement `HostBackend::query_displays` and `HostBackend::open_capture`, pushing BGRA frames into a `sh_types::FrameMailbox`.
3. Set `CaptureHandle::event_driven` to `true` for damage-driven sources (such as PipeWire) or `false` for polled sources (such as X11 MIT-SHM).
4. Pass `Arc<dyn HostBackend>` into `sh_server::run_server`.

## Standalone C Modules in `sh-backend-wayland`

Native code under `crates/sh-backend-wayland/native/` is split into orthogonal C modules that can be embedded independently:

| Module | Role |
| --- | --- |
| `pw_capture.{h,c}` | PipeWire video stream receiver and `SPA_META_Cursor` metadata extractor |
| `ei_input.{h,c}` | `libei-1.0` sender client for pointer, button, scroll, and keyboard injection |
| `dbus_common.{h,c}` | Shared D-Bus helpers for session paths and file descriptor handoff |
| `dbus_mutter.{h,c}` | GNOME Mutter `ScreenCast` and `RemoteDesktop` D-Bus session setup |
| `dbus_portal.{h,c}` | Standard `xdg-desktop-portal` `ScreenCast` and `RemoteDesktop` negotiation with restore token persistence |
| `wayland_session.{h,c}` | Session coordinator binding a D-Bus negotiator to `pw_capture` and `ei_input` |
