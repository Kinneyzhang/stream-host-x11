//! Pure-Rust X11 backend implementing `stream_host_core::HostBackend`
//! (XRandR display + MIT-SHM capture + XTest input + XFixes cursor).

pub mod capture;
pub mod cursor;
pub mod display;
pub mod input;

pub use input::X11InputInjector;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use stream_host_core::{
    CaptureHandle, CursorSender, DisplayInfo, FrameMailbox, HostBackend, InputSink,
};

#[derive(Clone, Debug, Default)]
pub struct X11Diagnostics {
    pub display_env: String,
    pub connected: bool,
    pub displays: usize,
    pub error: Option<String>,
}

pub fn probe_diagnostics(display_env: &str) -> X11Diagnostics {
    match display::query_displays(display_env, &[0u8; 16]) {
        Ok(list) => X11Diagnostics {
            display_env: display_env.to_owned(),
            connected: true,
            displays: list.len(),
            error: None,
        },
        Err(e) => X11Diagnostics {
            display_env: display_env.to_owned(),
            connected: false,
            displays: 0,
            error: Some(e),
        },
    }
}

pub struct X11Backend {
    display_env: String,
    auto_mode: bool,
}

impl X11Backend {
    pub fn new(display_env: String, auto_mode: bool) -> Self {
        Self {
            display_env,
            auto_mode,
        }
    }
}

struct X11SessionGuard {
    stop: Arc<AtomicBool>,
    mailbox: Arc<FrameMailbox>,
    capture_thread: Option<JoinHandle<()>>,
    cursor_thread: Option<JoinHandle<()>>,
}

impl Drop for X11SessionGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.mailbox.close();
        if let Some(t) = self.capture_thread.take() {
            let _ = t.join();
        }
        if let Some(t) = self.cursor_thread.take() {
            let _ = t.join();
        }
    }
}

impl HostBackend for X11Backend {
    fn name(&self) -> &'static str {
        "x11"
    }

    fn query_displays(&self, host_id: &[u8; 16]) -> Result<Vec<DisplayInfo>, String> {
        display::query_displays(&self.display_env, host_id)
    }

    fn prepare_display_mode(
        &self,
        disp: &DisplayInfo,
        req_w: u32,
        req_h: u32,
    ) -> Option<(String, u32, u32)> {
        if !self.auto_mode || (disp.width == req_w && disp.height == req_h) {
            return None;
        }
        let saved = (disp.name.clone(), disp.width, disp.height);
        if display::set_output_mode(&self.display_env, &disp.name, req_w, req_h) {
            std::thread::sleep(std::time::Duration::from_millis(250));
            Some(saved)
        } else {
            None
        }
    }

    fn restore_display_mode(&self, output: &str, width: u32, height: u32) {
        let _ = display::set_output_mode(&self.display_env, output, width, height);
    }

    fn open_capture(
        &self,
        disp: &DisplayInfo,
        wire_id: u32,
        target_fps: u32,
        ext_cursor: bool,
        can_send_input: bool,
        cursor_tx: Option<CursorSender>,
    ) -> Result<CaptureHandle, String> {
        let mailbox = FrameMailbox::new();
        let stop = Arc::new(AtomicBool::new(false));

        let input: Option<Arc<dyn InputSink>> = if can_send_input {
            match X11InputInjector::connect(&self.display_env, disp) {
                Ok(inj) => Some(Arc::new(inj)),
                Err(e) => {
                    eprintln!("XTest injector unavailable: {e}");
                    None
                }
            }
        } else {
            None
        };

        let cap_env = self.display_env.clone();
        let cap_disp = disp.clone();
        let cap_mb = mailbox.clone();
        let cap_stop = stop.clone();
        let capture_thread = std::thread::Builder::new()
            .name(format!("x11-cap-w{wire_id}"))
            .spawn(move || {
                capture::run_x11_capture_loop(cap_env, cap_disp, target_fps, cap_mb, cap_stop);
            })
            .map_err(|e| format!("spawn x11 capture thread: {e}"))?;

        let cursor_thread = if ext_cursor {
            if let Some(tx) = cursor_tx {
                let cur_env = self.display_env.clone();
                let cur_disp = disp.clone();
                let cur_stop = stop.clone();
                std::thread::Builder::new()
                    .name(format!("x11-cur-w{wire_id}"))
                    .spawn(move || {
                        cursor::run_x11_cursor_loop(cur_env, cur_disp, wire_id, cur_stop, tx);
                    })
                    .ok()
            } else {
                None
            }
        } else {
            None
        };

        Ok(CaptureHandle {
            mailbox: mailbox.clone(),
            event_driven: false,
            input,
            _guard: Box::new(X11SessionGuard {
                stop,
                mailbox,
                capture_thread: Some(capture_thread),
                cursor_thread,
            }),
        })
    }
}
