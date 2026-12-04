//! XFixes separate cursor tracker emitting `KIND_CURSOR_UPDATE (0x0334)` notifications.

use stream_host_core::cursor::CursorBitmap;
use stream_host_core::{CursorFrame, CursorSender, DisplayInfo, encode_cursor_notification};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use x11rb::protocol::xfixes::ConnectionExt as XFixesExt;
use x11rb::rust_connection::RustConnection;

pub struct X11CursorTracker {
    conn: RustConnection,
    origin_x: i32,
    origin_y: i32,
    src_w: u32,
    src_h: u32,
    last_pos: Option<(i32, i32)>,
    last_serial: u32,
}

impl X11CursorTracker {
    pub fn connect(display_name: &str, display: &DisplayInfo) -> Result<Self, String> {
        let (conn, _screen_num) = RustConnection::connect(Some(display_name))
            .map_err(|e| format!("XFixes connect: {e}"))?;
        let _ = conn.xfixes_query_version(4, 0);
        Ok(Self {
            conn,
            origin_x: display.origin_x,
            origin_y: display.origin_y,
            src_w: display.width.max(1),
            src_h: display.height.max(1),
            last_pos: None,
            last_serial: 0,
        })
    }

    pub fn poll_notification(&mut self, wire_id: u32) -> Option<Vec<u8>> {
        let img = self.conn.xfixes_get_cursor_image().ok()?.reply().ok()?;
        let x = i32::from(img.x) - self.origin_x;
        let y = i32::from(img.y) - self.origin_y;
        let pos_changed = self.last_pos != Some((x, y));
        let shape_changed = img.cursor_serial != self.last_serial;
        if !pos_changed && !shape_changed {
            return None;
        }
        self.last_pos = Some((x, y));

        let mut raw_bgra = Vec::new();
        let bitmap = if shape_changed {
            self.last_serial = img.cursor_serial;
            let w = usize::from(img.width);
            let h = usize::from(img.height);
            if img.cursor_image.len() == w * h && w > 0 && h > 0 {
                raw_bgra.reserve(w * h * 4);
                for px in &img.cursor_image {
                    raw_bgra.extend_from_slice(&px.to_le_bytes());
                }
                Some(CursorBitmap {
                    logical_w: img.width.max(1),
                    logical_h: img.height.max(1),
                    hot_x: i32::from(img.xhot),
                    hot_y: i32::from(img.yhot),
                    bmp_w: w,
                    bmp_h: h,
                    bgra: &raw_bgra,
                })
            } else {
                raw_bgra.extend_from_slice(&[0u8; 4]);
                Some(CursorBitmap {
                    logical_w: 1,
                    logical_h: 1,
                    hot_x: 0,
                    hot_y: 0,
                    bmp_w: 1,
                    bmp_h: 1,
                    bgra: &raw_bgra,
                })
            }
        } else {
            None
        };

        Some(encode_cursor_notification(&CursorFrame {
            wire_id,
            src_w: self.src_w,
            src_h: self.src_h,
            x,
            y,
            bitmap,
        }))
    }
}

pub fn run_x11_cursor_loop(
    display_env: String,
    display: DisplayInfo,
    wire_id: u32,
    stop: Arc<AtomicBool>,
    cursor_tx: CursorSender,
) {
    let Ok(mut tracker) = X11CursorTracker::connect(&display_env, &display) else {
        return;
    };
    while !stop.load(Ordering::Acquire) {
        if let Some(frame) = tracker.poll_notification(wire_id) {
            cursor_tx(frame);
        }
        std::thread::sleep(Duration::from_millis(33));
    }
}
