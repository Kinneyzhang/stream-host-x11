//! Intel VA-API (h264_vaapi / hevc_vaapi) X11 capture & Annex-B access-unit streamer
//! using stream-wire VideoPacketizer + Cauchy RS-FEC over QUIC datagrams.

use crate::x11_backend::X11Display;
use quinn::Connection;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use stream_wire::video::VideoPacketizer;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::Notify;

#[derive(Clone, Debug)]
pub struct VideoStreamSpec {
    pub display_env: String,
    pub display: X11Display,
    pub wire_id: u32,
    pub codec: u16, // 1 = H.264, 2 = HEVC
    pub width: u16,
    pub height: u16,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub max_shard: u16,
    pub fec_pct: u8,
    pub draw_mouse: bool,
}

/// Runs VA-API capture loop until `stop` is signaled. Respawns ffmpeg cleanly when `idr_notify` fires.
pub async fn run_video_sender(
    conn: Connection,
    spec: VideoStreamSpec,
    stop: Arc<AtomicBool>,
    idr_notify: Arc<Notify>,
) {
    let mut packetizer = match VideoPacketizer::new(spec.wire_id, 1, 1, spec.max_shard)
        .and_then(|p| p.with_fec(spec.fec_pct))
    {
        Ok(p) => p,
        Err(e) => {
            eprintln!("VideoPacketizer init failed: {e}");
            return;
        }
    };

    let mut last_respawn = Instant::now() - Duration::from_secs(10);

    while !stop.load(Ordering::Acquire) {
        let mut child = match spawn_ffmpeg(&spec) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("ffmpeg spawn failed: {e}");
                tokio::time::sleep(Duration::from_millis(300)).await;
                continue;
            }
        };
        let Some(mut stdout) = child.stdout.take() else {
            let _ = child.kill().await;
            break;
        };

        let mut splitter = AnnexBFrameSplitter::new(spec.codec == 2);
        let mut read_buf = vec![0u8; 64 * 1024];
        let mut should_respawn = false;

        loop {
            if stop.load(Ordering::Acquire) {
                break;
            }
            tokio::select! {
                _ = idr_notify.notified() => {
                    if last_respawn.elapsed() >= Duration::from_millis(1200) {
                        last_respawn = Instant::now();
                        should_respawn = true;
                        break;
                    }
                }
                res = stdout.read(&mut read_buf) => {
                    match res {
                        Ok(0) => {
                            should_respawn = true;
                            break;
                        }
                        Ok(n) => {
                            if let Some(live_dgram) = conn.max_datagram_size() {
                                let _ = packetizer.update_datagram_limit(live_dgram);
                            }
                            // Smooth out large IDR / scene-change bursts on bandwidth-limited WAN uplinks
                            // so the home router queue doesn't tail-drop shards and trigger IDR loops.
                            let pace_bytes_per_ms =
                                ((u64::from(spec.bitrate_kbps.max(1500)) * 1100) / 8000).max(200);
                            for (au, is_key) in splitter.push(&read_buf[..n]) {
                                match packetizer.packetize(au, is_key) {
                                    Ok(packets) => {
                                        let pkts: Vec<Vec<u8>> = packets.collect();
                                        let pace = pkts.len() > 6 && spec.bitrate_kbps <= 12_000;
                                        let mut batch_bytes = 0u64;
                                        let mut sent_in_batch = 0usize;
                                        for pkt in pkts {
                                            let plen = pkt.len() as u64;
                                            if conn.send_datagram(pkt.into()).is_err() {
                                                break;
                                            }
                                            if pace {
                                                batch_bytes += plen;
                                                sent_in_batch += 1;
                                                if sent_in_batch >= 3 {
                                                    let delay_us = (batch_bytes * 1000) / pace_bytes_per_ms;
                                                    if delay_us >= 500 {
                                                        tokio::time::sleep(Duration::from_micros(delay_us.min(25_000))).await;
                                                    }
                                                    batch_bytes = 0;
                                                    sent_in_batch = 0;
                                                }
                                            }
                                        }
                                    }
                                    Err(e) => {
                                        eprintln!("packetize frame skipped: {e}");
                                    }
                                }
                            }
                        }
                        Err(_) => {
                            should_respawn = true;
                            break;
                        }
                    }
                }
            }
        }

        let _ = child.kill().await;
        let _ = child.wait().await;
        if !should_respawn || stop.load(Ordering::Acquire) {
            break;
        }
    }
}

fn spawn_ffmpeg(spec: &VideoStreamSpec) -> std::io::Result<tokio::process::Child> {
    let is_hevc = spec.codec == 2;
    let encoder = if is_hevc { "hevc_vaapi" } else { "h264_vaapi" };
    let out_fmt = if is_hevc { "hevc" } else { "h264" };
    let video_size = format!("{}x{}", spec.display.width, spec.display.height);
    let input_spec = format!("{}.0+{},{}", spec.display_env, spec.display.origin_x, spec.display.origin_y);
    let is_native = u32::from(spec.width) == spec.display.width
        && u32::from(spec.height) == spec.display.height;
    let vf = if is_native {
        "scale=out_color_matrix=bt709,format=nv12,hwupload".to_owned()
    } else {
        format!(
            "format=nv12,hwupload,scale_vaapi=w={}:h={}:mode=hq:out_color_matrix=bt709",
            spec.width, spec.height
        )
    };
    let quality = if spec.bitrate_kbps <= 2500 {
        "22"
    } else if spec.bitrate_kbps <= 6000 {
        "20"
    } else {
        "18"
    };
    let bitrate = format!("{}k", spec.bitrate_kbps);
    let bufsize = format!("{}k", spec.bitrate_kbps.max(1000));
    let gop = (spec.fps * 20).clamp(300, 1200).to_string();

    let mut cmd = Command::new("ffmpeg");
    cmd.env("DISPLAY", &spec.display_env)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-vaapi_device",
            "/dev/dri/renderD128",
            "-f",
            "x11grab",
            "-draw_mouse",
            if spec.draw_mouse { "1" } else { "0" },
            "-framerate",
            &spec.fps.to_string(),
            "-video_size",
            &video_size,
            "-i",
            &input_spec,
            "-vf",
            &vf,
            "-c:v",
            encoder,
            "-rc_mode",
            "QVBR",
            "-global_quality",
            quality,
            "-b:v",
            &bitrate,
            "-maxrate",
            &bitrate,
            "-bufsize",
            &bufsize,
            "-bf",
            "0",
            "-g",
            &gop,
            "-color_range",
            "tv",
            "-colorspace",
            "bt709",
            "-color_primaries",
            "bt709",
            "-color_trc",
            "bt709",
            "-aud",
            if is_hevc { "0" } else { "1" },
            "-f",
            out_fmt,
            "pipe:1",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true);
    cmd.spawn()
}

/// Splits a raw Annex-B H.264/HEVC byte stream into complete single-frame access units
/// on AUD boundaries and ensures cached VPS/SPS/PPS are always prepended to every IDR frame.
struct AnnexBFrameSplitter {
    is_hevc: bool,
    buf: Vec<u8>,
    current_au: Vec<u8>,
    current_has_vcl: bool,
    current_is_key: bool,
    current_has_sps: bool,
    cached_vps: Option<Vec<u8>>,
    cached_sps: Option<Vec<u8>>,
    cached_pps: Option<Vec<u8>>,
}

impl AnnexBFrameSplitter {
    fn new(is_hevc: bool) -> Self {
        Self {
            is_hevc,
            buf: Vec::with_capacity(128 * 1024),
            current_au: Vec::with_capacity(64 * 1024),
            current_has_vcl: false,
            current_is_key: false,
            current_has_sps: false,
            cached_vps: None,
            cached_sps: None,
            cached_pps: None,
        }
    }

    fn push(&mut self, chunk: &[u8]) -> Vec<(Vec<u8>, bool)> {
        self.buf.extend_from_slice(chunk);
        let mut ready = Vec::new();

        // Find all start codes (`00 00 01` or `00 00 00 01`); keep the last partial NALU buffered.
        let mut positions = Vec::new();
        let n = self.buf.len();
        let mut i = 0;
        while i + 3 < n {
            if self.buf[i] == 0 && self.buf[i + 1] == 0 {
                if self.buf[i + 2] == 1 {
                    positions.push((i, i + 3));
                    i += 3;
                    continue;
                } else if self.buf[i + 2] == 0 && self.buf[i + 3] == 1 {
                    positions.push((i, i + 4));
                    i += 4;
                    continue;
                }
            }
            i += 1;
        }
        if positions.len() < 2 {
            return ready;
        }

        for idx in 0..positions.len() - 1 {
            let (sc_start, payload_start) = positions[idx];
            let (next_sc_start, _) = positions[idx + 1];
            if payload_start >= next_sc_start {
                continue;
            }
            let nalu_with_sc = self.buf[sc_start..next_sc_start].to_vec();
            let payload_offset = payload_start - sc_start;

            if let Some(frame) = self.consume_nalu(payload_offset, nalu_with_sc) {
                ready.push(frame);
            }
        }

        let keep_from = positions.last().unwrap().0;
        self.buf.drain(..keep_from);
        ready
    }

    fn consume_nalu(&mut self, payload_offset: usize, nalu_with_sc: Vec<u8>) -> Option<(Vec<u8>, bool)> {
        let payload = nalu_with_sc.get(payload_offset..)?;
        let &first_byte = payload.first()?;
        let mut emitted = None;
        if self.is_hevc {
            let nalu_type = (first_byte >> 1) & 0x3F;
            let is_aud = nalu_type == 35;
            let is_param = matches!(nalu_type, 32 | 33 | 34);
            let is_idr = matches!(nalu_type, 19 | 20 | 21);
            let is_vcl = nalu_type <= 31;
            // H.265 §7.3.6.1: bit 7 of byte 2 is first_slice_segment_in_pic_flag.
            let is_first_slice = is_vcl && payload.get(2).is_some_and(|&b| (b & 0x80) != 0);

            if (is_aud || is_param || is_first_slice) && self.current_has_vcl {
                emitted = self.flush_au();
            }
            match nalu_type {
                32 => self.cached_vps = Some(nalu_with_sc.clone()),
                33 => {
                    self.cached_sps = Some(nalu_with_sc.clone());
                    self.current_has_sps = true;
                }
                34 => self.cached_pps = Some(nalu_with_sc.clone()),
                _ => {}
            }
            if is_vcl {
                self.current_has_vcl = true;
            }
            if is_idr {
                self.current_is_key = true;
            }
            self.current_au.extend_from_slice(&nalu_with_sc);
        } else {
            let nalu_type = first_byte & 0x1F;
            let is_aud = nalu_type == 9;
            let is_param = matches!(nalu_type, 7 | 8);
            let is_idr = nalu_type == 5;
            let is_vcl = matches!(nalu_type, 1..=5);

            if (is_aud || (is_param && self.current_has_vcl)) && self.current_has_vcl {
                emitted = self.flush_au();
            }
            match nalu_type {
                7 => {
                    self.cached_sps = Some(nalu_with_sc.clone());
                    self.current_has_sps = true;
                }
                8 => self.cached_pps = Some(nalu_with_sc.clone()),
                _ => {}
            }
            if is_vcl {
                self.current_has_vcl = true;
            }
            if is_idr {
                self.current_is_key = true;
            }
            self.current_au.extend_from_slice(&nalu_with_sc);
        }
        emitted
    }

    fn flush_au(&mut self) -> Option<(Vec<u8>, bool)> {
        if self.current_au.is_empty() || !self.current_has_vcl {
            self.current_au.clear();
            self.current_has_vcl = false;
            self.current_is_key = false;
            self.current_has_sps = false;
            return None;
        }
        let is_key = self.current_is_key;
        let has_sps = self.current_has_sps;
        let mut au = std::mem::take(&mut self.current_au);
        self.current_has_vcl = false;
        self.current_is_key = false;
        self.current_has_sps = false;

        // Guarantee parameter sets precede every IDR frame for clean decoder startup & recovery.
        if is_key && !has_sps {
            let mut prefixed = Vec::with_capacity(au.len() + 256);
            if self.is_hevc {
                if let Some(vps) = &self.cached_vps {
                    prefixed.extend_from_slice(vps);
                }
            }
            if let Some(sps) = &self.cached_sps {
                prefixed.extend_from_slice(sps);
            }
            if let Some(pps) = &self.cached_pps {
                prefixed.extend_from_slice(pps);
            }
            prefixed.extend_from_slice(&au);
            au = prefixed;
        }
        Some((au, is_key))
    }
}
