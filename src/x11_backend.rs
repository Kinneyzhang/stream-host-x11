//! Pure-Rust X11 backend using x11rb (zero C dev headers):
//! - XRandR display discovery (real physical monitors, resolution, refresh, origin, primary)
//! - XTest input injection (USB HID 0x07 -> evdev + 8 keycodes, absolute mouse, 5 buttons, scroll)
//! - XFixes separate cursor capture (position + premultiplied BGRA bitmap + hotspot)

use crate::creds::sha256;
use std::collections::HashSet;
use x11rb::connection::Connection;
use x11rb::protocol::randr::ConnectionExt as RandrExt;
use x11rb::protocol::xfixes::ConnectionExt as XFixesExt;
use x11rb::protocol::xproto::{BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT, KEY_PRESS_EVENT, KEY_RELEASE_EVENT, MOTION_NOTIFY_EVENT};
use x11rb::protocol::xtest::ConnectionExt as XTestExt;
use x11rb::rust_connection::RustConnection;

#[derive(Clone, Debug)]
pub struct X11Display {
    pub id: [u8; 16],
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub refresh_num: u32,
    pub refresh_den: u32,
    pub origin_x: i32,
    pub origin_y: i32,
    pub primary: bool,
}

pub fn query_displays(display_name: &str, host_id: &[u8; 16]) -> Result<Vec<X11Display>, String> {
    let (conn, screen_num) =
        RustConnection::connect(Some(display_name)).map_err(|e| format!("X11 connect {display_name}: {e}"))?;
    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;

    let res = conn
        .randr_get_screen_resources(root)
        .map_err(|e| format!("randr_get_screen_resources: {e}"))?
        .reply()
        .map_err(|e| format!("randr_get_screen_resources reply: {e}"))?;

    let primary_output = conn
        .randr_get_output_primary(root)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| r.output)
        .unwrap_or(0);

    let mut displays = Vec::new();
    for &output in &res.outputs {
        let Ok(info_cookie) = conn.randr_get_output_info(output, res.config_timestamp) else {
            continue;
        };
        let Ok(info) = info_cookie.reply() else {
            continue;
        };
        if info.crtc == 0 {
            continue;
        }
        let Ok(crtc_cookie) = conn.randr_get_crtc_info(info.crtc, res.config_timestamp) else {
            continue;
        };
        let Ok(crtc) = crtc_cookie.reply() else {
            continue;
        };
        if crtc.width == 0 || crtc.height == 0 {
            continue;
        }
        let name = String::from_utf8_lossy(&info.name).into_owned();
        let (refresh_num, refresh_den) = res
            .modes
            .iter()
            .find(|m| m.id == crtc.mode)
            .map(|m| {
                let total = u64::from(m.htotal) * u64::from(m.vtotal);
                if total > 0 && m.dot_clock > 0 {
                    let mhz = (u64::from(m.dot_clock) * 1000 / total).clamp(10_000, 240_000) as u32;
                    let g = gcd(mhz, 1000);
                    (mhz / g, 1000 / g)
                } else {
                    (60, 1)
                }
            })
            .unwrap_or((60, 1));

        let mut id_in = Vec::with_capacity(16 + name.len());
        id_in.extend_from_slice(host_id);
        id_in.extend_from_slice(name.as_bytes());
        let id: [u8; 16] = sha256(&id_in)[..16].try_into().unwrap();

        displays.push(X11Display {
            id,
            name,
            width: u32::from(crtc.width),
            height: u32::from(crtc.height),
            refresh_num,
            refresh_den,
            origin_x: i32::from(crtc.x),
            origin_y: i32::from(crtc.y),
            primary: output == primary_output,
        });
    }

    if displays.is_empty() {
        let mut id_in = Vec::from(*host_id);
        id_in.extend_from_slice(b"X11-0");
        let id: [u8; 16] = sha256(&id_in)[..16].try_into().unwrap();
        displays.push(X11Display {
            id,
            name: "X11-0".into(),
            width: u32::from(screen.width_in_pixels),
            height: u32::from(screen.height_in_pixels),
            refresh_num: 60,
            refresh_den: 1,
            origin_x: 0,
            origin_y: 0,
            primary: true,
        });
    }

    displays.sort_by_key(|d| d.id);
    Ok(displays)
}

fn gcd(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        let t = a % b;
        a = b;
        b = t;
    }
    a
}

/// Switches an XRandR output to `width x height`.
/// Tries built-in modes first; if not present (e.g. 16:10 MacBook ratios like 1920x1200 or exact
/// window aspect ratios), dynamically creates and attaches a CVT reduced-blanking modeline.
pub fn set_output_mode(display_env: &str, output_name: &str, width: u32, height: u32) -> bool {
    let mode = format!("{width}x{height}");
    if run_xrandr(display_env, &["--output", output_name, "--mode", &mode]) {
        return true;
    }

    // Generate a CVT reduced-blanking modeline (fallback to standard CVT) and attach it.
    let cvt_out = std::process::Command::new("cvt")
        .args(["-r", &width.to_string(), &height.to_string(), "60"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .or_else(|| {
            std::process::Command::new("cvt")
                .args([&width.to_string(), &height.to_string(), "60"])
                .output()
                .ok()
                .filter(|o| o.status.success())
        });
    let Some(cvt_out) = cvt_out else {
        return false;
    };
    let stdout = String::from_utf8_lossy(&cvt_out.stdout);
    let Some(line) = stdout.lines().find(|l| l.trim_start().starts_with("Modeline")) else {
        return false;
    };
    let tokens: Vec<String> = line
        .split_whitespace()
        .skip(1)
        .map(|t| t.trim_matches('"').to_owned())
        .collect();
    if tokens.len() < 10 {
        return false;
    }
    let custom_name = format!("stream_{width}x{height}");
    let mut newmode_args: Vec<&str> = Vec::with_capacity(tokens.len() + 1);
    newmode_args.push("--newmode");
    newmode_args.push(&custom_name);
    for t in &tokens[1..] {
        newmode_args.push(t.as_str());
    }
    // Ignore error if this custom mode was already registered in Xorg.
    let _ = run_xrandr(display_env, &newmode_args);
    let _ = run_xrandr(display_env, &["--addmode", output_name, &custom_name]);
    run_xrandr(display_env, &["--output", output_name, "--mode", &custom_name])
}

fn run_xrandr(display_env: &str, args: &[&str]) -> bool {
    std::process::Command::new("xrandr")
        .env("DISPLAY", display_env)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Pure-Rust XTest input injector bound to one captured output region.
pub struct X11InputInjector {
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

impl X11InputInjector {
    pub fn connect(display_name: &str, display: &X11Display) -> Result<Self, String> {
        let (conn, screen_num) = RustConnection::connect(Some(display_name))
            .map_err(|e| format!("XTest connect: {e}"))?;
        let root = conn.setup().roots[screen_num].root;
        Ok(Self {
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
        })
    }

    fn map_point(&self, nx: u16, ny: u16) -> (i16, i16) {
        let px = self.origin_x + ((f64::from(nx) / 65535.0) * f64::from(self.width - 1)).round() as i32;
        let py = self.origin_y + ((f64::from(ny) / 65535.0) * f64::from(self.height - 1)).round() as i32;
        (px.clamp(i16::MIN as i32, i16::MAX as i32) as i16, py.clamp(i16::MIN as i32, i16::MAX as i32) as i16)
    }

    pub fn move_pointer(&mut self, nx: u16, ny: u16) {
        let (px, py) = self.map_point(nx, ny);
        let _ = self
            .conn
            .xtest_fake_input(MOTION_NOTIFY_EVENT, 0, 0, self.root, px, py, 0);
        let _ = self.conn.flush();
    }

    pub fn pointer_button(&mut self, nx: u16, ny: u16, proto_button: u8, pressed: bool) {
        let x_btn: u8 = match proto_button {
            1 => 1, // Left
            2 => 2, // Middle
            3 => 3, // Right
            4 => 8, // Side / Back
            5 => 9, // Extra / Forward
            _ => return,
        };
        let (px, py) = self.map_point(nx, ny);
        let _ = self
            .conn
            .xtest_fake_input(MOTION_NOTIFY_EVENT, 0, 0, self.root, px, py, 0);
        if pressed {
            if !self.held_buttons.insert(x_btn) {
                return;
            }
        } else if !self.held_buttons.remove(&x_btn) {
            return;
        }
        let kind = if pressed { BUTTON_PRESS_EVENT } else { BUTTON_RELEASE_EVENT };
        // XTest spec requires root = None (0) for ButtonPress/ButtonRelease; non-zero triggers BadValue!
        let _ = self.conn.xtest_fake_input(kind, x_btn, 0, x11rb::NONE, 0, 0, 0);
        let _ = self.conn.flush();
    }

    pub fn scroll(&mut self, at: Option<(u16, u16)>, vertical: i16, horizontal: i16) {
        if let Some((nx, ny)) = at {
            let (px, py) = self.map_point(nx, ny);
            let _ = self
                .conn
                .xtest_fake_input(MOTION_NOTIFY_EVENT, 0, 0, self.root, px, py, 0);
        }
        self.scroll_accum_v += i32::from(vertical);
        self.scroll_accum_h += i32::from(horizontal);

        // Positive vertical = UP (X11 button 4), negative = DOWN (button 5).
        while self.scroll_accum_v >= 120 {
            self.tap_button(4);
            self.scroll_accum_v -= 120;
        }
        while self.scroll_accum_v <= -120 {
            self.tap_button(5);
            self.scroll_accum_v += 120;
        }
        // Negative horizontal = LEFT (button 6), positive = RIGHT (button 7).
        while self.scroll_accum_h <= -120 {
            self.tap_button(6);
            self.scroll_accum_h += 120;
        }
        while self.scroll_accum_h >= 120 {
            self.tap_button(7);
            self.scroll_accum_h -= 120;
        }
        let _ = self.conn.flush();
    }

    fn tap_button(&self, x_btn: u8) {
        let _ = self
            .conn
            .xtest_fake_input(BUTTON_PRESS_EVENT, x_btn, 0, x11rb::NONE, 0, 0, 0);
        let _ = self
            .conn
            .xtest_fake_input(BUTTON_RELEASE_EVENT, x_btn, 0, x11rb::NONE, 0, 0, 0);
    }

    pub fn key(&mut self, usage_page: u16, usage: u16, pressed: bool) {
        let Some(evdev) = hid_to_evdev(usage_page, usage) else {
            return;
        };
        let Ok(keycode) = u8::try_from(evdev + 8) else {
            return;
        };
        if pressed {
            if !self.held_keys.insert(keycode) {
                return;
            }
        } else if !self.held_keys.remove(&keycode) {
            return;
        }
        let kind = if pressed { KEY_PRESS_EVENT } else { KEY_RELEASE_EVENT };
        let _ = self.conn.xtest_fake_input(kind, keycode, 0, x11rb::NONE, 0, 0, 0);
        let _ = self.conn.flush();
    }

    pub fn release_all(&mut self) {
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

impl Drop for X11InputInjector {
    fn drop(&mut self) {
        self.release_all();
    }
}

/// Exact USB HID Usage Page 0x07 -> Linux evdev code table (matching stream-host/src/eis.rs:477-499).
pub fn hid_to_evdev(page: u16, usage: u16) -> Option<u32> {
    if page != 0x07 {
        return None;
    }
    #[rustfmt::skip]
    const KEYS: [u8; 130] = [
          0,   0,   0,   0,  30,  48,  46,  32,  18,  33,  34,  35,  23,  36,  37,  38,
         50,  49,  24,  25,  16,  19,  31,  20,  22,  47,  17,  45,  21,  44,   2,   3,
          4,   5,   6,   7,   8,   9,  10,  11,  28,   1,  14,  15,  57,  12,  13,  26,
         27,  43,  43,  39,  40,  41,  51,  52,  53,  58,  59,  60,  61,  62,  63,  64,
         65,  66,  67,  68,  87,  88,  99,  70, 119, 110, 102, 104, 111, 107, 109, 106,
        105, 108, 103,  69,  98,  55,  74,  78,  96,  79,  80,  81,  75,  76,  77,  71,
         72,  73,  82,  83,  86, 127, 116, 117, 183, 184, 185, 186, 187, 188, 189, 190,
        191, 192, 193, 194, 134, 138, 130, 132, 128, 129, 131, 137, 133, 135, 136, 113,
        115, 114,
    ];
    let code = match usage {
        0xe0..=0xe7 => [29, 42, 56, 125, 97, 54, 100, 126][(usage - 0xe0) as usize],
        0x85 => 121,
        _ => *KEYS.get(usize::from(usage))?,
    };
    (code != 0).then_some(u32::from(code))
}

/// Polls XFixes for cursor position and premultiplied BGRA shape, emitting protocol 0x0334 payloads.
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
    pub fn connect(display_name: &str, display: &X11Display) -> Result<Self, String> {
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

    pub fn poll_update(&mut self, wire_id: u32) -> Option<Vec<u8>> {
        let img = self.conn.xfixes_get_cursor_image().ok()?.reply().ok()?;
        let x = i32::from(img.x) - self.origin_x;
        let y = i32::from(img.y) - self.origin_y;
        let pos_changed = self.last_pos != Some((x, y));
        let shape_changed = img.cursor_serial != self.last_serial;
        if !pos_changed && !shape_changed {
            return None;
        }
        self.last_pos = Some((x, y));

        let mut payload = Vec::with_capacity(64);
        payload.extend_from_slice(&wire_id.to_be_bytes());
        payload.extend_from_slice(&self.src_w.to_be_bytes());
        payload.extend_from_slice(&self.src_h.to_be_bytes());
        payload.extend_from_slice(&x.to_be_bytes());
        payload.extend_from_slice(&y.to_be_bytes());

        if shape_changed {
            self.last_serial = img.cursor_serial;
            let orig_w = img.width.max(1);
            let orig_h = img.height.max(1);
            let (bw, bh, bgra) = if img.cursor_image.len() == usize::from(img.width) * usize::from(img.height)
                && img.width > 0
                && img.height > 0
            {
                downsample_argb_to_bgra(&img.cursor_image, usize::from(img.width), usize::from(img.height), 96)
            } else {
                (1u16, 1u16, vec![0u8; 4])
            };
            payload.extend_from_slice(&orig_w.to_be_bytes());
            payload.extend_from_slice(&orig_h.to_be_bytes());
            payload.extend_from_slice(&i32::from(img.xhot).to_be_bytes());
            payload.extend_from_slice(&i32::from(img.yhot).to_be_bytes());
            payload.extend_from_slice(&bw.to_be_bytes());
            payload.extend_from_slice(&bh.to_be_bytes());
            payload.extend_from_slice(&bgra);
        }

        Some(payload)
    }
}

fn downsample_argb_to_bgra(src: &[u32], w: usize, h: usize, max_dim: usize) -> (u16, u16, Vec<u8>) {
    let (dw, dh) = if w <= max_dim && h <= max_dim {
        (w, h)
    } else if w >= h {
        (max_dim, ((h * max_dim) / w).max(1))
    } else {
        (((w * max_dim) / h).max(1), max_dim)
    };
    let mut out = Vec::with_capacity(dw * dh * 4);
    for y in 0..dh {
        let sy = (y * h) / dh;
        for x in 0..dw {
            let sx = (x * w) / dw;
            // XFixes pixel is host u32 0xAARRGGBB; to_le_bytes() produces [B, G, R, A] (premultiplied BGRA)!
            out.extend_from_slice(&src[sy * w + sx].to_le_bytes());
        }
    }
    (dw as u16, dh as u16, out)
}
