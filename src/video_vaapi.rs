//! X11 capture & Annex-B access-unit streamer supporting VA-API, NVENC, and CPU x264/x265
//! using stream-wire VideoPacketizer + Cauchy RS-FEC over QUIC datagrams.

use crate::x11_backend::X11Display;
use quinn::Connection;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use stream_wire::video::VideoPacketizer;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::Notify;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoEncoder {
    Vaapi,
    Nvenc,
    Software,
}

impl VideoEncoder {
    pub fn label(self, codec: u16) -> &'static str {
        let hevc = codec == 2;
        match self {
            Self::Vaapi => if hevc { "hevc_vaapi" } else { "h264_vaapi" },
            Self::Nvenc => if hevc { "hevc_nvenc" } else { "h264_nvenc" },
            Self::Software => if hevc { "libx265" } else { "libx264" },
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Vaapi => "vaapi",
            Self::Nvenc => "nvenc",
            Self::Software => "software",
        }
    }

    pub fn auto_detect() -> Self {
        if Path::new("/dev/dri/renderD128").exists()
            && probe_ffmpeg(&[
                "-vaapi_device",
                "/dev/dri/renderD128",
                "-f",
                "lavfi",
                "-i",
                "color=black:s=64x64:d=0.1",
                "-vf",
                "format=nv12,hwupload",
                "-c:v",
                "h264_vaapi",
                "-frames:v",
                "1",
                "-f",
                "null",
                "-",
            ])
        {
            return Self::Vaapi;
        }
        if Path::new("/dev/nvidia0").exists()
            && probe_ffmpeg(&[
                "-f",
                "lavfi",
                "-i",
                "color=black:s=64x64:d=0.1",
                "-c:v",
                "h264_nvenc",
                "-frames:v",
                "1",
                "-f",
                "null",
                "-",
            ])
        {
            return Self::Nvenc;
        }
        Self::Software
    }
}

fn probe_ffmpeg(args: &[&str]) -> bool {
    std::process::Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error"])
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[derive(Clone, Debug)]
pub struct VideoStreamSpec {
    pub display_env: String,
    pub display: X11Display,
    pub encoder: VideoEncoder,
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

    let mut active_spec = spec;
    let mut last_respawn = Instant::now() - Duration::from_secs(10);

    while !stop.load(Ordering::Acquire) {
        let mut child = match spawn_ffmpeg(&active_spec) {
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

        let mut splitter = AnnexBFrameSplitter::new(active_spec.codec == 2);
        let mut read_buf = vec![0u8; 64 * 1024];
        let mut should_respawn = false;
        let mut frames_emitted: u64 = 0;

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
                            // Smooth out IDR keyframes and large P-frame bursts on WAN uplinks:
                            // - Keyframes get full pacing at 95% of target bitrate (never tail-dropped
                            //   by a small broadband router buffer).
                            // - P-frames cap pacing within 2/3 of a frame interval so ffmpeg stdout
                            //   never backs up even at 60 fps.
                            let pace_bytes_per_ms =
                                ((u64::from(active_spec.bitrate_kbps.max(1200)) * 950) / 8000).max(160);
                            let frame_budget_us = (1_000_000u64 / u64::from(active_spec.fps.max(1))) * 2 / 3;
                            for (au, is_key) in splitter.push(&read_buf[..n]) {
                                frames_emitted += 1;
                                match packetizer.packetize(au, is_key) {
                                    Ok(packets) => {
                                        let pkts: Vec<Vec<u8>> = packets.collect();
                                        let pace = (is_key || pkts.len() > 10) && active_spec.bitrate_kbps <= 12_000;
                                        let max_sleep_us = if is_key { 600_000 } else { frame_budget_us };
                                        let batch_limit = if is_key { 2 } else { 3 };
                                        let per_batch_cap = if is_key { 20_000 } else { 8_000 };
                                        let mut slept_us = 0u64;
                                        let mut batch_bytes = 0u64;
                                        let mut sent_in_batch = 0usize;
                                        for pkt in pkts {
                                            let plen = pkt.len() as u64;
                                            if conn.send_datagram(pkt.into()).is_err() {
                                                break;
                                            }
                                            if pace && slept_us < max_sleep_us {
                                                batch_bytes += plen;
                                                sent_in_batch += 1;
                                                if sent_in_batch >= batch_limit {
                                                    let raw_us = (batch_bytes * 1000) / pace_bytes_per_ms;
                                                    let delay_us = raw_us.min(per_batch_cap).min(max_sleep_us - slept_us);
                                                    if delay_us >= 500 {
                                                        tokio::time::sleep(Duration::from_micros(delay_us)).await;
                                                        slept_us += delay_us;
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
        // If a hardware encoder exited immediately before emitting any frame (e.g. GPU memory pressure),
        // fall back cleanly to software encoding instead of spinning.
        if frames_emitted == 0 && active_spec.encoder == VideoEncoder::Nvenc {
            eprintln!("NVENC exited before first frame; falling back to software encoder");
            active_spec.encoder = VideoEncoder::Software;
        }
    }
}

fn spawn_ffmpeg(spec: &VideoStreamSpec) -> std::io::Result<tokio::process::Child> {
    let is_hevc = spec.codec == 2;
    let out_fmt = if is_hevc { "hevc" } else { "h264" };
    let video_size = format!("{}x{}", spec.display.width, spec.display.height);
    let input_spec = format!("{}.0+{},{}", spec.display_env, spec.display.origin_x, spec.display.origin_y);
    let is_native = u32::from(spec.width) == spec.display.width
        && u32::from(spec.height) == spec.display.height;
    let fps_str = spec.fps.to_string();
    let bitrate = format!("{}k", spec.bitrate_kbps);
    let buf_kbps = spec.bitrate_kbps.max(1000);
    let bufsize = format!("{buf_kbps}k");
    let gop_num = (spec.fps * 20).clamp(300, 1200);
    let gop = gop_num.to_string();

    let mut cmd = Command::new("ffmpeg");
    cmd.env("DISPLAY", &spec.display_env)
        .args(["-hide_banner", "-loglevel", "error"]);

    if spec.encoder == VideoEncoder::Vaapi {
        cmd.args(["-vaapi_device", "/dev/dri/renderD128"]);
    }

    cmd.args([
        "-fflags",
        "nobuffer",
        "-f",
        "x11grab",
        "-draw_mouse",
        if spec.draw_mouse { "1" } else { "0" },
        "-framerate",
        &fps_str,
        "-video_size",
        &video_size,
        "-i",
        &input_spec,
    ]);

    match spec.encoder {
        VideoEncoder::Vaapi => {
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
            cmd.args([
                "-vf",
                &vf,
                "-c:v",
                spec.encoder.label(spec.codec),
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
                "-aud",
                if is_hevc { "0" } else { "1" },
            ]);
        }
        VideoEncoder::Nvenc => {
            let vf = if is_native {
                "scale=out_color_matrix=bt709,format=nv12".to_owned()
            } else {
                format!(
                    "scale=w={}:h={}:flags=lanczos:out_color_matrix=bt709,format=nv12",
                    spec.width, spec.height
                )
            };
            let cq = if spec.bitrate_kbps <= 2500 {
                "22"
            } else if spec.bitrate_kbps <= 6000 {
                "20"
            } else {
                "18"
            };
            let nv_buf = format!("{}k", (spec.bitrate_kbps / 2).clamp(600, 10_000));
            cmd.args([
                "-filter_threads",
                "4",
                "-vf",
                &vf,
                "-c:v",
                spec.encoder.label(spec.codec),
                "-preset",
                "p4",
                "-tune",
                "ull",
                "-rc",
                "vbr",
                "-cq",
                cq,
                "-b:v",
                "0",
                "-maxrate",
                &bitrate,
                "-bufsize",
                &nv_buf,
                "-spatial-aq",
                "1",
                "-zerolatency",
                "1",
                "-bf",
                "0",
                "-g",
                &gop,
                "-aud",
                if is_hevc { "0" } else { "1" },
            ]);
        }
        VideoEncoder::Software => {
            let vf = if is_native {
                "scale=out_color_matrix=bt709,format=yuv420p".to_owned()
            } else {
                format!(
                    "scale=w={}:h={}:flags=lanczos:out_color_matrix=bt709,format=yuv420p",
                    spec.width, spec.height
                )
            };
            let crf = if spec.bitrate_kbps <= 2500 {
                "20"
            } else if spec.bitrate_kbps <= 6000 {
                "19"
            } else {
                "18"
            };
            let sw_buf_kbps = if spec.bitrate_kbps <= 4000 {
                (spec.bitrate_kbps / 3).clamp(450, 900)
            } else {
                (spec.bitrate_kbps / 2).clamp(1500, 8000)
            };
            let sw_buf = format!("{sw_buf_kbps}k");
            cmd.args(["-filter_threads", "4", "-vf", &vf, "-c:v", spec.encoder.label(spec.codec)]);
            if is_hevc {
                let x265 = format!(
                    "keyint={gop_num}:min-keyint=30:bframes=0:frame-threads=1:rc-lookahead=0:pools=6:repeat-headers=1:aud=0:log-level=error:vbv-maxrate={}:vbv-bufsize={sw_buf_kbps}",
                    spec.bitrate_kbps
                );
                cmd.args([
                    "-preset",
                    "ultrafast",
                    "-tune",
                    "zerolatency",
                    "-crf",
                    crf,
                    "-x265-params",
                    &x265,
                ]);
            } else {
                cmd.args([
                    "-preset",
                    "veryfast",
                    "-tune",
                    "zerolatency",
                    "-profile:v",
                    "high",
                    "-crf",
                    crf,
                    "-maxrate",
                    &bitrate,
                    "-bufsize",
                    &sw_buf,
                    "-bf",
                    "0",
                    "-g",
                    &gop,
                    "-x264-params",
                    "aud=1:repeat-headers=1:sliced-threads=1:threads=6:rc-lookahead=0:sync-lookahead=0:vbv-init=0.5:aq-mode=2",
                ]);
            }
        }
    }

    cmd.args([
        "-color_range",
        "tv",
        "-colorspace",
        "bt709",
        "-color_primaries",
        "bt709",
        "-color_trc",
        "bt709",
        "-flush_packets",
        "1",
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
