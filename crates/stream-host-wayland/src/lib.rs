//! Modular Wayland backend implementing `stream_host_core::HostBackend` and `InputSink`:
//! - `native/pw_capture.{h,c}`: PipeWire video + `SPA_META_Cursor` receiver
//! - `native/ei_input.{h,c}`: `libei-1.0` sender input injector (pointer, button, scroll, keyboard, touch)
//! - `native/dbus_mutter.{h,c}`: GNOME Mutter D-Bus negotiator (monitor + on-demand virtual display)
//! - `native/dbus_portal.{h,c}`: universal `xdg-desktop-portal` negotiator + D-Bus Notify* input fallback

use std::path::{Path, PathBuf};
use std::sync::Arc;
use stream_host_core::{
    CaptureHandle, CursorSender, DisplayInfo, FrameMailbox, HostBackend, InputSink, TouchPhase,
    hid_to_evdev,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaylandMode {
    Auto,
    Mutter,
    Portal,
}

impl WaylandMode {
    pub fn name(self) -> &'static str {
        match self {
            Self::Auto => "wayland",
            Self::Mutter => "wayland-mutter",
            Self::Portal => "wayland-portal",
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct WaylandDiagnostics {
    pub compiled_in: bool,
    pub wayland_display_set: bool,
    pub dbus_ok: bool,
    pub mutter_ready: bool,
    pub portal_ready: bool,
}

pub struct WaylandBackend {
    mode: WaylandMode,
    state_dir: PathBuf,
    virtual_display: bool,
}

impl WaylandBackend {
    pub fn new(mode: WaylandMode, state_dir: PathBuf, virtual_display: bool) -> Self {
        Self {
            mode,
            state_dir,
            virtual_display,
        }
    }
}

#[cfg(has_wayland)]
mod imp {
    use super::*;
    use std::ffi::{CStr, CString, c_char, c_int, c_void};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Instant;
    use stream_host_core::cursor::CursorBitmap;
    use stream_host_core::{
        CapturedFrame, CursorFrame, encode_cursor_notification, stable_display_id,
    };

    #[repr(C)]
    struct StreamWlSession {
        _opaque: [u8; 0],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct StreamWlDisplayInfo {
        name: [c_char; 64],
        width: u32,
        height: u32,
        refresh_num: u32,
        refresh_den: u32,
        origin_x: i32,
        origin_y: i32,
        primary: c_int,
    }

    impl Default for StreamWlDisplayInfo {
        fn default() -> Self {
            Self {
                name: [0; 64],
                width: 0,
                height: 0,
                refresh_num: 60,
                refresh_den: 1,
                origin_x: 0,
                origin_y: 0,
                primary: 0,
            }
        }
    }

    #[repr(C)]
    #[derive(Default)]
    struct StreamWlProbeInfo {
        dbus_ok: c_int,
        mutter_ready: c_int,
        portal_ready: c_int,
    }

    type FrameCb = unsafe extern "C" fn(
        userdata: *mut c_void,
        bgra: *const u8,
        width: u32,
        height: u32,
        stride: u32,
        capture_us: u64,
    );

    type CursorCb = unsafe extern "C" fn(
        userdata: *mut c_void,
        src_w: u32,
        src_h: u32,
        x: i32,
        y: i32,
        has_bitmap: c_int,
        bmp_w: u32,
        bmp_h: u32,
        hot_x: i32,
        hot_y: i32,
        bgra: *const u8,
        bgra_len: usize,
    );

    unsafe extern "C" {
        fn stream_wl_is_available(mode: c_int) -> c_int;
        fn stream_wl_probe(out: *mut StreamWlProbeInfo);
        fn stream_wl_query_displays(
            mode: c_int,
            include_virtual: c_int,
            out: *mut StreamWlDisplayInfo,
            max_out: c_int,
            err_buf: *mut c_char,
            err_len: usize,
        ) -> c_int;
        fn stream_wl_session_open(
            mode: c_int,
            connector: *const c_char,
            origin_x: i32,
            origin_y: i32,
            disp_w: u32,
            disp_h: u32,
            token_path: *const c_char,
            ext_cursor: c_int,
            target_fps: u32,
            frame_cb: Option<FrameCb>,
            cursor_cb: Option<CursorCb>,
            userdata: *mut c_void,
            err_buf: *mut c_char,
            err_len: usize,
        ) -> *mut StreamWlSession;
        fn stream_wl_input_pointer_abs(sess: *mut StreamWlSession, norm_x: u16, norm_y: u16);
        fn stream_wl_input_button(
            sess: *mut StreamWlSession,
            norm_x: u16,
            norm_y: u16,
            proto_btn: u8,
            pressed: c_int,
        );
        fn stream_wl_input_scroll(
            sess: *mut StreamWlSession,
            has_pos: c_int,
            norm_x: u16,
            norm_y: u16,
            v120: i16,
            h120: i16,
        );
        fn stream_wl_input_key(sess: *mut StreamWlSession, evdev_code: u32, pressed: c_int);
        fn stream_wl_input_touch(
            sess: *mut StreamWlSession,
            contact_id: u32,
            phase: c_int,
            norm_x: u16,
            norm_y: u16,
        );
        fn stream_wl_input_release_all(sess: *mut StreamWlSession);
        fn stream_wl_session_close(sess: *mut StreamWlSession);
    }

    fn mode_to_c(mode: WaylandMode) -> c_int {
        match mode {
            WaylandMode::Auto => 0,
            WaylandMode::Mutter => 1,
            WaylandMode::Portal => 2,
        }
    }

    fn c_buf_to_string(buf: &[c_char]) -> String {
        let bytes: Vec<u8> = buf
            .iter()
            .take_while(|&&c| c != 0)
            .map(|&c| c as u8)
            .collect();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    struct CallbackContext {
        mailbox: Arc<FrameMailbox>,
        cursor_tx: Option<CursorSender>,
        wire_id: u32,
        min_frame_interval_us: u64,
        last_frame_us: AtomicU64,
        epoch: Instant,
    }

    unsafe extern "C" fn on_frame(
        userdata: *mut c_void,
        bgra: *const u8,
        width: u32,
        height: u32,
        stride: u32,
        capture_us: u64,
    ) {
        if userdata.is_null() || bgra.is_null() || width == 0 || height == 0 {
            return;
        }
        let ctx = unsafe { &*(userdata as *const CallbackContext) };
        if ctx.min_frame_interval_us > 0 {
            let now_us = ctx.epoch.elapsed().as_micros() as u64;
            let prev = ctx.last_frame_us.load(Ordering::Relaxed);
            if prev != 0 && now_us.saturating_sub(prev) < ctx.min_frame_interval_us {
                return;
            }
            ctx.last_frame_us.store(now_us, Ordering::Relaxed);
        }

        let w = width as usize;
        let h = height as usize;
        let tight_stride = w * 4;
        let src_stride = (stride as usize).max(tight_stride);
        let tight_len = tight_stride * h;

        let mut dst = ctx.mailbox.take_recycle_buf(tight_len);
        if src_stride == tight_stride {
            let src = unsafe { std::slice::from_raw_parts(bgra, tight_len) };
            dst.copy_from_slice(src);
        } else {
            let src = unsafe { std::slice::from_raw_parts(bgra, src_stride * h) };
            for y in 0..h {
                let s0 = y * src_stride;
                let d0 = y * tight_stride;
                dst[d0..d0 + tight_stride].copy_from_slice(&src[s0..s0 + tight_stride]);
            }
        }

        ctx.mailbox.publish(CapturedFrame {
            bgra: dst,
            width,
            height,
            stride: tight_stride,
            capture_us,
            captured_at: Instant::now(),
            force_idr: false,
        });
    }

    unsafe extern "C" fn on_cursor(
        userdata: *mut c_void,
        src_w: u32,
        src_h: u32,
        x: i32,
        y: i32,
        has_bitmap: c_int,
        bmp_w: u32,
        bmp_h: u32,
        hot_x: i32,
        hot_y: i32,
        bgra: *const u8,
        bgra_len: usize,
    ) {
        if userdata.is_null() {
            return;
        }
        let ctx = unsafe { &*(userdata as *const CallbackContext) };
        let Some(ref tx) = ctx.cursor_tx else {
            return;
        };

        let hidden = [0u8; 4];
        let bitmap = if has_bitmap != 0 {
            if !bgra.is_null()
                && bmp_w > 0
                && bmp_h > 0
                && bgra_len >= (bmp_w as usize) * (bmp_h as usize) * 4
            {
                let raw = unsafe {
                    std::slice::from_raw_parts(bgra, (bmp_w as usize) * (bmp_h as usize) * 4)
                };
                Some(CursorBitmap {
                    logical_w: (bmp_w as u16).max(1),
                    logical_h: (bmp_h as u16).max(1),
                    hot_x,
                    hot_y,
                    bmp_w: bmp_w as usize,
                    bmp_h: bmp_h as usize,
                    bgra: raw,
                })
            } else {
                Some(CursorBitmap {
                    logical_w: 1,
                    logical_h: 1,
                    hot_x: 0,
                    hot_y: 0,
                    bmp_w: 1,
                    bmp_h: 1,
                    bgra: &hidden,
                })
            }
        } else {
            None
        };

        let frame = encode_cursor_notification(&CursorFrame {
            wire_id: ctx.wire_id,
            src_w,
            src_h,
            x,
            y,
            bitmap,
        });
        tx(frame);
    }

    pub fn is_available(mode: WaylandMode) -> bool {
        unsafe { stream_wl_is_available(mode_to_c(mode)) != 0 }
    }

    pub fn probe_diagnostics() -> WaylandDiagnostics {
        let mut p = StreamWlProbeInfo::default();
        unsafe { stream_wl_probe(&mut p) };
        WaylandDiagnostics {
            compiled_in: true,
            wayland_display_set: std::env::var_os("WAYLAND_DISPLAY").is_some(),
            dbus_ok: p.dbus_ok != 0,
            mutter_ready: p.mutter_ready != 0,
            portal_ready: p.portal_ready != 0,
        }
    }

    pub fn query_displays(
        mode: WaylandMode,
        include_virtual: bool,
        host_id: &[u8; 16],
    ) -> Result<Vec<DisplayInfo>, String> {
        let mut raw = [StreamWlDisplayInfo::default(); 8];
        let mut err = [0 as c_char; 256];
        let n = unsafe {
            stream_wl_query_displays(
                mode_to_c(mode),
                if include_virtual { 1 } else { 0 },
                raw.as_mut_ptr(),
                raw.len() as c_int,
                err.as_mut_ptr(),
                err.len(),
            )
        };
        if n <= 0 {
            return Err(c_buf_to_string(&err));
        }
        let mut out = Vec::with_capacity(n as usize);
        for item in &raw[..n as usize] {
            let name = unsafe { CStr::from_ptr(item.name.as_ptr()) }
                .to_string_lossy()
                .into_owned();
            out.push(DisplayInfo {
                id: stable_display_id(host_id, &name),
                name,
                width: item.width.max(1),
                height: item.height.max(1),
                refresh_num: item.refresh_num.max(1),
                refresh_den: item.refresh_den.max(1),
                origin_x: item.origin_x,
                origin_y: item.origin_y,
                primary: item.primary != 0,
            });
        }
        out.sort_by_key(|d| d.id);
        Ok(out)
    }

    pub struct WaylandSession {
        raw: *mut StreamWlSession,
        cb_ctx: *mut CallbackContext,
    }

    unsafe impl Send for WaylandSession {}
    unsafe impl Sync for WaylandSession {}

    impl WaylandSession {
        #[allow(clippy::too_many_arguments)]
        pub fn open(
            mode: WaylandMode,
            display: &DisplayInfo,
            state_dir: &Path,
            ext_cursor: bool,
            target_fps: u32,
            wire_id: u32,
            mailbox: Arc<FrameMailbox>,
            cursor_tx: Option<CursorSender>,
        ) -> Result<Self, String> {
            let c_conn =
                CString::new(display.name.as_str()).map_err(|_| "invalid connector name")?;
            let token_path = state_dir.join("portal-restore-token");
            let c_tok = CString::new(token_path.to_string_lossy().as_ref())
                .map_err(|_| "invalid token path")?;

            let min_frame_interval_us = if target_fps > 0 && target_fps < 55 {
                (1_000_000u64 / u64::from(target_fps)).saturating_sub(2_500)
            } else {
                0
            };
            let ctx = Box::into_raw(Box::new(CallbackContext {
                mailbox,
                cursor_tx,
                wire_id,
                min_frame_interval_us,
                last_frame_us: AtomicU64::new(0),
                epoch: Instant::now(),
            }));

            let mut err = [0 as c_char; 256];
            let raw = unsafe {
                stream_wl_session_open(
                    mode_to_c(mode),
                    c_conn.as_ptr(),
                    display.origin_x,
                    display.origin_y,
                    display.width,
                    display.height,
                    c_tok.as_ptr(),
                    if ext_cursor { 1 } else { 0 },
                    target_fps,
                    Some(on_frame),
                    if ext_cursor { Some(on_cursor) } else { None },
                    ctx as *mut c_void,
                    err.as_mut_ptr(),
                    err.len(),
                )
            };
            if raw.is_null() {
                unsafe { drop(Box::from_raw(ctx)) };
                return Err(c_buf_to_string(&err));
            }
            Ok(Self { raw, cb_ctx: ctx })
        }
    }

    impl InputSink for WaylandSession {
        fn move_pointer(&self, nx: u16, ny: u16) {
            unsafe { stream_wl_input_pointer_abs(self.raw, nx, ny) };
        }

        fn pointer_button(&self, nx: u16, ny: u16, proto_btn: u8, pressed: bool) {
            unsafe {
                stream_wl_input_button(self.raw, nx, ny, proto_btn, if pressed { 1 } else { 0 })
            };
        }

        fn scroll(&self, at: Option<(u16, u16)>, vertical: i16, horizontal: i16) {
            let (has_pos, nx, ny) = match at {
                Some((x, y)) => (1, x, y),
                None => (0, 0, 0),
            };
            unsafe { stream_wl_input_scroll(self.raw, has_pos, nx, ny, vertical, horizontal) };
        }

        fn key(&self, usage_page: u16, usage: u16, pressed: bool) {
            let Some(evdev) = hid_to_evdev(usage_page, usage) else {
                return;
            };
            unsafe { stream_wl_input_key(self.raw, evdev, if pressed { 1 } else { 0 }) };
        }

        fn touch(&self, contact: u32, phase: TouchPhase, nx: u16, ny: u16) {
            let c_phase = match phase {
                TouchPhase::Down => 0,
                TouchPhase::Move => 1,
                TouchPhase::Up => 2,
                TouchPhase::Cancel => 3,
            };
            unsafe { stream_wl_input_touch(self.raw, contact, c_phase, nx, ny) };
        }

        fn release_all(&self) {
            unsafe { stream_wl_input_release_all(self.raw) };
        }
    }

    impl Drop for WaylandSession {
        fn drop(&mut self) {
            if !self.raw.is_null() {
                unsafe { stream_wl_session_close(self.raw) };
                self.raw = std::ptr::null_mut();
            }
            if !self.cb_ctx.is_null() {
                unsafe { drop(Box::from_raw(self.cb_ctx)) };
                self.cb_ctx = std::ptr::null_mut();
            }
        }
    }
}

#[cfg(not(has_wayland))]
mod imp {
    use super::*;

    pub fn is_available(_mode: WaylandMode) -> bool {
        false
    }

    pub fn probe_diagnostics() -> WaylandDiagnostics {
        WaylandDiagnostics {
            compiled_in: false,
            wayland_display_set: std::env::var_os("WAYLAND_DISPLAY").is_some(),
            dbus_ok: false,
            mutter_ready: false,
            portal_ready: false,
        }
    }

    pub fn query_displays(
        _mode: WaylandMode,
        _include_virtual: bool,
        _host_id: &[u8; 16],
    ) -> Result<Vec<DisplayInfo>, String> {
        Err("Wayland backend not compiled in (install libpipewire-0.3-dev, libei-dev, libdbus-1-dev)".into())
    }

    pub struct WaylandSession;

    impl WaylandSession {
        #[allow(clippy::too_many_arguments)]
        pub fn open(
            _mode: WaylandMode,
            _display: &DisplayInfo,
            _state_dir: &Path,
            _ext_cursor: bool,
            _target_fps: u32,
            _wire_id: u32,
            _mailbox: Arc<FrameMailbox>,
            _cursor_tx: Option<CursorSender>,
        ) -> Result<Self, String> {
            Err("Wayland backend not compiled in (install libpipewire-0.3-dev, libei-dev, libdbus-1-dev)".into())
        }
    }

    impl InputSink for WaylandSession {
        fn move_pointer(&self, _nx: u16, _ny: u16) {}
        fn pointer_button(&self, _nx: u16, _ny: u16, _proto_btn: u8, _pressed: bool) {}
        fn scroll(&self, _at: Option<(u16, u16)>, _vertical: i16, _horizontal: i16) {}
        fn key(&self, _usage_page: u16, _usage: u16, _pressed: bool) {
            let _ = hid_to_evdev(0, 0);
        }
        fn touch(&self, _contact: u32, _phase: TouchPhase, _nx: u16, _ny: u16) {}
        fn release_all(&self) {}
    }
}

pub use imp::{WaylandSession, is_available, probe_diagnostics, query_displays};

struct WaylandGuard {
    mailbox: Arc<FrameMailbox>,
    session: Arc<WaylandSession>,
}

impl Drop for WaylandGuard {
    fn drop(&mut self) {
        self.session.release_all();
        self.mailbox.close();
    }
}

impl HostBackend for WaylandBackend {
    fn name(&self) -> &'static str {
        self.mode.name()
    }

    fn supports_touch(&self) -> bool {
        true
    }

    fn query_displays(&self, host_id: &[u8; 16]) -> Result<Vec<DisplayInfo>, String> {
        query_displays(self.mode, self.virtual_display, host_id)
    }

    fn open_capture(
        &self,
        display: &DisplayInfo,
        wire_id: u32,
        target_fps: u32,
        ext_cursor: bool,
        can_send_input: bool,
        cursor_tx: Option<CursorSender>,
    ) -> Result<CaptureHandle, String> {
        let mailbox = FrameMailbox::new();
        let sess = Arc::new(WaylandSession::open(
            self.mode,
            display,
            &self.state_dir,
            ext_cursor,
            target_fps,
            wire_id,
            mailbox.clone(),
            if ext_cursor { cursor_tx } else { None },
        )?);
        let input: Option<Arc<dyn InputSink>> = if can_send_input {
            Some(sess.clone())
        } else {
            None
        };
        Ok(CaptureHandle {
            mailbox: mailbox.clone(),
            event_driven: true,
            input,
            _guard: Box::new(WaylandGuard {
                mailbox,
                session: sess,
            }),
        })
    }
}
