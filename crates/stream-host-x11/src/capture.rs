//! X11 MIT-SHM framebuffer capture with zero-copy static hashing and recycled BGRA buffers.

use stream_host_core::{CapturedFrame, DisplayInfo, FrameMailbox};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
#[cfg(target_os = "linux")]
use x11rb::protocol::shm::ConnectionExt as ShmExt;
#[cfg(target_os = "linux")]
use x11rb::protocol::xproto::{ConnectionExt as XprotoExt, ImageFormat};
use x11rb::rust_connection::RustConnection;

#[cfg(target_os = "linux")]
struct ShmRegion {
    ptr: *mut u8,
    len: usize,
    seg: u32,
}

#[cfg(target_os = "linux")]
unsafe impl Send for ShmRegion {}

#[cfg(target_os = "linux")]
mod sysv_shm {
    use std::ffi::c_void;

    pub const IPC_PRIVATE: i32 = 0;
    pub const IPC_CREAT: i32 = 0o1000;
    pub const IPC_RMID: i32 = 0;

    unsafe extern "C" {
        pub fn shmget(key: i32, size: usize, shmflg: i32) -> i32;
        pub fn shmat(shmid: i32, shmaddr: *const c_void, shmflg: i32) -> *mut c_void;
        pub fn shmdt(shmaddr: *const c_void) -> i32;
        pub fn shmctl(shmid: i32, cmd: i32, buf: *mut c_void) -> i32;
    }
}

#[cfg(target_os = "linux")]
impl ShmRegion {
    fn attach(conn: &RustConnection, byte_len: usize) -> Result<Self, String> {
        let shmid =
            unsafe { sysv_shm::shmget(sysv_shm::IPC_PRIVATE, byte_len, sysv_shm::IPC_CREAT | 0o600) };
        if shmid < 0 {
            return Err("shmget failed".into());
        }
        let ptr = unsafe { sysv_shm::shmat(shmid, std::ptr::null(), 0) };
        if ptr.is_null() || ptr as isize == -1 {
            unsafe { sysv_shm::shmctl(shmid, sysv_shm::IPC_RMID, std::ptr::null_mut()) };
            return Err("shmat failed".into());
        }
        let seg = conn
            .generate_id()
            .map_err(|e| format!("x11 generate_id for shm: {e}"))?;
        let attach_ok = conn
            .shm_attach(seg, shmid as u32, false)
            .map_err(|e| format!("X11 shm_attach send failed: {e}"))
            .and_then(|c| c.check().map_err(|e| format!("X11 shm_attach check failed: {e}")));
        if let Err(e) = attach_ok {
            unsafe {
                sysv_shm::shmdt(ptr);
                sysv_shm::shmctl(shmid, sysv_shm::IPC_RMID, std::ptr::null_mut());
            }
            return Err(e);
        }
        unsafe { sysv_shm::shmctl(shmid, sysv_shm::IPC_RMID, std::ptr::null_mut()) };
        Ok(Self {
            ptr: ptr as *mut u8,
            len: byte_len,
            seg,
        })
    }

    fn as_slice(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }

    fn detach(self, conn: &RustConnection) {
        let _ = conn.shm_detach(self.seg);
        let _ = conn.flush();
        drop(self);
    }
}

#[cfg(target_os = "linux")]
impl Drop for ShmRegion {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe { sysv_shm::shmdt(self.ptr as *const std::ffi::c_void) };
            self.ptr = std::ptr::null_mut();
        }
    }
}

pub fn run_x11_capture_loop(
    display_env: String,
    display: DisplayInfo,
    fps: u32,
    mailbox: Arc<FrameMailbox>,
    stop: Arc<AtomicBool>,
) {
    let (conn, screen_num) = match RustConnection::connect(Some(&display_env)) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("X11 capture connect {display_env} failed: {e}");
            mailbox.close();
            return;
        }
    };
    let root = conn.setup().roots[screen_num].root;
    let width = display.width as u16;
    let height = display.height as u16;
    #[cfg(target_os = "linux")]
    let (origin_x, origin_y) = (display.origin_x as i16, display.origin_y as i16);
    let stride = usize::from(width) * 4;
    let frame_bytes = stride * usize::from(height);

    #[cfg(target_os = "linux")]
    let shm = match conn.shm_query_version().ok().and_then(|c| c.reply().ok()) {
        Some(_) => ShmRegion::attach(&conn, frame_bytes).ok(),
        None => None,
    };

    let frame_interval = Duration::from_nanos(1_000_000_000u64 / u64::from(fps.max(1)));
    let keepalive_interval = Duration::from_millis(500);
    let mut next_tick = Instant::now();
    let mut last_emit = Instant::now() - Duration::from_secs(10);
    let mut settle_frames: u8 = 4;
    let mut last_hash: u64 = 0;

    while !stop.load(Ordering::Acquire) {
        let now = Instant::now();
        if now < next_tick {
            let sleep_for = (next_tick - now).min(Duration::from_millis(4));
            std::thread::sleep(sleep_for);
            continue;
        }
        next_tick += frame_interval;
        if next_tick + frame_interval < now {
            next_tick = now + frame_interval;
        }

        let need_idr = mailbox.has_pending_idr();
        let need_keepalive = last_emit.elapsed() >= keepalive_interval;

        let t0 = Instant::now();
        let captured: Option<Vec<u8>> = {
            #[cfg(target_os = "linux")]
            if let Some(ref region) = shm {
                let got = conn
                    .shm_get_image(
                        root,
                        origin_x,
                        origin_y,
                        width,
                        height,
                        !0u32,
                        ImageFormat::Z_PIXMAP.into(),
                        region.seg,
                        0,
                    )
                    .ok()
                    .and_then(|c| c.reply().ok());
                if got.is_none() {
                    std::thread::sleep(Duration::from_millis(20));
                    continue;
                }
                let src = region.as_slice();
                if src.len() < frame_bytes {
                    continue;
                }
                let h = fast_frame_hash(&src[..frame_bytes]);
                let changed = h != last_hash;
                last_hash = h;

                if changed {
                    settle_frames = 3;
                } else if settle_frames > 0 {
                    settle_frames -= 1;
                } else if !need_idr && !need_keepalive {
                    continue;
                }

                let mut buf = mailbox.take_recycle_buf(frame_bytes);
                buf.copy_from_slice(&src[..frame_bytes]);
                Some(buf)
            } else {
                let Some(data) = conn
                    .get_image(
                        ImageFormat::Z_PIXMAP,
                        root,
                        origin_x,
                        origin_y,
                        width,
                        height,
                        !0u32,
                    )
                    .ok()
                    .and_then(|c| c.reply().ok())
                    .map(|r| r.data)
                else {
                    std::thread::sleep(Duration::from_millis(20));
                    continue;
                };
                if data.len() < frame_bytes {
                    continue;
                }
                let h = fast_frame_hash(&data[..frame_bytes]);
                let changed = h != last_hash;
                last_hash = h;
                if changed {
                    settle_frames = 3;
                } else if settle_frames > 0 {
                    settle_frames -= 1;
                } else if !need_idr && !need_keepalive {
                    continue;
                }
                Some(data)
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = (frame_bytes, root, &mut last_hash, &mut settle_frames, need_keepalive);
                let _ = fast_frame_hash(&[]);
                let _ = mailbox.take_recycle_buf(0);
                None
            }
        };
        let Some(bgra) = captured else {
            std::thread::sleep(Duration::from_millis(20));
            continue;
        };
        let capture_us = t0.elapsed().as_micros() as u64;

        last_emit = Instant::now();
        mailbox.publish(CapturedFrame {
            bgra,
            width: u32::from(width),
            height: u32::from(height),
            stride,
            capture_us,
            captured_at: last_emit,
            force_idr: need_idr,
        });
    }

    #[cfg(target_os = "linux")]
    if let Some(region) = shm {
        region.detach(&conn);
    }
    mailbox.close();
}

fn fast_frame_hash(buf: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    let mut i = 0;
    while i + 8 <= buf.len() {
        let w = u64::from_ne_bytes(buf[i..i + 8].try_into().unwrap());
        h ^= w;
        h = h.wrapping_mul(0x100000001b3);
        i += 64;
    }
    h
}
