//! Pure-Rust XTest input injector implementing `sh_types::InputSink`.

use stream_host_core::{DisplayInfo, InputSink, hid_to_evdev};
use std::collections::HashSet;
use std::sync::Mutex;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT, KEY_PRESS_EVENT, KEY_RELEASE_EVENT,
    MOTION_NOTIFY_EVENT,
};
use x11rb::protocol::xtest::ConnectionExt as XTestExt;
use x11rb::rust_connection::RustConnection;

struct X11InputInner {
    conn: RustConnection,
    root: u32,
    origin_x: i32,
    origin_y: i32,
    width: u32,
    height: u32,
    held_keys: HashSet<u8>,
    held_buttons: HashSet<u8>,
    scroll_accum_v: i32,
    scroll_accum_h: i32,
}

impl X11InputInner {
    fn map_point(&self, nx: u16, ny: u16) -> (i16, i16) {
        let px = self.origin_x
            + ((f64::from(nx) / 65535.0) * f64::from(self.width - 1)).round() as i32;
        let py = self.origin_y
            + ((f64::from(ny) / 65535.0) * f64::from(self.height - 1)).round() as i32;
        (
            px.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
            py.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
        )
    }

    fn tap_button(&self, x_btn: u8) {
        let _ = self
            .conn
            .xtest_fake_input(BUTTON_PRESS_EVENT, x_btn, 0, x11rb::NONE, 0, 0, 0);
        let _ = self
            .conn
            .xtest_fake_input(BUTTON_RELEASE_EVENT, x_btn, 0, x11rb::NONE, 0, 0, 0);
    }

    fn release_all(&mut self) {
        for kc in self.held_keys.drain() {
            let _ = self
                .conn
                .xtest_fake_input(KEY_RELEASE_EVENT, kc, 0, x11rb::NONE, 0, 0, 0);
        }
        for btn in self.held_buttons.drain() {
            let _ = self
                .conn
                .xtest_fake_input(BUTTON_RELEASE_EVENT, btn, 0, x11rb::NONE, 0, 0, 0);
        }
        let _ = self.conn.flush();
    }
}

pub struct X11InputInjector {
    inner: Mutex<X11InputInner>,
}

impl X11InputInjector {
    pub fn connect(display_name: &str, display: &DisplayInfo) -> Result<Self, String> {
        let (conn, screen_num) = RustConnection::connect(Some(display_name))
            .map_err(|e| format!("XTest connect: {e}"))?;
        let root = conn.setup().roots[screen_num].root;
        Ok(Self {
            inner: Mutex::new(X11InputInner {
                conn,
                root,
                origin_x: display.origin_x,
                origin_y: display.origin_y,
                width: display.width.max(1),
                height: display.height.max(1),
                held_keys: HashSet::new(),
                held_buttons: HashSet::new(),
                scroll_accum_v: 0,
                scroll_accum_h: 0,
            }),
        })
    }
}

impl InputSink for X11InputInjector {
    fn move_pointer(&self, nx: u16, ny: u16) {
        let Ok(g) = self.inner.lock() else { return };
        let (px, py) = g.map_point(nx, ny);
        let _ = g
            .conn
            .xtest_fake_input(MOTION_NOTIFY_EVENT, 0, 0, g.root, px, py, 0);
        let _ = g.conn.flush();
    }

    fn pointer_button(&self, nx: u16, ny: u16, proto_button: u8, pressed: bool) {
        let x_btn: u8 = match proto_button {
            1 => 1,
            2 => 2,
            3 => 3,
            4 => 8,
            5 => 9,
            _ => return,
        };
        let Ok(mut g) = self.inner.lock() else { return };
        let (px, py) = g.map_point(nx, ny);
        let _ = g
            .conn
            .xtest_fake_input(MOTION_NOTIFY_EVENT, 0, 0, g.root, px, py, 0);
        if pressed {
            if !g.held_buttons.insert(x_btn) {
                return;
            }
        } else if !g.held_buttons.remove(&x_btn) {
            return;
        }
        let kind = if pressed {
            BUTTON_PRESS_EVENT
        } else {
            BUTTON_RELEASE_EVENT
        };
        let _ = g.conn.xtest_fake_input(kind, x_btn, 0, x11rb::NONE, 0, 0, 0);
        let _ = g.conn.flush();
    }

    fn scroll(&self, at: Option<(u16, u16)>, vertical: i16, horizontal: i16) {
        let Ok(mut g) = self.inner.lock() else { return };
        if let Some((nx, ny)) = at {
            let (px, py) = g.map_point(nx, ny);
            let _ = g
                .conn
                .xtest_fake_input(MOTION_NOTIFY_EVENT, 0, 0, g.root, px, py, 0);
        }
        g.scroll_accum_v += i32::from(vertical);
        g.scroll_accum_h += i32::from(horizontal);

        while g.scroll_accum_v >= 120 {
            g.tap_button(4);
            g.scroll_accum_v -= 120;
        }
        while g.scroll_accum_v <= -120 {
            g.tap_button(5);
            g.scroll_accum_v += 120;
        }
        while g.scroll_accum_h <= -120 {
            g.tap_button(6);
            g.scroll_accum_h += 120;
        }
        while g.scroll_accum_h >= 120 {
            g.tap_button(7);
            g.scroll_accum_h -= 120;
        }
        let _ = g.conn.flush();
    }

    fn key(&self, usage_page: u16, usage: u16, pressed: bool) {
        let Some(evdev) = hid_to_evdev(usage_page, usage) else {
            return;
        };
        let Ok(keycode) = u8::try_from(evdev + 8) else {
            return;
        };
        let Ok(mut g) = self.inner.lock() else { return };
        if pressed {
            if !g.held_keys.insert(keycode) {
                return;
            }
        } else if !g.held_keys.remove(&keycode) {
            return;
        }
        let kind = if pressed {
            KEY_PRESS_EVENT
        } else {
            KEY_RELEASE_EVENT
        };
        let _ = g.conn.xtest_fake_input(kind, keycode, 0, x11rb::NONE, 0, 0, 0);
        let _ = g.conn.flush();
    }

    fn release_all(&self) {
        if let Ok(mut g) = self.inner.lock() {
            g.release_all();
        }
    }
}

impl Drop for X11InputInjector {
    fn drop(&mut self) {
        self.release_all();
    }
}
