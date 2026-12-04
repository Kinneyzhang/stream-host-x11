//! Core types and pluggable backend traits shared across `stream-host-linux` crates.
//! Intentionally free of QUIC, FFmpeg, X11, and Wayland dependencies so any Linux compositor
//! or capture/encoder/input module can be reused independently.

pub mod cursor;
pub mod display;
pub mod hid;
pub mod mailbox;

pub use cursor::{CursorFrame, downsample_bgra, encode_cursor_notification, encode_cursor_payload};
pub use display::{DisplayInfo, displays_equal, stable_display_id};
pub use hid::hid_to_evdev;
pub use mailbox::{CapturedFrame, FrameMailbox};

use std::sync::Arc;
use std::time::Duration;

/// Callback invoked by capture backends to emit framed `KIND_CURSOR_UPDATE (0x0334)` control notifications.
pub type CursorSender = Arc<dyn Fn(Vec<u8>) + Send + Sync>;

/// Transport-agnostic network path metrics consumed by congestion/bitrate controllers.
#[derive(Clone, Copy, Debug, Default)]
pub struct PathMetrics {
    pub rtt: Duration,
    pub min_rtt: Duration,
    pub cwnd: u64,
    pub sent_packets: u64,
    pub lost_packets: u64,
    pub congestion_events: u64,
}

/// Touch lifecycle phase for multi-touch input injection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TouchPhase {
    Down,
    Move,
    Up,
    Cancel,
}

/// Abstract remote input injector (implemented by X11 XTest, Wayland libei/Portal, or custom backends).
pub trait InputSink: Send + Sync {
    fn move_pointer(&self, nx: u16, ny: u16);
    fn pointer_button(&self, nx: u16, ny: u16, proto_button: u8, pressed: bool);
    fn scroll(&self, at: Option<(u16, u16)>, vertical: i16, horizontal: i16);
    fn key(&self, usage_page: u16, usage: u16, pressed: bool);
    fn touch(&self, _contact: u32, _phase: TouchPhase, _nx: u16, _ny: u16) {}
    fn release_all(&self);
}

/// Active desktop capture + input session returned by `HostBackend::open_capture`.
/// Dropping `_guard` tears down the capture thread / compositor session cleanly.
pub struct CaptureHandle {
    pub mailbox: Arc<FrameMailbox>,
    /// `true` for damage/event-driven capture (e.g. Wayland PipeWire), where the encoder loop
    /// replays the latest cached frame for quality settle, keepalives, and static-screen IDR.
    /// `false` for polled capture (e.g. X11 MIT-SHM), which emits settle/keepalive frames itself.
    pub event_driven: bool,
    pub input: Option<Arc<dyn InputSink>>,
    pub _guard: Box<dyn Send + Sync>,
}

/// Pluggable Linux display / capture / input backend.
/// Implement this trait to add a new compositor or capture backend (e.g. KMS, wlroots, Hyprland)
/// while reusing the full QUIC server, pairing, encoder, FEC, and audio stack unchanged.
pub trait HostBackend: Send + Sync {
    fn name(&self) -> &'static str;

    fn supports_touch(&self) -> bool {
        false
    }

    fn query_displays(&self, host_id: &[u8; 16]) -> Result<Vec<DisplayInfo>, String>;

    /// Optionally switch physical/virtual output mode before capture starts (e.g. X11 XRandR).
    /// Returns the previous `(output_name, width, height)` to restore on stream stop/disconnect.
    fn prepare_display_mode(
        &self,
        _display: &DisplayInfo,
        _req_w: u32,
        _req_h: u32,
    ) -> Option<(String, u32, u32)> {
        None
    }

    /// Restore a display mode previously saved by `prepare_display_mode`.
    fn restore_display_mode(&self, _output: &str, _width: u32, _height: u32) {}

    /// Open video capture (feeding a `FrameMailbox`), optional separate cursor notifications,
    /// and optional input injection for one active stream.
    fn open_capture(
        &self,
        display: &DisplayInfo,
        wire_id: u32,
        target_fps: u32,
        ext_cursor: bool,
        can_send_input: bool,
        cursor_tx: Option<CursorSender>,
    ) -> Result<CaptureHandle, String>;
}
