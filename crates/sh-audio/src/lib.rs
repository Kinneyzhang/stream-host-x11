//! PipeWire / PulseAudio audio capture & optional microphone playback using runtime-loaded
//! libopus.so.0 (via libloading, zero compile-time C headers).
//!
//! Downlink audio format (matching `gegenbild/stream-*` v1):
//! - 48 kHz stereo s16le via `parec` from default sink `.monitor`
//! - 4 × 5 ms (240 stereo frames) Opus Restricted LowDelay CBR 96 kbps packets per 20 ms block
//! - 4 data shards (ch 3) + 2 Cauchy RS parity shards (ch 4) over QUIC datagrams
//!
//! Uplink microphone format (channel 8):
//! - 48 kHz mono 20 ms (960 samples) Opus packet -> decoded s16le piped to `pw-cat --playback`

use libloading::Library;
use quinn::Connection;
use std::ffi::{c_int, c_void};
use std::process::Stdio;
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

type FnDecoderCreate = unsafe extern "C" fn(fs: i32, channels: c_int, error: *mut c_int) -> *mut c_void;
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
        let candidates = [
            "libopus.so.0",
            "/usr/lib/x86_64-linux-gnu/libopus.so.0",
            "/usr/lib/aarch64-linux-gnu/libopus.so.0",
            "libopus.0.dylib",
            "/opt/homebrew/opt/opus/lib/libopus.0.dylib",
        ];
        let mut last_err = String::new();
        let mut loaded = None;
        for name in candidates {
            match unsafe { Library::new(name) } {
                Ok(lib) => {
                    loaded = Some(lib);
                    break;
                }
                Err(e) => last_err = format!("{name}: {e}"),
            }
        }
        let lib = loaded.ok_or_else(|| format!("unable to load libopus ({last_err})"))?;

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

            Ok(Arc::new(Self {
                _lib: lib,
                ms_enc_create,
                ms_encode,
                ms_enc_ctl,
                ms_enc_destroy,
                dec_create,
                decode,
                dec_destroy,
            }))
        }
    }
}

struct OpusStereoEncoder {
    syms: Arc<OpusSymbols>,
    raw: *mut c_void,
}

unsafe impl Send for OpusStereoEncoder {}

impl OpusStereoEncoder {
    fn new(syms: Arc<OpusSymbols>) -> Result<Self, String> {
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

    fn encode_5ms(&mut self, pcm: &[i16; 480], out: &mut [u8; 1150]) -> Result<usize, String> {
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

async fn resolve_monitor_source() -> String {
    if let Ok(out) = Command::new("pactl")
        .args(["get-default-sink"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .await
    {
        if out.status.success() {
            let sink = String::from_utf8_lossy(&out.stdout).trim().to_owned();
            if !sink.is_empty() {
                if sink.ends_with(".monitor") {
                    return sink;
                }
                return format!("{sink}.monitor");
            }
        }
    }
    "alsa_output.pci-0000_00_1f.3.analog-stereo.monitor".to_owned()
}

/// Captures 48 kHz stereo audio via `parec`, encodes 4×5 ms Opus LowDelay CBR 96 kbps,
/// wraps into 4+2 Cauchy RS-FEC QUIC datagrams (ch 3 data / ch 4 parity) until `stop` fires.
pub async fn run_audio_sender(conn: Connection, wire_id: u32, stop: Arc<AtomicBool>) {
    let syms = match OpusSymbols::load() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("audio disabled (libopus load failed): {e}");
            return;
        }
    };
    let mut encoder = match OpusStereoEncoder::new(syms) {
        Ok(enc) => enc,
        Err(e) => {
            eprintln!("audio disabled (opus encoder init failed): {e}");
            return;
        }
    };

    let mut block_id: u32 = 0;
    let mut data_seq: u32 = 0;
    let mut par_seq: u32 = 0;

    while !stop.load(Ordering::Acquire) {
        let device = resolve_monitor_source().await;
        let mut child = match Command::new("parec")
            .args([
                "--format=s16le",
                "--rate=48000",
                "--channels=2",
                "--latency-msec=10",
                &format!("--device={device}"),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
        {
            Ok(c) => c,
            Err(e) => {
                eprintln!("parec spawn failed ({device}): {e}");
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
        let mut enc_pkts = [[0u8; 1150]; 4];
        let mut lens = [0usize; 4];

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

            let mut enc_ok = true;
            for j in 0..4 {
                let slice: &[i16; 480] = pcm_i16[j * 480..(j + 1) * 480].try_into().unwrap();
                match encoder.encode_5ms(slice, &mut enc_pkts[j]) {
                    Ok(n) => lens[j] = n,
                    Err(e) => {
                        eprintln!("opus encode err: {e}");
                        enc_ok = false;
                        break;
                    }
                }
            }
            if !enc_ok {
                continue;
            }

            let max_len = *lens.iter().max().unwrap_or(&0);
            let shard_size = (2 + max_len).next_multiple_of(16);
            if shard_size > 1152 {
                continue;
            }
            let sample = u64::from(block_id) * 960;

            let mut packets: [Vec<u8>; 6] = std::array::from_fn(|j| {
                let is_parity = j >= 4;
                let seq = if is_parity {
                    let s = par_seq;
                    par_seq = par_seq.wrapping_add(1);
                    s
                } else {
                    let s = data_seq;
                    data_seq = data_seq.wrapping_add(1);
                    s
                };
                let mut pkt = vec![0u8; AUDIO_HEADER_BYTES + shard_size];
                pkt[..16].copy_from_slice(
                    &DatagramHeader {
                        channel: if is_parity { 4 } else { 3 },
                        flags: 0,
                        session_wire_id: wire_id,
                        media_epoch: 0,
                        sequence: seq,
                    }
                    .encode(),
                );
                pkt[16..36].copy_from_slice(
                    &AudioHeader {
                        block: block_id,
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
                    add_parity_row(&mut prow[AUDIO_HEADER_BYTES..], &drow[AUDIO_HEADER_BYTES..], 2, j, i);
                }
            }

            for pkt in packets {
                if conn.send_datagram(pkt.into()).is_err() {
                    break;
                }
            }
            block_id = block_id.wrapping_add(1);
        }

        let _ = child.kill().await;
        let _ = child.wait().await;
        if !stop.load(Ordering::Acquire) {
            tokio::time::sleep(Duration::from_millis(400)).await;
        }
    }
}

/// Asynchronous microphone receiver task: decodes 48 kHz mono Opus uplink packets
/// and plays PCM into PipeWire via `pw-cat --playback`.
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
            if let Ok(mut c) = Command::new("pw-cat")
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
            {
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
