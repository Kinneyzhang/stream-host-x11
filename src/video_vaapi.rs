//! In-process zero-subprocess video pipeline:
//!   X11 MIT-SHM + XDamage capture thread
//!     -> 1-frame drop-old-keep-latest FrameMailbox
//!     -> InProcessEncoder (libavcodec VA-API / NVENC / x264-x265, 0 ms in-place IDR)
//!     -> BitrateController (quinn RTT/loss congestion control)
//!     -> stream-wire VideoPacketizer + Cauchy RS-FEC over QUIC datagrams

use crate::bitrate::BitrateController;
use crate::capture::{FrameMailbox, run_x11_capture_loop};
use crate::encoder::{InProcessEncoder, probe_backend};
use crate::x11_backend::X11Display;
use quinn::Connection;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use stream_wire::video::VideoPacketizer;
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
        if Path::new("/dev/dri/renderD128").exists() && probe_backend(Self::Vaapi, 1) {
            return Self::Vaapi;
        }
        if Path::new("/dev/nvidia0").exists() && probe_backend(Self::Nvenc, 1) {
            return Self::Nvenc;
        }
        Self::Software
    }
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
    pub enable_audio: bool,
    #[allow(dead_code)]
    pub draw_mouse: bool,
}

struct StopOnDrop {
    stop: Arc<AtomicBool>,
    mailbox: Arc<FrameMailbox>,
}

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.mailbox.close();
    }
}

/// Runs the in-process capture -> 1-frame mailbox -> hardware encode -> QUIC datagram pipeline.
/// When `external_mailbox` is `Some` (e.g., Wayland PipeWire event-driven capture), frames arrive
/// from that mailbox directly without spawning an X11 MIT-SHM polling thread.
pub async fn run_video_sender(
    conn: Connection,
    spec: VideoStreamSpec,
    stop: Arc<AtomicBool>,
    idr_notify: Arc<Notify>,
    external_mailbox: Option<Arc<FrameMailbox>>,
) {
    let event_driven = external_mailbox.is_some();
    let mailbox = external_mailbox.unwrap_or_else(FrameMailbox::new);
    let _guard = StopOnDrop {
        stop: stop.clone(),
        mailbox: mailbox.clone(),
    };

    let idr_requested_flag = Arc::new(AtomicBool::new(false));
    let idr_stop = stop.clone();
    let idr_mb = mailbox.clone();
    let idr_flag_tx = idr_requested_flag.clone();
    let idr_bridge = tokio::spawn(async move {
        let mut last_idr = Instant::now() - Duration::from_secs(5);
        while !idr_stop.load(Ordering::Acquire) {
            idr_notify.notified().await;
            if idr_stop.load(Ordering::Acquire) {
                break;
            }
            // In-place IDR takes ~2 ms (zero process restart); coalesce rapid duplicates to 250 ms.
            if last_idr.elapsed() >= Duration::from_millis(250) {
                last_idr = Instant::now();
                idr_flag_tx.store(true, Ordering::Release);
                idr_mb.request_idr();
            }
        }
    });

    // Spawn X11 MIT-SHM capture thread only when no external (Wayland PipeWire) capture feeds the mailbox.
    let capture_thread = if !event_driven {
        let cap_display_env = spec.display_env.clone();
        let cap_display = spec.display.clone();
        let cap_fps = spec.fps;
        let cap_mb = mailbox.clone();
        let cap_stop = stop.clone();
        std::thread::Builder::new()
            .name(format!("capture-w{}", spec.wire_id))
            .spawn(move || {
                run_x11_capture_loop(cap_display_env, cap_display, cap_fps, cap_mb, cap_stop);
            })
            .ok()
    } else {
        None
    };

    let enc_stop = stop.clone();
    let enc_mb = mailbox.clone();
    let _ = tokio::task::spawn_blocking(move || {
        run_encode_send_loop(conn, spec, enc_mb, enc_stop, idr_requested_flag, event_driven);
    })
    .await;

    stop.store(true, Ordering::Release);
    mailbox.close();
    idr_bridge.abort();
    if let Some(t) = capture_thread {
        let _ = t.join();
    }
}

fn run_encode_send_loop(
    conn: Connection,
    spec: VideoStreamSpec,
    mailbox: Arc<FrameMailbox>,
    stop: Arc<AtomicBool>,
    idr_requested_flag: Arc<AtomicBool>,
    event_driven: bool,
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

    let mut cur_src_w = spec.display.width;
    let mut cur_src_h = spec.display.height;
    let mut encoder = match InProcessEncoder::open(
        spec.encoder,
        spec.codec,
        cur_src_w,
        cur_src_h,
        spec.width,
        spec.height,
        spec.fps,
        spec.bitrate_kbps,
    ) {
        Ok(e) => e,
        Err(e) => {
            eprintln!("in-process encoder init failed: {e}");
            return;
        }
    };
    let mut active_backend = encoder.active_backend();
    let mut bitrate_ctl = BitrateController::new(spec.bitrate_kbps);

    // Decouple network datagram pacing onto its own sender thread so encode never stalls on sleep().
    let (tx_pkts, rx_pkts) = std::sync::mpsc::sync_channel::<(Vec<Vec<u8>>, bool, u32)>(4);
    let send_conn = conn.clone();
    let send_stop = stop.clone();
    let send_wire = spec.wire_id;
    let frame_budget_us = (1_000_000u64 / u64::from(spec.fps.max(1))) * 2 / 3;
    let sender_thread = std::thread::Builder::new()
        .name(format!("tx-w{}", spec.wire_id))
        .spawn(move || {
            while let Ok((pkts, is_key, cur_kbps)) = rx_pkts.recv() {
                if send_stop.load(Ordering::Acquire) {
                    break;
                }
                // Only pace keyframes and genuinely large P-frame bursts (>14 datagrams / ~16 KB);
                // normal 3-12 KB P-frames fit inside router queues with zero sleep latency.
                let pace = (is_key || pkts.len() > 14) && cur_kbps <= 12_000;
                let pace_bytes_per_ms =
                    ((u64::from(cur_kbps.max(400)) * 950) / 8000).max(60);
                let max_sleep_us = if is_key { 360_000 } else { frame_budget_us * 3 };
                let batch_limit = if is_key { 2 } else { 3 };
                let per_batch_cap = if is_key { 16_000 } else { 6_000 };
                let mut slept_us = 0u64;
                let mut batch_bytes = 0u64;
                let mut sent_in_batch = 0usize;

                for pkt in pkts {
                    let plen = pkt.len() as u64;
                    if let Err(e) = send_conn.send_datagram(pkt.into()) {
                        eprintln!(
                            "send_datagram error on wire={send_wire}: {e} (pkt={plen}B max_dgram={:?})",
                            send_conn.max_datagram_size()
                        );
                        break;
                    }
                    if pace && slept_us < max_sleep_us {
                        batch_bytes += plen;
                        sent_in_batch += 1;
                        if sent_in_batch >= batch_limit {
                            let raw_us = (batch_bytes * 1000) / pace_bytes_per_ms;
                            let delay_us = raw_us.min(per_batch_cap).min(max_sleep_us - slept_us);
                            if delay_us >= 500 {
                                std::thread::sleep(Duration::from_micros(delay_us));
                                slept_us += delay_us;
                            }
                            batch_bytes = 0;
                            sent_in_batch = 0;
                        }
                    }
                }
            }
        })
        .ok();

    let mut window_start = Instant::now();
    let mut stat_frames: u64 = 0;
    let mut stat_idrs: u64 = 0;
    let mut stat_cap_us: u64 = 0;
    let mut stat_queue_us: u64 = 0;
    let mut stat_enc_us: u64 = 0;
    let mut stat_send_us: u64 = 0;
    let mut stat_bytes: u64 = 0;
    let mut stat_max_bytes: usize = 0;

    // For event-driven PipeWire capture, retain the latest frame so static screens automatically
    // receive 3 crisp quality-settle frames, 500 ms keepalives, and 0 ms instant IDR recovery.
    let mut last_cached: Option<(Vec<u8>, u32, u32, usize)> = None;
    let mut settle_left: u8 = 0;
    let mut last_encode_at = Instant::now() - Duration::from_secs(10);

    while !stop.load(Ordering::Acquire) {
        let mut live_frame = mailbox.take_blocking(Duration::from_millis(40));
        if stop.load(Ordering::Acquire) {
            break;
        }

        let (frame_w, frame_h, frame_stride, capture_us, queue_us, mut force_idr, is_replay) =
            if let Some(ref f) = live_frame {
                let q = f.captured_at.elapsed().as_micros() as u64;
                (f.width, f.height, f.stride, f.capture_us, q, f.force_idr, false)
            } else if event_driven {
                let want_idr = idr_requested_flag.load(Ordering::Acquire) || mailbox.has_pending_idr();
                let want_settle = settle_left > 0 && last_encode_at.elapsed() >= Duration::from_millis(33);
                let want_keepalive = last_encode_at.elapsed() >= Duration::from_millis(500);
                if (want_idr || want_settle || want_keepalive) && last_cached.is_some() {
                    if want_settle {
                        settle_left = settle_left.saturating_sub(1);
                    }
                    let (_, w, h, st) = last_cached.as_ref().unwrap();
                    (*w, *h, *st, 0, 0, want_idr, true)
                } else {
                    continue;
                }
            } else {
                continue;
            };

        // Reopen encoder cleanly if Wayland PipeWire stream negotiated different source dimensions.
        if frame_w > 0 && frame_h > 0 && (frame_w != cur_src_w || frame_h != cur_src_h) {
            match InProcessEncoder::open(
                spec.encoder,
                spec.codec,
                frame_w,
                frame_h,
                spec.width,
                spec.height,
                spec.fps,
                bitrate_ctl.current_kbps(),
            ) {
                Ok(new_enc) => {
                    eprintln!(
                        "stream wire={} source geometry changed {}x{} -> {}x{}",
                        spec.wire_id, cur_src_w, cur_src_h, frame_w, frame_h
                    );
                    cur_src_w = frame_w;
                    cur_src_h = frame_h;
                    active_backend = new_enc.active_backend();
                    encoder = new_enc;
                    force_idr = true;
                }
                Err(e) => {
                    eprintln!("reopen encoder for {}x{} failed: {e}", frame_w, frame_h);
                    if let Some(f) = live_frame.take() {
                        mailbox.return_buf(f.bgra);
                    }
                    continue;
                }
            }
        }

        // React immediately to client REQUEST_IDR by stepping down bitrate (if needed) and
        // injecting a 0 ms in-place IDR keyframe on this exact frame.
        if idr_requested_flag.swap(false, Ordering::AcqRel) {
            force_idr = true;
            if let Some(new_kbps) = bitrate_ctl.on_idr_requested() {
                if let Err(e) = encoder.set_bitrate(new_kbps) {
                    eprintln!("encoder set_bitrate({new_kbps}) failed: {e}");
                }
            }
        } else if let Some(new_kbps) =
            bitrate_ctl.poll(&conn, spec.fec_pct, spec.enable_audio)
        {
            if let Err(e) = encoder.set_bitrate(new_kbps) {
                eprintln!("encoder set_bitrate({new_kbps}) failed: {e}");
            }
        }

        let enc_res = if let Some(f) = live_frame.take() {
            let res = encoder.encode_bgra(&f.bgra, frame_stride, force_idr);
            if event_driven {
                settle_left = 3;
                if let Some((old_buf, _, _, _)) =
                    last_cached.replace((f.bgra, frame_w, frame_h, frame_stride))
                {
                    mailbox.return_buf(old_buf);
                }
            } else {
                mailbox.return_buf(f.bgra);
            }
            res
        } else {
            let (buf, _, _, _) = last_cached.as_ref().unwrap();
            encoder.encode_bgra(buf, frame_stride, force_idr)
        };
        let _ = is_replay;
        last_encode_at = Instant::now();

        let au = match enc_res {
            Ok(Some(au)) => au,
            Ok(None) => continue,
            Err(e) => {
                eprintln!("in-process encode failed: {e}");
                std::thread::sleep(Duration::from_millis(20));
                continue;
            }
        };

        if let Some(live_dgram) = conn.max_datagram_size() {
            let _ = packetizer.update_datagram_limit(live_dgram);
        }

        let au_len = au.data.len();
        let is_key = au.is_key;
        let t_send = Instant::now();
        match packetizer.packetize(au.data, is_key) {
            Ok(packets) => {
                let pkts: Vec<Vec<u8>> = packets.collect();
                let cur_kbps = bitrate_ctl.current_kbps();
                if tx_pkts.send((pkts, is_key, cur_kbps)).is_err() {
                    break;
                }
            }
            Err(e) => {
                eprintln!("packetize frame skipped: {e}");
            }
        }
        let send_us = t_send.elapsed().as_micros() as u64;

        stat_frames += 1;
        if is_key {
            stat_idrs += 1;
        }
        stat_cap_us += capture_us;
        stat_queue_us += queue_us;
        stat_enc_us += au.encode_us;
        stat_send_us += send_us;
        stat_bytes += au_len as u64;
        stat_max_bytes = stat_max_bytes.max(au_len);

        if window_start.elapsed() >= Duration::from_secs(5) {
            let secs = window_start.elapsed().as_secs_f64().max(0.001);
            let f = stat_frames.max(1);
            let st = conn.stats().path;
            let dropped = mailbox.take_dropped_stale();
            eprintln!(
                "[telemetry] wire={} enc={} fps={:.1} br={}/{}kbps cap={:.1}ms q={:.1}ms enc={:.1}ms txq={:.1}ms avg={:.1}KB max={:.1}KB idr={} drop={} rtt={:.1}ms(min={:.1}) lost={}",
                spec.wire_id,
                active_backend.label(spec.codec),
                stat_frames as f64 / secs,
                bitrate_ctl.current_kbps(),
                spec.bitrate_kbps,
                (stat_cap_us as f64 / f as f64) / 1000.0,
                (stat_queue_us as f64 / f as f64) / 1000.0,
                (stat_enc_us as f64 / f as f64) / 1000.0,
                (stat_send_us as f64 / f as f64) / 1000.0,
                (stat_bytes as f64 / f as f64) / 1024.0,
                stat_max_bytes as f64 / 1024.0,
                stat_idrs,
                dropped,
                st.rtt.as_secs_f64() * 1000.0,
                st.min_rtt.as_secs_f64() * 1000.0,
                st.lost_packets,
            );
            window_start = Instant::now();
            stat_frames = 0;
            stat_idrs = 0;
            stat_cap_us = 0;
            stat_queue_us = 0;
            stat_enc_us = 0;
            stat_send_us = 0;
            stat_bytes = 0;
            stat_max_bytes = 0;
        }
    }

    drop(tx_pkts);
    if let Some(t) = sender_thread {
        let _ = t.join();
    }
}
