//! Cross-distro PipeWire / PulseAudio audio capture, optional exclusive virtual sink,
//! and microphone playback using runtime-loaded `libopus` (zero compile-time C headers).
//!
//! Downlink audio format (matching `gegenbild/stream-*` v1):
//! - 48 kHz stereo s16le via `parec` (PulseAudio / pipewire-pulse) or `pw-record` (native PipeWire)
//! - 4 x 5 ms (240 stereo frames) Opus Restricted LowDelay CBR 96 kbps packets per 20 ms block
//! - 4 data shards (ch 3) + 2 Cauchy RS parity shards (ch 4) over QUIC datagrams
//!
//! Uplink microphone format (channel 8):
//! - 48 kHz mono 20 ms (960 samples) Opus packet -> decoded s16le via `pw-cat` or `pacat`

use libloading::Library;
use quinn::Connection;
use std::ffi::{c_int, c_void};
use std::process::{Command as StdCommand, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use stream_wire::fec::add_parity_row;
use stream_wire::shard::AudioHeader;
use stream_wire::{DatagramHeader, HEADER_LEN};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

const OPUS_OK: c_int = 0;
const OPUS_APPLICATION_RESTRICTED_LOWDELAY: c_int = 2051;
const OPUS_SET_BITRATE_REQUEST: c_int = 4002;
const OPUS_SET_VBR_REQUEST: c_int = 4006;

const AUDIO_BITRATE_BPS: c_int = 96_000;
const AUDIO_HEADER_BYTES: usize = HEADER_LEN + AudioHeader::LEN; // 36 bytes
const BLOCK_PCM_BYTES: usize = 960 * 2 * 2; // 20 ms @ 48 kHz stereo s16le = 3840 bytes

#[derive(Clone, Debug)]
pub struct AudioConfig {
    pub enabled: bool,
    pub enable_mic: bool,
    /// When `false` and `audio_sink` is `None`, creates a temporary exclusive virtual sink
    /// (`stream_host_speakers_<wire>`) via `pactl` so host speakers stay silent during streaming.
    pub local_audio: bool,
    /// Explicit PulseAudio / PipeWire sink or `.monitor` source name override.
    pub audio_sink: Option<String>,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            enable_mic: true,
            local_audio: false,
            audio_sink: None,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct AudioDiagnostics {
    pub libopus_loaded: bool,
    pub libopus_path: Option<String>,
    pub has_pactl: bool,
    pub has_parec: bool,
    pub has_pw_record: bool,
    pub has_pw_cat: bool,
    pub has_pacat: bool,
}

pub fn command_exists(name: &str) -> bool {
    StdCommand::new("sh")
        .args(["-c", &format!("command -v {name} >/dev/null 2>&1")])
        .status()
        .is_ok_and(|s| s.success())
}

pub fn probe_audio_environment() -> AudioDiagnostics {
    let (libopus_loaded, libopus_path) = match OpusSymbols::load_with_path() {
        Ok((_, path)) => (true, Some(path)),
        Err(_) => (false, None),
    };
    AudioDiagnostics {
        libopus_loaded,
        libopus_path,
        has_pactl: command_exists("pactl"),
        has_parec: command_exists("parec"),
        has_pw_record: command_exists("pw-record"),
        has_pw_cat: command_exists("pw-cat"),
        has_pacat: command_exists("pacat"),
    }
}

type FnMsEncoderCreate = unsafe extern "C" fn(
    fs: i32,
    channels: c_int,
    streams: c_int,
    coupled_streams: c_int,
    mapping: *const u8,
    application: c_int,
    error: *mut c_int,
) -> *mut c_void;

type FnMsEncode = unsafe extern "C" fn(
    st: *mut c_void,
    pcm: *const i16,
    frame_size: c_int,
    data: *mut u8,
    max_data_bytes: i32,
) -> i32;

type FnMsEncoderCtl = unsafe extern "C" fn(st: *mut c_void, request: c_int, ...) -> c_int;
type FnMsEncoderDestroy = unsafe extern "C" fn(st: *mut c_void);

type FnDecoderCreate =
    unsafe extern "C" fn(fs: i32, channels: c_int, error: *mut c_int) -> *mut c_void;
type FnDecode = unsafe extern "C" fn(
    st: *mut c_void,
    data: *const u8,
    len: i32,
    pcm: *mut i16,
    frame_size: c_int,
    decode_fec: c_int,
) -> c_int;
type FnDecoderDestroy = unsafe extern "C" fn(st: *mut c_void);

struct OpusSymbols {
    _lib: Library,
    ms_enc_create: FnMsEncoderCreate,
    ms_encode: FnMsEncode,
    ms_enc_ctl: FnMsEncoderCtl,
    ms_enc_destroy: FnMsEncoderDestroy,
    dec_create: FnDecoderCreate,
    decode: FnDecode,
    dec_destroy: FnDecoderDestroy,
}

unsafe impl Send for OpusSymbols {}
unsafe impl Sync for OpusSymbols {}

impl OpusSymbols {
    fn load() -> Result<Arc<Self>, String> {
        Self::load_with_path().map(|(syms, _)| syms)
    }

    fn load_with_path() -> Result<(Arc<Self>, String), String> {
        let candidates = [
            "libopus.so.0",
            "/usr/lib64/libopus.so.0",
            "/usr/lib/libopus.so.0",
            "/usr/lib/x86_64-linux-gnu/libopus.so.0",
            "/usr/lib/aarch64-linux-gnu/libopus.so.0",
            "/usr/lib/riscv64-linux-gnu/libopus.so.0",
            "libopus.0.dylib",
            "/opt/homebrew/opt/opus/lib/libopus.0.dylib",
            "/usr/local/opt/opus/lib/libopus.0.dylib",
        ];
        let mut last_err = String::new();
        let mut loaded = None;
        for name in candidates {
            match unsafe { Library::new(name) } {
                Ok(lib) => {
                    loaded = Some((lib, name.to_owned()));
                    break;
                }
                Err(e) => last_err = format!("{name}: {e}"),
            }
        }
        let (lib, chosen) =
            loaded.ok_or_else(|| format!("unable to load libopus ({last_err})"))?;

        unsafe {
            let ms_enc_create = *lib
                .get::<FnMsEncoderCreate>(b"opus_multistream_encoder_create\0")
                .map_err(|e| format!("sym opus_multistream_encoder_create: {e}"))?;
            let ms_encode = *lib
                .get::<FnMsEncode>(b"opus_multistream_encode\0")
                .map_err(|e| format!("sym opus_multistream_encode: {e}"))?;
            let ms_enc_ctl = *lib
                .get::<FnMsEncoderCtl>(b"opus_multistream_encoder_ctl\0")
                .map_err(|e| format!("sym opus_multistream_encoder_ctl: {e}"))?;
            let ms_enc_destroy = *lib
                .get::<FnMsEncoderDestroy>(b"opus_multistream_encoder_destroy\0")
                .map_err(|e| format!("sym opus_multistream_encoder_destroy: {e}"))?;
            let dec_create = *lib
                .get::<FnDecoderCreate>(b"opus_decoder_create\0")
                .map_err(|e| format!("sym opus_decoder_create: {e}"))?;
            let decode = *lib
                .get::<FnDecode>(b"opus_decode\0")
                .map_err(|e| format!("sym opus_decode: {e}"))?;
            let dec_destroy = *lib
                .get::<FnDecoderDestroy>(b"opus_decoder_destroy\0")
                .map_err(|e| format!("sym opus_decoder_destroy: {e}"))?;

            Ok((
                Arc::new(Self {
                    _lib: lib,
                    ms_enc_create,
                    ms_encode,
                    ms_enc_ctl,
                    ms_enc_destroy,
                    dec_create,
                    decode,
                    dec_destroy,
                }),
                chosen,
            ))
        }
    }
}

pub struct OpusStereoEncoder {
    syms: Arc<OpusSymbols>,
    raw: *mut c_void,
}

unsafe impl Send for OpusStereoEncoder {}

impl OpusStereoEncoder {
    pub fn new() -> Result<Self, String> {
        let syms = OpusSymbols::load()?;
        let mapping = [0u8, 1u8];
        let mut err: c_int = 0;
        let raw = unsafe {
            (syms.ms_enc_create)(
                48_000,
                2,
                1,
                1,
                mapping.as_ptr(),
                OPUS_APPLICATION_RESTRICTED_LOWDELAY,
                &mut err,
            )
        };
        if raw.is_null() || err != OPUS_OK {
            return Err(format!("opus_multistream_encoder_create failed: {err}"));
        }
        unsafe {
            let rc1 = (syms.ms_enc_ctl)(raw, OPUS_SET_BITRATE_REQUEST, AUDIO_BITRATE_BPS);
            let rc2 = (syms.ms_enc_ctl)(raw, OPUS_SET_VBR_REQUEST, 0 as c_int);
            if rc1 != OPUS_OK || rc2 != OPUS_OK {
                (syms.ms_enc_destroy)(raw);
                return Err(format!("opus_multistream_encoder_ctl failed: {rc1}, {rc2}"));
            }
        }
        Ok(Self { syms, raw })
    }

    pub fn encode_5ms(&mut self, pcm: &[i16; 480], out: &mut [u8; 1150]) -> Result<usize, String> {
        let n = unsafe {
            (self.syms.ms_encode)(
                self.raw,
                pcm.as_ptr(),
                240,
                out.as_mut_ptr(),
                out.len() as i32,
            )
        };
        if n <= 0 {
            return Err(format!("opus_multistream_encode failed: {n}"));
        }
        Ok(n as usize)
    }
}

impl Drop for OpusStereoEncoder {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe { (self.syms.ms_enc_destroy)(self.raw) };
        }
    }
}

pub struct OpusMonoDecoder {
    syms: Arc<OpusSymbols>,
    raw: *mut c_void,
}

unsafe impl Send for OpusMonoDecoder {}

impl OpusMonoDecoder {
    pub fn new() -> Result<Self, String> {
        let syms = OpusSymbols::load()?;
        let mut err: c_int = 0;
        let raw = unsafe { (syms.dec_create)(48_000, 1, &mut err) };
        if raw.is_null() || err != OPUS_OK {
            return Err(format!("opus_decoder_create failed: {err}"));
        }
        Ok(Self { syms, raw })
    }

    pub fn decode_20ms(&mut self, packet: &[u8], out_pcm: &mut [i16; 960]) -> Result<usize, String> {
        let n = unsafe {
            (self.syms.decode)(
                self.raw,
                packet.as_ptr(),
                packet.len() as i32,
                out_pcm.as_mut_ptr(),
                960,
                0,
            )
        };
        if n <= 0 {
            return Err(format!("opus_decode failed: {n}"));
        }
        Ok(n as usize)
    }
}

impl Drop for OpusMonoDecoder {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe { (self.syms.dec_destroy)(self.raw) };
        }
    }
}

/// Transport-agnostic 20 ms stereo PCM -> 4+2 RS-FEC `stream-wire` audio datagram builder.
pub struct AudioFecPacketizer {
    wire_id: u32,
    encoder: OpusStereoEncoder,
    block_id: u32,
    data_seq: u32,
    par_seq: u32,
}

impl AudioFecPacketizer {
    pub fn new(wire_id: u32) -> Result<Self, String> {
        Ok(Self {
            wire_id,
            encoder: OpusStereoEncoder::new()?,
            block_id: 0,
            data_seq: 0,
            par_seq: 0,
        })
    }

    pub fn encode_block(&mut self, pcm_i16: &[i16; 1920]) -> Result<[Vec<u8>; 6], String> {
        let mut enc_pkts = [[0u8; 1150]; 4];
        let mut lens = [0usize; 4];
        for j in 0..4 {
            let slice: &[i16; 480] = pcm_i16[j * 480..(j + 1) * 480].try_into().unwrap();
            lens[j] = self.encoder.encode_5ms(slice, &mut enc_pkts[j])?;
        }
        let max_len = *lens.iter().max().unwrap_or(&0);
        let shard_size = (2 + max_len).next_multiple_of(16);
        if shard_size > 1152 {
            return Err(format!("audio shard size {shard_size} exceeds 1152"));
        }
        let sample = u64::from(self.block_id) * 960;

        let mut packets: [Vec<u8>; 6] = std::array::from_fn(|j| {
            let is_parity = j >= 4;
            let seq = if is_parity {
                let s = self.par_seq;
                self.par_seq = self.par_seq.wrapping_add(1);
                s
            } else {
                let s = self.data_seq;
                self.data_seq = self.data_seq.wrapping_add(1);
                s
            };
            let mut pkt = vec![0u8; AUDIO_HEADER_BYTES + shard_size];
            pkt[..16].copy_from_slice(
                &DatagramHeader {
                    channel: if is_parity { 4 } else { 3 },
                    flags: 0,
                    session_wire_id: self.wire_id,
                    media_epoch: 0,
                    sequence: seq,
                }
                .encode(),
            );
            pkt[16..36].copy_from_slice(
                &AudioHeader {
                    block: self.block_id,
                    row: j as u16,
                    size: shard_size as u16,
                    sample,
                }
                .encode(),
            );
            if !is_parity {
                pkt[36..38].copy_from_slice(&(lens[j] as u16).to_be_bytes());
                pkt[38..38 + lens[j]].copy_from_slice(&enc_pkts[j][..lens[j]]);
            }
            pkt
        });

        let (data_rows, parity_rows) = packets.split_at_mut(4);
        for (j, prow) in parity_rows.iter_mut().enumerate() {
            for (i, drow) in data_rows.iter().enumerate() {
                add_parity_row(
                    &mut prow[AUDIO_HEADER_BYTES..],
                    &drow[AUDIO_HEADER_BYTES..],
                    2,
                    j,
                    i,
                );
            }
        }
        self.block_id = self.block_id.wrapping_add(1);
        Ok(packets)
    }
}

/// RAII guard for an exclusive virtual sink (`module-null-sink`) created via `pactl`.
/// Restores the host's previous default sink and unloads the temporary module on Drop.
struct VirtualSinkGuard {
    module_id: String,
    previous_default: Option<String>,
    monitor_source: String,
}

impl VirtualSinkGuard {
    fn try_create(wire_id: u32) -> Option<Self> {
        let prev = StdCommand::new("pactl")
            .args(["get-default-sink"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
            .filter(|s| !s.is_empty());

        let sink_name = format!("stream_host_speakers_{wire_id}");
        let load = StdCommand::new("pactl")
            .args([
                "load-module",
                "module-null-sink",
                &format!("sink_name={sink_name}"),
                "sink_properties=device.description=StreamHostSpeakers",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        if !load.status.success() {
            return None;
        }
        let module_id = String::from_utf8_lossy(&load.stdout).trim().to_owned();
        if module_id.is_empty() {
            return None;
        }
        let switched = StdCommand::new("pactl")
            .args(["set-default-sink", &sink_name])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !switched {
            let _ = StdCommand::new("pactl")
                .args(["unload-module", &module_id])
                .status();
            return None;
        }
        eprintln!("audio: created exclusive virtual sink '{sink_name}' (module={module_id})");
        Some(Self {
            module_id,
            previous_default: prev,
            monitor_source: format!("{sink_name}.monitor"),
        })
    }
}

impl Drop for VirtualSinkGuard {
    fn drop(&mut self) {
        if let Some(ref prev) = self.previous_default {
            let _ = StdCommand::new("pactl")
                .args(["set-default-sink", prev])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        let _ = StdCommand::new("pactl")
            .args(["unload-module", &self.module_id])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

async fn resolve_default_monitor() -> Option<String> {
    let out = Command::new("pactl")
        .args(["get-default-sink"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .await
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let sink = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if sink.is_empty() {
        return None;
    }
    if sink.ends_with(".monitor") {
        Some(sink)
    } else {
        Some(format!("{sink}.monitor"))
    }
}

fn spawn_capture_process(
    use_parec: bool,
    device: Option<&str>,
) -> std::io::Result<tokio::process::Child> {
    if use_parec {
        let mut cmd = Command::new("parec");
        cmd.args([
            "--format=s16le",
            "--rate=48000",
            "--channels=2",
            "--latency-msec=10",
        ]);
        if let Some(dev) = device {
            cmd.arg(format!("--device={dev}"));
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
    } else {
        let mut cmd = Command::new("pw-record");
        cmd.args(["--raw", "--rate=48000", "--channels=2", "--format=s16"]);
        if let Some(dev) = device {
            cmd.arg(format!("--target={dev}"));
        }
        cmd.arg("-")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
    }
}

/// Captures 48 kHz stereo desktop audio (`parec` or `pw-record`), encodes 4x5 ms Opus LowDelay
/// CBR 96 kbps, and emits 4+2 Cauchy RS-FEC QUIC datagrams (ch 3 data / ch 4 parity).
pub async fn run_audio_sender(
    conn: Connection,
    wire_id: u32,
    cfg: AudioConfig,
    stop: Arc<AtomicBool>,
) {
    let mut packetizer = match AudioFecPacketizer::new(wire_id) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("audio disabled ({e})");
            return;
        }
    };

    let use_parec = command_exists("parec");
    let use_pw_record = !use_parec && command_exists("pw-record");
    if !use_parec && !use_pw_record {
        eprintln!("audio disabled: neither `parec` nor `pw-record` found in PATH");
        return;
    }

    let virtual_guard = if !cfg.local_audio && cfg.audio_sink.is_none() && command_exists("pactl") {
        tokio::task::spawn_blocking(move || VirtualSinkGuard::try_create(wire_id))
            .await
            .ok()
            .flatten()
    } else {
        None
    };

    while !stop.load(Ordering::Acquire) {
        let device = if let Some(ref g) = virtual_guard {
            Some(g.monitor_source.clone())
        } else if let Some(ref explicit) = cfg.audio_sink {
            if use_parec && !explicit.ends_with(".monitor") {
                Some(format!("{explicit}.monitor"))
            } else {
                Some(explicit.clone())
            }
        } else if use_parec {
            resolve_default_monitor().await
        } else {
            None
        };

        let mut child = match spawn_capture_process(use_parec, device.as_deref()) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("audio capture spawn failed ({device:?}): {e}");
                tokio::time::sleep(Duration::from_millis(500)).await;
                continue;
            }
        };

        let Some(mut stdout) = child.stdout.take() else {
            let _ = child.kill().await;
            break;
        };

        let mut raw_pcm = [0u8; BLOCK_PCM_BYTES];
        let mut pcm_i16 = [0i16; 1920];

        loop {
            if stop.load(Ordering::Acquire) {
                break;
            }
            if stdout.read_exact(&mut raw_pcm).await.is_err() {
                break;
            }
            for (dst, chunk) in pcm_i16.iter_mut().zip(raw_pcm.chunks_exact(2)) {
                *dst = i16::from_le_bytes([chunk[0], chunk[1]]);
            }

            let packets = match packetizer.encode_block(&pcm_i16) {
                Ok(pkts) => pkts,
                Err(e) => {
                    eprintln!("opus encode err: {e}");
                    continue;
                }
            };
            for pkt in packets {
                if conn.send_datagram(pkt.into()).is_err() {
                    break;
                }
            }
        }

        let _ = child.kill().await;
        let _ = child.wait().await;
        if !stop.load(Ordering::Acquire) {
            tokio::time::sleep(Duration::from_millis(400)).await;
        }
    }

    drop(virtual_guard);
}

fn spawn_mic_playback() -> std::io::Result<tokio::process::Child> {
    if command_exists("pw-cat") {
        Command::new("pw-cat")
            .args([
                "--playback",
                "--raw",
                "--rate",
                "48000",
                "--channels",
                "1",
                "--format",
                "s16",
                "-",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
    } else {
        Command::new("pacat")
            .args([
                "--playback",
                "--raw",
                "--rate=48000",
                "--channels=1",
                "--format=s16le",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
    }
}

/// Asynchronous microphone receiver task: decodes 48 kHz mono Opus uplink packets
/// and plays PCM via `pw-cat --playback` (PipeWire) or `pacat --playback` (PulseAudio).
pub async fn run_mic_receiver(mut rx: tokio::sync::mpsc::Receiver<Vec<u8>>) {
    let mut decoder = match OpusMonoDecoder::new() {
        Ok(d) => d,
        Err(e) => {
            eprintln!("mic receiver disabled (opus decoder): {e}");
            return;
        }
    };

    let mut child: Option<tokio::process::Child> = None;
    let mut stdin_pipe: Option<tokio::process::ChildStdin> = None;
    let mut pcm_out = [0i16; 960];
    let mut byte_buf = [0u8; 960 * 2];

    while let Some(opus_pkt) = rx.recv().await {
        let Ok(frames) = decoder.decode_20ms(&opus_pkt, &mut pcm_out) else {
            continue;
        };
        if stdin_pipe.is_none() {
            if let Ok(mut c) = spawn_mic_playback() {
                stdin_pipe = c.stdin.take();
                child = Some(c);
            } else {
                continue;
            }
        }
        for (i, &s) in pcm_out[..frames].iter().enumerate() {
            let le = s.to_le_bytes();
            byte_buf[i * 2] = le[0];
            byte_buf[i * 2 + 1] = le[1];
        }
        if let Some(pipe) = stdin_pipe.as_mut() {
            if pipe.write_all(&byte_buf[..frames * 2]).await.is_err() {
                stdin_pipe = None;
                if let Some(mut c) = child.take() {
                    let _ = c.kill().await;
                    let _ = c.wait().await;
                }
            }
        }
    }

    if let Some(mut c) = child.take() {
        let _ = c.kill().await;
        let _ = c.wait().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_fec_packetizer_builds_4_plus_2_block_when_libopus_installed() {
        let Ok(mut p) = AudioFecPacketizer::new(7) else {
            // Skip cleanly on minimal build environments without runtime libopus installed.
            return;
        };
        let pcm = [0i16; 1920];
        let pkts = p.encode_block(&pcm).expect("encode 20 ms silence block");
        assert_eq!(pkts.len(), 6);
        for (i, pkt) in pkts.iter().enumerate() {
            let hdr = DatagramHeader::decode(pkt).expect("valid datagram header");
            assert_eq!(hdr.session_wire_id, 7);
            assert_eq!(hdr.channel, if i < 4 { 3 } else { 4 });
        }
    }
}
