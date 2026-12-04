//! Shared `KIND_CURSOR_UPDATE (0x0334)` wire encoding and BGRA cursor downsampling.

pub const KIND_CURSOR_UPDATE: u16 = 0x0334;
const FLAG_NOTIFICATION: u16 = 4;
const SQM1_MAGIC: [u8; 4] = *b"SQM1";

pub struct CursorFrame<'a> {
    pub wire_id: u32,
    pub src_w: u32,
    pub src_h: u32,
    pub x: i32,
    pub y: i32,
    pub bitmap: Option<CursorBitmap<'a>>,
}

pub struct CursorBitmap<'a> {
    pub logical_w: u16,
    pub logical_h: u16,
    pub hot_x: i32,
    pub hot_y: i32,
    pub bmp_w: usize,
    pub bmp_h: usize,
    pub bgra: &'a [u8],
}

pub fn downsample_bgra(src: &[u8], w: usize, h: usize, max_dim: usize) -> (u16, u16, Vec<u8>) {
    if w == 0 || h == 0 || src.len() < w * h * 4 {
        return (1, 1, vec![0u8; 4]);
    }
    if w <= max_dim && h <= max_dim {
        return (w as u16, h as u16, src[..w * h * 4].to_vec());
    }
    let (dw, dh) = if w >= h {
        (max_dim, ((h * max_dim) / w).max(1))
    } else {
        (((w * max_dim) / h).max(1), max_dim)
    };
    let mut out = Vec::with_capacity(dw * dh * 4);
    for y in 0..dh {
        let sy = (y * h) / dh;
        for x in 0..dw {
            let sx = (x * w) / dw;
            let off = (sy * w + sx) * 4;
            out.extend_from_slice(&src[off..off + 4]);
        }
    }
    (dw as u16, dh as u16, out)
}

pub fn encode_cursor_payload(frame: &CursorFrame<'_>) -> Vec<u8> {
    let mut payload = Vec::with_capacity(64);
    payload.extend_from_slice(&frame.wire_id.to_be_bytes());
    payload.extend_from_slice(&frame.src_w.max(1).to_be_bytes());
    payload.extend_from_slice(&frame.src_h.max(1).to_be_bytes());
    payload.extend_from_slice(&frame.x.to_be_bytes());
    payload.extend_from_slice(&frame.y.to_be_bytes());

    if let Some(ref bmp) = frame.bitmap {
        let (dw, dh, bytes) = downsample_bgra(bmp.bgra, bmp.bmp_w, bmp.bmp_h, 96);
        payload.extend_from_slice(&bmp.logical_w.max(1).to_be_bytes());
        payload.extend_from_slice(&bmp.logical_h.max(1).to_be_bytes());
        payload.extend_from_slice(&bmp.hot_x.to_be_bytes());
        payload.extend_from_slice(&bmp.hot_y.to_be_bytes());
        payload.extend_from_slice(&dw.to_be_bytes());
        payload.extend_from_slice(&dh.to_be_bytes());
        payload.extend_from_slice(&bytes);
    }
    payload
}

/// Wraps a `CursorFrame` inside a 24-byte `SQM1` notification envelope ready for control stream 0.
pub fn encode_cursor_notification(frame: &CursorFrame<'_>) -> Vec<u8> {
    let payload = encode_cursor_payload(frame);
    let mut out = Vec::with_capacity(24 + payload.len());
    out.extend_from_slice(&SQM1_MAGIC);
    out.extend_from_slice(&KIND_CURSOR_UPDATE.to_be_bytes());
    out.extend_from_slice(&FLAG_NOTIFICATION.to_be_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(&0u32.to_be_bytes()); // status
    out.extend_from_slice(&0u64.to_be_bytes()); // correlation
    out.extend_from_slice(&payload);
    out
}
