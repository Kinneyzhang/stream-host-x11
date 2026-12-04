//! Queue-depth-1 drop-old-keep-latest `FrameMailbox` with pre-faulted buffer recycling.
//! Eliminates capture->encode queue latency and avoids repeated multi-MB `mmap`/`munmap` churn.

use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// One captured BGRA/BGR0 desktop frame handed through `FrameMailbox`.
pub struct CapturedFrame {
    pub bgra: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub stride: usize,
    pub capture_us: u64,
    pub captured_at: Instant,
    pub force_idr: bool,
}

pub struct FrameMailbox {
    state: Mutex<MailboxState>,
    cv: Condvar,
}

struct MailboxState {
    latest: Option<CapturedFrame>,
    free_buf: Option<Vec<u8>>,
    pending_idr: bool,
    closed: bool,
    dropped_stale: u64,
}

impl FrameMailbox {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(MailboxState {
                latest: None,
                free_buf: None,
                pending_idr: true, // First emitted frame is always an IDR.
                closed: false,
                dropped_stale: 0,
            }),
            cv: Condvar::new(),
        })
    }

    pub fn take_recycle_buf(&self, len: usize) -> Vec<u8> {
        let mut g = self.state.lock().unwrap();
        if let Some(buf) = g.free_buf.take() {
            if buf.len() == len {
                return buf;
            }
        }
        drop(g);
        vec![0u8; len]
    }

    pub fn return_buf(&self, buf: Vec<u8>) {
        let mut g = self.state.lock().unwrap();
        g.free_buf = Some(buf);
    }

    pub fn publish(&self, mut frame: CapturedFrame) {
        let mut g = self.state.lock().unwrap();
        if let Some(old) = g.latest.take() {
            frame.force_idr |= old.force_idr;
            g.free_buf = Some(old.bgra);
            g.dropped_stale += 1;
        }
        if g.pending_idr {
            frame.force_idr = true;
            g.pending_idr = false;
        }
        g.latest = Some(frame);
        self.cv.notify_one();
    }

    pub fn request_idr(&self) {
        let mut g = self.state.lock().unwrap();
        g.pending_idr = true;
        if let Some(f) = g.latest.as_mut() {
            f.force_idr = true;
        }
        self.cv.notify_one();
    }

    pub fn has_pending_idr(&self) -> bool {
        self.state.lock().unwrap().pending_idr
    }

    pub fn take_blocking(&self, timeout: Duration) -> Option<CapturedFrame> {
        let mut g = self.state.lock().unwrap();
        if g.latest.is_none() && !g.closed {
            let (guard, _) = self.cv.wait_timeout(g, timeout).unwrap();
            g = guard;
        }
        let mut frame = g.latest.take()?;
        if g.pending_idr {
            frame.force_idr = true;
            g.pending_idr = false;
        }
        Some(frame)
    }

    pub fn close(&self) {
        let mut g = self.state.lock().unwrap();
        g.closed = true;
        self.cv.notify_all();
    }

    pub fn take_dropped_stale(&self) -> u64 {
        let mut g = self.state.lock().unwrap();
        std::mem::take(&mut g.dropped_stale)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mailbox_overwrites_stale_frame_and_preserves_idr() {
        let mb = FrameMailbox::new();
        mb.publish(CapturedFrame {
            bgra: vec![1u8; 16],
            width: 2,
            height: 2,
            stride: 8,
            capture_us: 100,
            captured_at: Instant::now(),
            force_idr: false,
        });
        mb.publish(CapturedFrame {
            bgra: vec![2u8; 16],
            width: 2,
            height: 2,
            stride: 8,
            capture_us: 100,
            captured_at: Instant::now(),
            force_idr: false,
        });
        assert_eq!(mb.take_dropped_stale(), 1);
        let f = mb.take_blocking(Duration::from_millis(10)).unwrap();
        assert_eq!(f.bgra[0], 2);
        assert!(f.force_idr, "initial pending_idr must survive overwrite");
    }
}
