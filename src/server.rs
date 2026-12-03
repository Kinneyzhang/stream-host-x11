//! QUIC v1 server implementing the exact 0WD0/stream-host v1 protocol over X11 + VA-API + PipeWire:
//! - ALPN `sunshine-pair/1` (pairing admission + single-use invite redemption)
//! - ALPN `sunshine-stream/1` (cold 1-RTT PROOF_FIRST and 0-RTT HELLO_FIRST admission)
//! - Control stream 0 RPCs: PING, HOST_INFO, DISPLAY_LIST / EXTENDED (EXT_CURSOR),
//!   START, READY, STOP, PREPARE/COMMIT/CANCEL_REPLACEMENT, REQUEST_IDR, CURSOR_UPDATE (0x0334)
//! - Reliable input uni streams (Lane 0x11) + ch 5 pointer motion + ch 8 mic uplink

use crate::audio_pw::{run_audio_sender, run_mic_receiver};
use crate::capture::FrameMailbox;
use crate::creds::{
    CREDENTIAL_SCHEME_P256, CredentialStore, SEND_INPUT, format_uuid, sha256, verify_p256_low_s,
};
use crate::video_vaapi::{VideoEncoder, VideoStreamSpec, run_video_sender};
use crate::wayland_backend::{self, WaylandMode, WaylandSession};
use crate::x11_backend::{
    X11CursorTracker, X11Display, X11InputInjector, query_displays as query_x11_displays,
    set_output_mode,
};
use quinn::crypto::rustls::{HandshakeData, QuicServerConfig};
use quinn::{Connection, Endpoint, ServerConfig, TransportConfig, VarInt};
use rand::RngCore;
use rand::rngs::OsRng;
use rustls::crypto::ring::default_provider;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use stream_wire::hello::{CONTROL_PREFACE, HostHello, STREAMING_MINOR, decode_hello_request};
use stream_wire::input::{Edge, Motion, decode_motion, decode_reliable};
use stream_wire::media::MICROPHONE_CHANNEL;
use stream_wire::reliable::{Envelope, Lane};
use stream_wire::{DatagramHeader, HEADER_LEN};
use tokio::sync::{Notify, mpsc};

const ALPN_PAIR: &[u8] = b"sunshine-pair/1";
const ALPN_STREAM: &[u8] = b"sunshine-stream/1";
const EXPORTER_LABEL: &[u8] = b"EXPORTER-Sunshine-Client-Auth-v1";

const PAIR_PREFACE: [u8; Lane::SIZE] = Lane {
    kind: 0x01,
    wire_id: 0,
}
.encode();
const RELIABLE_INPUT_LANE_KIND: u8 = 0x11;

const CAP_REALTIME_INPUT: u64 = 1 << 1;
const CAP_AUDIO: u64 = 1 << 6;
const CAP_MICROPHONE: u64 = 1 << 7;
const CAP_KEYBOARD: u64 = 1 << 8;
const CAP_SCROLL: u64 = 1 << 9;
const CAP_POINTER: u64 = 1 << 10;
const CAP_VIDEO_RS_FEC: u64 = stream_wire::video::CAP_VIDEO_RS_FEC;
const CAP_FRAME_SCOPED_SHARDS: u64 = stream_wire::video::CAP_FRAME_SCOPED_VIDEO_SHARDS;
const EXT_CURSOR: u64 = 1 << 13;

const KIND_HELLO: u16 = 0x0001;
const KIND_PING: u16 = 0x0002;
const KIND_CLIENT_PROOF: u16 = 0x0004;
const KIND_PAIR: u16 = 0x0100;
const KIND_HOST_INFO: u16 = 0x0200;
const KIND_DISPLAY_LIST: u16 = 0x0203;
const KIND_DISPLAY_LIST_EXTENDED: u16 = 0x0204;
const KIND_START: u16 = 0x0320;
const KIND_READY: u16 = 0x0321;
const KIND_STOP: u16 = 0x0322;
const KIND_PREPARE_REPLACEMENT: u16 = 0x0324;
const KIND_COMMIT_REPLACEMENT: u16 = 0x0325;
const KIND_CANCEL_REPLACEMENT: u16 = 0x0326;
const KIND_REQUEST_IDR: u16 = 0x0332;
const KIND_CURSOR_UPDATE: u16 = 0x0334;

const FLAG_REQUEST: u16 = 0;
const FLAG_RESPONSE_OK: u16 = 1;
const FLAG_RESPONSE_ERR: u16 = 3;
const FLAG_NOTIFICATION: u16 = 4;

const STATUS_OK: u32 = 0;
const STATUS_INVALID: u32 = 1;
const STATUS_UNSUPPORTED: u32 = 2;
const STATUS_AUTH_OR_TOKEN_FAILED: u32 = 4;
const STATUS_NOT_FOUND: u32 = 6;
const STATUS_CONFLICT: u32 = 7;
const STATUS_UNSUPPORTED_CONFIG: u32 = 10;

const CODEC_H264: u16 = 1;
const CODEC_HEVC: u16 = 2;

const MAX_COMPLETE_DATAGRAM: u16 = 1192;
const MAX_VIDEO_SHARD: u16 = 1152;
const MAX_CONTROL_PAYLOAD: usize = 65_536;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisplayBackend {
    X11,
    Wayland(WaylandMode),
}

impl DisplayBackend {
    pub fn name(self) -> &'static str {
        match self {
            Self::X11 => "x11",
            Self::Wayland(WaylandMode::Auto) => "wayland",
            Self::Wayland(WaylandMode::Mutter) => "wayland-mutter",
            Self::Wayland(WaylandMode::Portal) => "wayland-portal",
        }
    }

    pub fn is_wayland(self) -> bool {
        matches!(self, Self::Wayland(_))
    }
}

#[derive(Clone)]
pub struct HostConfig {
    pub bind: SocketAddr,
    pub backend: DisplayBackend,
    pub display_env: String,
    pub state_dir: PathBuf,
    pub host_name: String,
    pub fec_pct: u8,
    pub enable_audio: bool,
    pub auto_mode: bool,
    pub encoder: VideoEncoder,
}

enum InputBackend {
    X11(X11InputInjector),
    Wayland(Arc<WaylandSession>),
}

impl InputBackend {
    fn move_pointer(&mut self, nx: u16, ny: u16) {
        match self {
            Self::X11(inj) => inj.move_pointer(nx, ny),
            Self::Wayland(sess) => sess.move_pointer(nx, ny),
        }
    }

    fn pointer_button(&mut self, nx: u16, ny: u16, proto_button: u8, pressed: bool) {
        match self {
            Self::X11(inj) => inj.pointer_button(nx, ny, proto_button, pressed),
            Self::Wayland(sess) => sess.pointer_button(nx, ny, proto_button, pressed),
        }
    }

    fn scroll(&mut self, at: Option<(u16, u16)>, vertical: i16, horizontal: i16) {
        match self {
            Self::X11(inj) => inj.scroll(at, vertical, horizontal),
            Self::Wayland(sess) => sess.scroll(at, vertical, horizontal),
        }
    }

    fn key(&mut self, usage_page: u16, usage: u16, pressed: bool) {
        match self {
            Self::X11(inj) => inj.key(usage_page, usage, pressed),
            Self::Wayland(sess) => sess.key(usage_page, usage, pressed),
        }
    }
}

fn query_host_displays(cfg: &HostConfig, host_id: &[u8; 16]) -> Result<Vec<X11Display>, String> {
    match cfg.backend {
        DisplayBackend::X11 => query_x11_displays(&cfg.display_env, host_id),
        DisplayBackend::Wayland(mode) => wayland_backend::query_displays(mode, host_id),
    }
}

pub async fn run_server(store: CredentialStore, cfg: HostConfig) -> Result<(), String> {
    let (cert_bytes, key_bytes) = store.tls_material();
    let cert_der = CertificateDer::from(cert_bytes);
    let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_bytes));

    let provider = Arc::new(default_provider());
    let mut tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| format!("tls version: {e}"))?
        .with_no_client_auth()
        .with_single_cert(vec![cert_der], key_der)
        .map_err(|e| format!("tls cert: {e}"))?;
    tls.alpn_protocols = vec![ALPN_STREAM.to_vec(), ALPN_PAIR.to_vec()];
    tls.max_early_data_size = u32::MAX;

    let quic_tls = QuicServerConfig::try_from(tls).map_err(|e| format!("quic tls: {e}"))?;
    let mut server_cfg = ServerConfig::with_crypto(Arc::new(quic_tls));
    let mut transport = TransportConfig::default();
    transport.max_concurrent_bidi_streams(VarInt::from_u32(1));
    transport.max_concurrent_uni_streams(VarInt::from_u32(8));
    transport.datagram_receive_buffer_size(Some(256 * 1024));
    transport.datagram_send_buffer_size(512 * 1024);
    transport.initial_mtu(1350);
    transport.keep_alive_interval(Some(Duration::from_secs(5)));
    transport.max_idle_timeout(Some(
        Duration::from_secs(30)
            .try_into()
            .expect("valid idle timeout"),
    ));
    server_cfg.transport_config(Arc::new(transport));

    let endpoint = Endpoint::server(server_cfg, cfg.bind)
        .map_err(|e| format!("bind QUIC endpoint {}: {e}", cfg.bind))?;
    let local_addr = endpoint.local_addr().map_err(|e| e.to_string())?;

    let pin_hex = hex_lower(&store.host_pin());
    eprintln!(
        "stream-host-x11 listening on udp://{} (backend={}, display={}, encoder={}, host_id={}, pin={}, fec={}%, audio={})",
        local_addr,
        cfg.backend.name(),
        cfg.display_env,
        cfg.encoder.name(),
        format_uuid(&store.host_id()),
        &pin_hex[..16],
        cfg.fec_pct,
        cfg.enable_audio,
    );

    match query_host_displays(&cfg, &store.host_id()) {
        Ok(displays) => {
            for d in &displays {
                let hz = d.refresh_num as f64 / d.refresh_den.max(1) as f64;
                eprintln!(
                    "  display {}: {}x{} @ {:.1} Hz origin=({},{}) primary={}",
                    d.name, d.width, d.height, hz, d.origin_x, d.origin_y, d.primary
                );
            }
        }
        Err(e) => eprintln!("  warning: initial display query failed: {e}"),
    }

    let next_wire = Arc::new(AtomicU32::new(1));
    let cfg = Arc::new(cfg);

    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                eprintln!("stream-host-x11 shutting down...");
                endpoint.close(0u32.into(), b"shutdown");
                break;
            }
            incoming = endpoint.accept() => {
                let Some(incoming) = incoming else { break; };
                let store = store.clone();
                let cfg = cfg.clone();
                let next_wire = next_wire.clone();
                let port = local_addr.port();
                tokio::spawn(async move {
                    let remote = incoming.remote_address();
                    let Ok(connecting) = incoming.accept() else {
                        return;
                    };
                    match connecting.into_0rtt() {
                        Ok((conn, zero_rtt_accepted)) => {
                            if let Err(e) = handle_connection(
                                conn,
                                Some(zero_rtt_accepted),
                                store,
                                cfg,
                                port,
                                next_wire,
                            )
                            .await
                            {
                                eprintln!("[{remote}] 0-RTT session ended: {e}");
                            }
                        }
                        Err(connecting) => match connecting.await {
                            Ok(conn) => {
                                if let Err(e) = handle_connection(
                                    conn,
                                    None,
                                    store,
                                    cfg,
                                    port,
                                    next_wire,
                                )
                                .await
                                {
                                    eprintln!("[{remote}] session ended: {e}");
                                }
                            }
                            Err(e) => {
                                eprintln!("[{remote}] QUIC handshake failed: {e}");
                            }
                        },
                    }
                });
            }
        }
    }
    Ok(())
}

async fn handle_connection(
    conn: Connection,
    zero_rtt: Option<quinn::ZeroRttAccepted>,
    store: CredentialStore,
    cfg: Arc<HostConfig>,
    port: u16,
    next_wire: Arc<AtomicU32>,
) -> Result<(), String> {
    let hd = conn
        .handshake_data()
        .and_then(|d| d.downcast::<HandshakeData>().ok())
        .ok_or("missing TLS handshake data")?;
    let alpn = hd.protocol.unwrap_or_default();

    if alpn.as_slice() == ALPN_PAIR {
        return handle_pairing(conn, store).await;
    }
    if alpn.as_slice() == ALPN_STREAM {
        return handle_streaming(conn, zero_rtt, store, cfg, port, next_wire).await;
    }
    conn.close(0x1002u32.into(), b"unsupported ALPN");
    Err(format!("unsupported ALPN: {:?}", String::from_utf8_lossy(&alpn)))
}

async fn handle_pairing(conn: Connection, store: CredentialStore) -> Result<(), String> {
    let remote = conn.remote_address();
    let Ok((mut send, mut recv)) = conn.accept_bi().await else {
        // Route verification probes open a QUIC handshake and close cleanly without stream 0.
        return Ok(());
    };
    let wire = recv
        .read_to_end(4096)
        .await
        .map_err(|e| format!("pair read: {e}"))?;
    if !wire.starts_with(&PAIR_PREFACE) {
        conn.close(0x1001u32.into(), b"bad pair preface");
        return Err("bad pair preface".into());
    }
    let after = &wire[Lane::SIZE..];
    let proof_env = Envelope::decode(after).ok_or("malformed pair proof envelope")?;
    if proof_env.kind != KIND_CLIENT_PROOF || proof_env.correlation != 1 {
        return Err("unexpected pair proof header".into());
    }
    let proof_end = Envelope::SIZE + proof_env.payload_len as usize;
    if after.len() < proof_end + Envelope::SIZE {
        return Err("truncated pairing records".into());
    }
    let proof_body = &after[Envelope::SIZE..proof_end];
    let pair_rec = &after[proof_end..];
    let pair_env = Envelope::decode(pair_rec).ok_or("malformed pair request envelope")?;
    if pair_env.kind != KIND_PAIR
        || pair_env.correlation != 2
        || pair_rec.len() != Envelope::SIZE + pair_env.payload_len as usize
    {
        return Err("unexpected pair request header".into());
    }
    let pair_body = &pair_rec[Envelope::SIZE..];

    let mut pr = TlvReader(proof_body);
    let [ver] = pr.expect_scalar::<1>(1)?;
    if ver != 1 {
        return Err("unsupported proof version".into());
    }
    let [scheme] = pr.expect_scalar::<1>(2)?;
    if scheme != CREDENTIAL_SCHEME_P256 {
        return Err("unsupported credential scheme".into());
    }
    let spki = pr.expect_value(3, 0)?.to_vec();
    let admission_hash = pr.expect_scalar::<32>(4)?;
    let sig = pr.expect_value(5, 0)?;
    pr.finish()?;

    if sha256(pair_rec) != admission_hash {
        return Err("pairing admission hash mismatch".into());
    }

    let mut exporter = [0u8; 32];
    conn.export_keying_material(&mut exporter, EXPORTER_LABEL, &[])
        .map_err(|_| "TLS exporter failed")?;
    let host_id = store.host_id();
    let host_pin = store.host_pin();
    let transcript = pairing_proof_transcript(
        &exporter,
        &host_id,
        &host_pin,
        scheme,
        &spki,
        &admission_hash,
    );
    verify_p256_low_s(&spki, &transcript, sig)?;

    let mut rr = TlvReader(pair_body);
    let req_host = rr.expect_scalar::<16>(1)?;
    let req_token = rr.expect_scalar::<16>(2)?;
    let req_secret = rr.expect_scalar::<32>(3)?;
    let client_name = std::str::from_utf8(rr.expect_value(4, 0)?)
        .map_err(|_| "invalid client name UTF-8")?
        .to_owned();
    rr.finish()?;

    let mut resp = wrap_envelope(KIND_CLIENT_PROOF, FLAG_RESPONSE_OK, STATUS_OK, 1, &[]);
    if req_host != host_id {
        resp.extend(wrap_envelope(
            KIND_PAIR,
            FLAG_RESPONSE_ERR,
            STATUS_AUTH_OR_TOKEN_FAILED,
            2,
            &[],
        ));
        eprintln!("[{remote}] pairing rejected: host_id mismatch");
    } else {
        match store.redeem_invitation(&req_token, &req_secret, scheme, &spki, &client_name)? {
            Some(enrolled) => {
                let mut payload = Vec::with_capacity(120);
                put_scalar(&mut payload, 1, &enrolled.principal_id);
                put_scalar(&mut payload, 2, &host_id);
                put_scalar(&mut payload, 3, &enrolled.permissions.to_be_bytes());
                put_scalar(&mut payload, 4, &enrolled.epoch.to_be_bytes());
                put_scalar(&mut payload, 5, &enrolled.generation.to_be_bytes());
                put_scalar(&mut payload, 6, &[1u8]);
                resp.extend(wrap_envelope(
                    KIND_PAIR,
                    FLAG_RESPONSE_OK,
                    STATUS_OK,
                    2,
                    &payload,
                ));
                eprintln!(
                    "[{remote}] paired client '{}' principal={}",
                    client_name,
                    format_uuid(&enrolled.principal_id)
                );
            }
            None => {
                resp.extend(wrap_envelope(
                    KIND_PAIR,
                    FLAG_RESPONSE_ERR,
                    STATUS_AUTH_OR_TOKEN_FAILED,
                    2,
                    &[],
                ));
                eprintln!("[{remote}] pairing rejected: invalid/expired/used invitation");
            }
        }
    }

    send.write_all(&resp).await.map_err(|e| e.to_string())?;
    send.finish().map_err(|e| e.to_string())?;
    let _ = tokio::time::timeout(Duration::from_secs(2), conn.closed()).await;
    Ok(())
}

struct ActiveStream {
    session_id: [u8; 16],
    wire_id: u32,
    spec: VideoStreamSpec,
    stop: Arc<AtomicBool>,
    idr_notify: Arc<Notify>,
    video_task: Option<tokio::task::JoinHandle<()>>,
    audio_task: Option<tokio::task::JoinHandle<()>>,
    cursor_task: Option<tokio::task::JoinHandle<()>>,
    wayland_session: Option<Arc<WaylandSession>>,
}

impl ActiveStream {
    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.video_task.take() {
            t.abort();
        }
        if let Some(t) = self.audio_task.take() {
            t.abort();
        }
        if let Some(t) = self.cursor_task.take() {
            t.abort();
        }
        if let Some(wl) = self.wayland_session.take() {
            wl.release_all();
        }
    }
}

impl Drop for ActiveStream {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct PendingReplacement {
    replacement_id: [u8; 16],
    predecessor_session_id: [u8; 16],
    successor_session_id: [u8; 16],
    successor_wire_id: u32,
    successor_spec: VideoStreamSpec,
}

async fn handle_streaming(
    conn: Connection,
    zero_rtt: Option<quinn::ZeroRttAccepted>,
    store: CredentialStore,
    cfg: Arc<HostConfig>,
    port: u16,
    next_wire: Arc<AtomicU32>,
) -> Result<(), String> {
    let remote = conn.remote_address();
    let (mut send, mut recv) = conn
        .accept_bi()
        .await
        .map_err(|e| format!("accept control stream: {e}"))?;

    let mut preface = [0u8; Lane::SIZE];
    recv.read_exact(&mut preface)
        .await
        .map_err(|e| format!("read preface: {e}"))?;
    if preface != *CONTROL_PREFACE {
        conn.close(0x1001u32.into(), b"bad control preface");
        return Err("bad control preface".into());
    }

    let host_id = store.host_id();
    let host_pin = store.host_pin();
    let mut host_caps = CAP_REALTIME_INPUT
        | CAP_KEYBOARD
        | CAP_SCROLL
        | CAP_POINTER
        | CAP_VIDEO_RS_FEC
        | CAP_FRAME_SCOPED_SHARDS;
    if cfg.enable_audio {
        host_caps |= CAP_AUDIO | CAP_MICROPHONE;
    }

    let host_hello_bytes = HostHello {
        capabilities: host_caps,
        host_id,
        max_control_payload: MAX_CONTROL_PAYLOAD as u32,
        max_bulk_payload: 16_777_216,
    }
    .encode_cold_success()
    .map_err(|e| format!("encode host hello: {e:?}"))?;

    let (e1, p1) = read_env(&mut recv).await?;

    // If 0-RTT accepted and CLIENT_HELLO arrived first, validate syntax and immediately send
    // provisional 98-byte SERVER_HELLO before 1-RTT proof verification!
    let provisional_sent = if zero_rtt.is_some() && e1.kind == KIND_HELLO {
        let mut rec = e1.encode().to_vec();
        rec.extend_from_slice(&p1);
        decode_hello_request(&rec).map_err(|e| format!("bad early hello: {e:?}"))?;
        send.write_all(&host_hello_bytes[Envelope::SIZE..])
            .await
            .map_err(|e| format!("write provisional hello: {e}"))?;
        true
    } else {
        false
    };

    if let Some(zrtt) = zero_rtt {
        let _ = zrtt.await;
    }

    let (e2, p2) = read_env(&mut recv).await?;
    let ((proof_body, hello_record), client_caps) = match (e1.kind, e2.kind) {
        (KIND_CLIENT_PROOF, KIND_HELLO) => {
            let mut rec = e2.encode().to_vec();
            rec.extend_from_slice(&p2);
            let caps = decode_hello_request(&rec)
                .map_err(|e| format!("bad client hello: {e:?}"))?
                .capabilities;
            ((p1, rec), caps)
        }
        (KIND_HELLO, KIND_CLIENT_PROOF) => {
            let mut rec = e1.encode().to_vec();
            rec.extend_from_slice(&p1);
            let caps = decode_hello_request(&rec)
                .map_err(|e| format!("bad client hello: {e:?}"))?
                .capabilities;
            ((p2, rec), caps)
        }
        _ => {
            conn.close(0x1001u32.into(), b"invalid admission order");
            return Err("invalid admission record order".into());
        }
    };

    let mut pr = TlvReader(&proof_body);
    let [ver] = pr.expect_scalar::<1>(1)?;
    if ver != 1 {
        return Err("unsupported streaming proof version".into());
    }
    let principal_id = pr.expect_scalar::<16>(2)?;
    let epoch = u64::from_be_bytes(pr.expect_scalar::<8>(3)?);
    let obs_gen = u64::from_be_bytes(pr.expect_scalar::<8>(4)?);
    let adm_hash = pr.expect_scalar::<32>(5)?;
    let sig = pr.expect_value(6, 0)?;
    pr.finish()?;

    let hello_hash = sha256(&hello_record);
    if adm_hash != hello_hash {
        conn.close(0x1003u32.into(), b"hello hash mismatch");
        return Err("streaming hello hash mismatch".into());
    }

    let Some(client) = store.lookup_client(&principal_id) else {
        let err_env = wrap_envelope(
            KIND_CLIENT_PROOF,
            FLAG_RESPONSE_ERR,
            STATUS_AUTH_OR_TOKEN_FAILED,
            1,
            &[],
        );
        let _ = send.write_all(&err_env).await;
        conn.close(0x1003u32.into(), b"unknown principal");
        return Err(format!("rejected unknown principal {}", format_uuid(&principal_id)));
    };
    if epoch != client.epoch {
        let err_env = wrap_envelope(
            KIND_CLIENT_PROOF,
            FLAG_RESPONSE_ERR,
            STATUS_AUTH_OR_TOKEN_FAILED,
            1,
            &[],
        );
        let _ = send.write_all(&err_env).await;
        conn.close(0x1003u32.into(), b"epoch mismatch");
        return Err("credential epoch mismatch".into());
    }

    let mut exporter = [0u8; 32];
    conn.export_keying_material(&mut exporter, EXPORTER_LABEL, &[])
        .map_err(|_| "TLS exporter failed")?;
    let transcript = streaming_proof_transcript(
        &exporter,
        STREAMING_MINOR,
        &host_id,
        &host_pin,
        &principal_id,
        epoch,
        obs_gen,
        client.scheme,
        &client.spki,
        &hello_hash,
    );
    if let Err(e) = verify_p256_low_s(&client.spki, &transcript, sig) {
        let err_env = wrap_envelope(
            KIND_CLIENT_PROOF,
            FLAG_RESPONSE_ERR,
            STATUS_AUTH_OR_TOKEN_FAILED,
            1,
            &[],
        );
        let _ = send.write_all(&err_env).await;
        conn.close(0x1003u32.into(), b"bad signature");
        return Err(format!("client proof failed: {e}"));
    }

    if provisional_sent {
        send.write_all(&host_hello_bytes[..Envelope::SIZE])
            .await
            .map_err(|e| format!("write proof ack: {e}"))?;
    } else {
        send.write_all(&host_hello_bytes)
            .await
            .map_err(|e| format!("write cold hello: {e}"))?;
    }

    let negotiated_caps = client_caps & host_caps;
    let can_send_input = (client.permissions & SEND_INPUT) != 0;
    eprintln!(
        "[{remote}] admitted '{}' ({}) 0rtt={} caps=0x{:x} input={}",
        client.name,
        format_uuid(&client.principal_id),
        provisional_sent,
        negotiated_caps,
        can_send_input
    );

    // Control stream writer channel so async cursor notifications never interleave with RPC replies.
    let (ctrl_tx, mut ctrl_rx) = mpsc::channel::<Vec<u8>>(64);
    let writer_task = tokio::spawn(async move {
        while let Some(buf) = ctrl_rx.recv().await {
            if send.write_all(&buf).await.is_err() {
                break;
            }
        }
    });

    let active_wire = Arc::new(AtomicU32::new(0));
    let injector: Arc<Mutex<Option<InputBackend>>> = Arc::new(Mutex::new(None));

    // Optional microphone playback task
    let (mic_tx, mic_rx) = mpsc::channel::<Vec<u8>>(64);
    let mic_task = if cfg.enable_audio {
        Some(tokio::spawn(run_mic_receiver(mic_rx)))
    } else {
        drop(mic_rx);
        None
    };

    // Reliable input unidirectional stream acceptor
    let uni_conn = conn.clone();
    let uni_wire = active_wire.clone();
    let uni_inj = injector.clone();
    let uni_task = tokio::spawn(async move {
        while let Ok(mut uni) = uni_conn.accept_uni().await {
            let wire_ref = uni_wire.clone();
            let inj_ref = uni_inj.clone();
            tokio::spawn(async move {
                let mut lane_buf = [0u8; Lane::SIZE];
                if uni.read_exact(&mut lane_buf).await.is_err() {
                    return;
                }
                let Some(lane) = Lane::decode(&lane_buf) else {
                    return;
                };
                if lane.kind != RELIABLE_INPUT_LANE_KIND || lane.wire_id == 0 {
                    return;
                }
                loop {
                    let mut env_buf = [0u8; Envelope::SIZE];
                    if uni.read_exact(&mut env_buf).await.is_err() {
                        break;
                    }
                    let Some(env) = Envelope::decode(&env_buf) else {
                        break;
                    };
                    if env.payload_len as usize > 256 {
                        break;
                    }
                    let mut frame = Vec::with_capacity(Envelope::SIZE + env.payload_len as usize);
                    frame.extend_from_slice(&env_buf);
                    frame.resize(Envelope::SIZE + env.payload_len as usize, 0);
                    if uni.read_exact(&mut frame[Envelope::SIZE..]).await.is_err() {
                        break;
                    }
                    if !can_send_input || wire_ref.load(Ordering::Acquire) != lane.wire_id {
                        continue;
                    }
                    if let Some((_seq, edge)) = decode_reliable(&frame) {
                        if let Ok(mut guard) = inj_ref.lock() {
                            if let Some(inj) = guard.as_mut() {
                                apply_reliable_edge(inj, edge);
                            }
                        }
                    }
                }
            });
        }
    });

    // Datagram receiver for channel 5 (pointer motion) and channel 8 (microphone)
    let dg_conn = conn.clone();
    let dg_wire = active_wire.clone();
    let dg_inj = injector.clone();
    let dg_mic_tx = mic_tx.clone();
    let dg_task = tokio::spawn(async move {
        while let Ok(pkt) = dg_conn.read_datagram().await {
            let wire = dg_wire.load(Ordering::Acquire);
            if wire == 0 {
                continue;
            }
            match pkt.first().copied() {
                Some(5) if can_send_input => {
                    if let Some((_seq, motion)) = decode_motion(wire, &pkt) {
                        if let Motion::Pointer { x, y } = motion {
                            if let Ok(mut guard) = dg_inj.lock() {
                                if let Some(inj) = guard.as_mut() {
                                    inj.move_pointer(x, y);
                                }
                            }
                        }
                    }
                }
                Some(MICROPHONE_CHANNEL) => {
                    if let Ok(hdr) = DatagramHeader::decode(&pkt) {
                        if hdr.session_wire_id == wire && hdr.sequence != 0 && pkt.len() > HEADER_LEN {
                            let _ = dg_mic_tx.try_send(pkt[HEADER_LEN..].to_vec());
                        }
                    }
                }
                _ => {}
            }
        }
    });

    let mut catalog_rev: u64 = 1;
    let mut cached_displays: Vec<X11Display> =
        query_host_displays(&cfg, &host_id).unwrap_or_default();
    let mut ext_cursor_enabled = false;
    let mut active_stream: Option<ActiveStream> = None;
    let mut pending_rep: Option<PendingReplacement> = None;
    let mut saved_mode: Option<(String, u32, u32)> = None;

    // Main control RPC loop
    while let Ok((env, payload)) = read_env(&mut recv).await {
        if env.flags == FLAG_RESPONSE_OK && env.kind == KIND_PING {
            continue;
        }
        let reply = match env.kind {
            KIND_PING if env.flags == FLAG_REQUEST => {
                wrap_envelope(KIND_PING, FLAG_RESPONSE_OK, STATUS_OK, env.correlation, &payload)
            }
            KIND_HOST_INFO => {
                let avail: u32 = if active_stream.is_some() { 0 } else { 1 };
                let mut body = Vec::with_capacity(200);
                put_scalar(&mut body, 1, &host_id);
                put_scalar(&mut body, 2, cfg.host_name.as_bytes());
                put_scalar(&mut body, 3, env!("CARGO_PKG_VERSION").as_bytes());
                put_scalar(&mut body, 4, &port.to_be_bytes());
                put_scalar(&mut body, 5, &negotiated_caps.to_be_bytes());
                put_scalar(&mut body, 6, &1u32.to_be_bytes());
                put_scalar(&mut body, 7, &avail.to_be_bytes());
                put_scalar(&mut body, 8, &client.permissions.to_be_bytes());
                put_scalar(&mut body, 9, &client.generation.to_be_bytes());
                put_scalar(&mut body, 10, &[1u8]);
                wrap_envelope(KIND_HOST_INFO, FLAG_RESPONSE_OK, STATUS_OK, env.correlation, &body)
            }
            KIND_DISPLAY_LIST | KIND_DISPLAY_LIST_EXTENDED => {
                let selected_ext = if env.kind == KIND_DISPLAY_LIST_EXTENDED {
                    match parse_offered_extensions(&payload) {
                        Ok(offered) => offered & EXT_CURSOR,
                        Err(_) => {
                            let err = wrap_envelope(
                                env.kind,
                                FLAG_RESPONSE_ERR,
                                STATUS_INVALID,
                                env.correlation,
                                &[],
                            );
                            if ctrl_tx.send(err).await.is_err() {
                                break;
                            }
                            continue;
                        }
                    }
                } else {
                    0
                };
                ext_cursor_enabled = (selected_ext & EXT_CURSOR) != 0;

                if let Ok(fresh) = query_host_displays(&cfg, &host_id) {
                    if !displays_equal(&cached_displays, &fresh) {
                        catalog_rev += 1;
                        cached_displays = fresh;
                    }
                }
                let mut body = Vec::with_capacity(256);
                put_scalar(&mut body, 1, &catalog_rev.to_be_bytes());
                for d in &cached_displays {
                    let flags: u32 = (if d.primary { 1 } else { 0 }) | 4; // PRIMARY | ACTIVE
                    let mut rec = Vec::with_capacity(128);
                    put_scalar(&mut rec, 1, &d.id);
                    put_scalar(&mut rec, 2, d.name.as_bytes());
                    put_scalar(&mut rec, 3, &d.width.to_be_bytes());
                    put_scalar(&mut rec, 4, &d.height.to_be_bytes());
                    put_scalar(&mut rec, 5, &d.refresh_num.to_be_bytes());
                    put_scalar(&mut rec, 6, &d.refresh_den.to_be_bytes());
                    put_scalar(&mut rec, 7, &d.origin_x.to_be_bytes());
                    put_scalar(&mut rec, 8, &d.origin_y.to_be_bytes());
                    put_scalar(&mut rec, 9, &flags.to_be_bytes());
                    put_repeated(&mut body, 2, &rec);
                }
                if env.kind == KIND_DISPLAY_LIST_EXTENDED {
                    put_scalar(&mut body, 3, &selected_ext.to_be_bytes());
                }
                wrap_envelope(env.kind, FLAG_RESPONSE_OK, STATUS_OK, env.correlation, &body)
            }
            KIND_START => match parse_start_request(&payload, &cached_displays, &cfg, ext_cursor_enabled) {
                Ok(mut spec) => {
                    // Cleanly stop any prior stream on this connection if client re-starts.
                    if let Ok(mut guard) = injector.lock() {
                        *guard = None;
                    }
                    if let Some(mut old) = active_stream.take() {
                        old.shutdown();
                    }
                    let wire_id = next_wire.fetch_add(1, Ordering::Relaxed).max(1);
                    spec.wire_id = wire_id;
                    let session_id = random_uuid();
                    let body = build_start_proposal(session_id, &spec);

                    active_stream = Some(ActiveStream {
                        session_id,
                        wire_id,
                        spec,
                        stop: Arc::new(AtomicBool::new(false)),
                        idr_notify: Arc::new(Notify::new()),
                        video_task: None,
                        audio_task: None,
                        cursor_task: None,
                        wayland_session: None,
                    });
                    active_wire.store(wire_id, Ordering::Release);
                    wrap_envelope(KIND_START, FLAG_RESPONSE_OK, STATUS_OK, env.correlation, &body)
                }
                Err(status) => wrap_envelope(KIND_START, FLAG_RESPONSE_ERR, status, env.correlation, &[]),
            },
            KIND_READY => match parse_ready_payload(&payload) {
                Ok((sid, wire, shard)) => {
                    let matched = active_stream
                        .as_ref()
                        .is_some_and(|s| s.session_id == sid && s.wire_id == wire);
                    if !matched {
                        wrap_envelope(
                            KIND_READY,
                            FLAG_RESPONSE_ERR,
                            STATUS_NOT_FOUND,
                            env.correlation,
                            &[],
                        )
                    } else {
                        // Send READY ACK before launching media streams so client prepares decoders first.
                        let ack = wrap_envelope(
                            KIND_READY,
                            FLAG_RESPONSE_OK,
                            STATUS_OK,
                            env.correlation,
                            &[],
                        );
                        if ctrl_tx.send(ack).await.is_err() {
                            break;
                        }
                        if let Some(stream) = active_stream.as_mut() {
                            stream.spec.max_shard = shard.clamp(512, MAX_VIDEO_SHARD) & !15;
                            maybe_apply_display_mode(
                                &cfg,
                                &host_id,
                                &mut stream.spec,
                                &mut saved_mode,
                                &mut cached_displays,
                            )
                            .await;
                            launch_stream_tasks(
                                stream,
                                &conn,
                                &cfg,
                                ext_cursor_enabled,
                                &ctrl_tx,
                                &injector,
                                can_send_input,
                            )
                            .await;
                            eprintln!(
                                "[{remote}] streaming started wire={} {}x{}@{}fps {}kbps codec={} src={}x{} cursor={}",
                                stream.wire_id,
                                stream.spec.width,
                                stream.spec.height,
                                stream.spec.fps,
                                stream.spec.bitrate_kbps,
                                stream.spec.encoder.label(stream.spec.codec),
                                stream.spec.display.width,
                                stream.spec.display.height,
                                ext_cursor_enabled
                            );
                        }
                        continue;
                    }
                }
                Err(_) => wrap_envelope(
                    KIND_READY,
                    FLAG_RESPONSE_ERR,
                    STATUS_INVALID,
                    env.correlation,
                    &[],
                ),
            },
            KIND_PREPARE_REPLACEMENT => match parse_prepare_replacement(&payload) {
                Ok((pred_sid, _pred_wire, succ_start_raw)) => {
                    let is_pred_active = active_stream
                        .as_ref()
                        .is_some_and(|s| s.session_id == pred_sid);
                    if !is_pred_active {
                        wrap_envelope(
                            KIND_PREPARE_REPLACEMENT,
                            FLAG_RESPONSE_ERR,
                            STATUS_CONFLICT,
                            env.correlation,
                            &[],
                        )
                    } else {
                        match parse_start_request(
                            succ_start_raw,
                            &cached_displays,
                            &cfg,
                            ext_cursor_enabled,
                        ) {
                            Ok(mut spec) => {
                                let succ_wire = next_wire.fetch_add(1, Ordering::Relaxed).max(1);
                                spec.wire_id = succ_wire;
                                let succ_sid = random_uuid();
                                let rep_id = random_uuid();
                                let prop = build_start_proposal(succ_sid, &spec);
                                pending_rep = Some(PendingReplacement {
                                    replacement_id: rep_id,
                                    predecessor_session_id: pred_sid,
                                    successor_session_id: succ_sid,
                                    successor_wire_id: succ_wire,
                                    successor_spec: spec,
                                });
                                let mut body = Vec::with_capacity(prop.len() + 64);
                                put_scalar(&mut body, 1, &rep_id);
                                put_scalar(&mut body, 2, &prop);
                                put_scalar(&mut body, 3, &15_000u32.to_be_bytes());
                                wrap_envelope(
                                    KIND_PREPARE_REPLACEMENT,
                                    FLAG_RESPONSE_OK,
                                    STATUS_OK,
                                    env.correlation,
                                    &body,
                                )
                            }
                            Err(status) => wrap_envelope(
                                KIND_PREPARE_REPLACEMENT,
                                FLAG_RESPONSE_ERR,
                                status,
                                env.correlation,
                                &[],
                            ),
                        }
                    }
                }
                Err(_) => wrap_envelope(
                    KIND_PREPARE_REPLACEMENT,
                    FLAG_RESPONSE_ERR,
                    STATUS_INVALID,
                    env.correlation,
                    &[],
                ),
            },
            KIND_COMMIT_REPLACEMENT => match parse_commit_replacement(&payload) {
                Ok((rep_id, pred_sid, succ_ready_raw)) => {
                    let valid = pending_rep.as_ref().is_some_and(|p| {
                        p.replacement_id == rep_id
                            && p.predecessor_session_id == pred_sid
                            && active_stream
                                .as_ref()
                                .is_some_and(|s| s.session_id == pred_sid)
                    });
                    if !valid {
                        wrap_envelope(
                            KIND_COMMIT_REPLACEMENT,
                            FLAG_RESPONSE_ERR,
                            STATUS_CONFLICT,
                            env.correlation,
                            &[],
                        )
                    } else if let Ok((succ_sid, succ_wire, shard)) = parse_ready_payload(succ_ready_raw) {
                        let rep = pending_rep.take().unwrap();
                        if succ_sid != rep.successor_session_id || succ_wire != rep.successor_wire_id {
                            wrap_envelope(
                                KIND_COMMIT_REPLACEMENT,
                                FLAG_RESPONSE_ERR,
                                STATUS_CONFLICT,
                                env.correlation,
                                &[],
                            )
                        } else {
                            if let Ok(mut guard) = injector.lock() {
                                *guard = None;
                            }
                            if let Some(mut old) = active_stream.take() {
                                old.shutdown();
                            }
                            let mut spec = rep.successor_spec;
                            spec.max_shard = shard.clamp(512, MAX_VIDEO_SHARD) & !15;
                            let mut next_stream = ActiveStream {
                                session_id: succ_sid,
                                wire_id: succ_wire,
                                spec,
                                stop: Arc::new(AtomicBool::new(false)),
                                idr_notify: Arc::new(Notify::new()),
                                video_task: None,
                                audio_task: None,
                                cursor_task: None,
                                wayland_session: None,
                            };
                            active_wire.store(succ_wire, Ordering::Release);

                            let ack = wrap_envelope(
                                KIND_COMMIT_REPLACEMENT,
                                FLAG_RESPONSE_OK,
                                STATUS_OK,
                                env.correlation,
                                &[],
                            );
                            if ctrl_tx.send(ack).await.is_err() {
                                break;
                            }
                            maybe_apply_display_mode(
                                &cfg,
                                &host_id,
                                &mut next_stream.spec,
                                &mut saved_mode,
                                &mut cached_displays,
                            )
                            .await;
                            launch_stream_tasks(
                                &mut next_stream,
                                &conn,
                                &cfg,
                                ext_cursor_enabled,
                                &ctrl_tx,
                                &injector,
                                can_send_input,
                            )
                            .await;
                            eprintln!(
                                "[{remote}] seamless switch -> wire={} {}x{}@{}fps {}kbps src={}x{}",
                                next_stream.wire_id,
                                next_stream.spec.width,
                                next_stream.spec.height,
                                next_stream.spec.fps,
                                next_stream.spec.bitrate_kbps,
                                next_stream.spec.display.width,
                                next_stream.spec.display.height
                            );
                            active_stream = Some(next_stream);
                            continue;
                        }
                    } else {
                        wrap_envelope(
                            KIND_COMMIT_REPLACEMENT,
                            FLAG_RESPONSE_ERR,
                            STATUS_INVALID,
                            env.correlation,
                            &[],
                        )
                    }
                }
                Err(_) => wrap_envelope(
                    KIND_COMMIT_REPLACEMENT,
                    FLAG_RESPONSE_ERR,
                    STATUS_INVALID,
                    env.correlation,
                    &[],
                ),
            },
            KIND_CANCEL_REPLACEMENT => {
                pending_rep = None;
                wrap_envelope(
                    KIND_CANCEL_REPLACEMENT,
                    FLAG_RESPONSE_OK,
                    STATUS_OK,
                    env.correlation,
                    &[],
                )
            }
            KIND_REQUEST_IDR => {
                if let Some(stream) = active_stream.as_ref() {
                    eprintln!("[{remote}] REQUEST_IDR wire={}", stream.wire_id);
                    stream.idr_notify.notify_one();
                    let mut body = Vec::with_capacity(16);
                    put_scalar(&mut body, 1, &[1u8]);
                    wrap_envelope(
                        KIND_REQUEST_IDR,
                        FLAG_RESPONSE_OK,
                        STATUS_OK,
                        env.correlation,
                        &body,
                    )
                } else {
                    wrap_envelope(
                        KIND_REQUEST_IDR,
                        FLAG_RESPONSE_ERR,
                        STATUS_NOT_FOUND,
                        env.correlation,
                        &[],
                    )
                }
            }
            KIND_STOP => {
                let sid = parse_stop_session_id(&payload);
                if let (Ok(sid), Some(cur)) = (sid, active_stream.as_ref()) {
                    if cur.session_id == sid {
                        if let Some(mut old) = active_stream.take() {
                            old.shutdown();
                        }
                        pending_rep = None;
                        active_wire.store(0, Ordering::Release);
                        if let Ok(mut guard) = injector.lock() {
                            *guard = None;
                        }
                        if let Some((out, w, h)) = saved_mode.take() {
                            if set_output_mode(&cfg.display_env, &out, w, h) {
                                eprintln!("[{remote}] restored {out} -> {w}x{h}");
                            }
                        }
                        eprintln!("[{remote}] stream stopped cleanly");
                        wrap_envelope(KIND_STOP, FLAG_RESPONSE_OK, STATUS_OK, env.correlation, &[])
                    } else {
                        wrap_envelope(
                            KIND_STOP,
                            FLAG_RESPONSE_ERR,
                            STATUS_NOT_FOUND,
                            env.correlation,
                            &[],
                        )
                    }
                } else {
                    wrap_envelope(
                        KIND_STOP,
                        FLAG_RESPONSE_ERR,
                        STATUS_NOT_FOUND,
                        env.correlation,
                        &[],
                    )
                }
            }
            _ => wrap_envelope(
                env.kind,
                FLAG_RESPONSE_ERR,
                STATUS_UNSUPPORTED,
                env.correlation,
                &[],
            ),
        };

        if ctrl_tx.send(reply).await.is_err() {
            break;
        }
    }

    // Teardown: release all held keys/buttons and stop all background tasks cleanly.
    active_wire.store(0, Ordering::Release);
    if let Some(mut stream) = active_stream.take() {
        stream.shutdown();
    }
    if let Ok(mut guard) = injector.lock() {
        *guard = None;
    }
    if let Some((out, w, h)) = saved_mode.take() {
        if set_output_mode(&cfg.display_env, &out, w, h) {
            eprintln!("[{remote}] restored {out} -> {w}x{h}");
        }
    }
    uni_task.abort();
    dg_task.abort();
    drop(mic_tx);
    if let Some(t) = mic_task {
        t.abort();
    }
    drop(ctrl_tx);
    writer_task.abort();
    eprintln!("[{remote}] connection closed");
    Ok(())
}

async fn maybe_apply_display_mode(
    cfg: &HostConfig,
    host_id: &[u8; 16],
    spec: &mut VideoStreamSpec,
    saved_mode: &mut Option<(String, u32, u32)>,
    cached_displays: &mut Vec<X11Display>,
) {
    if !cfg.auto_mode || cfg.backend.is_wayland() {
        return;
    }
    if let Ok(fresh) = query_host_displays(cfg, host_id) {
        *cached_displays = fresh;
        if let Some(d) = cached_displays.iter().find(|d| d.id == spec.display.id) {
            spec.display = d.clone();
        }
    }
    let target_w = u32::from(spec.width);
    let target_h = u32::from(spec.height);
    if spec.display.width == target_w && spec.display.height == target_h {
        return;
    }
    if saved_mode.is_none() {
        *saved_mode = Some((
            spec.display.name.clone(),
            spec.display.width,
            spec.display.height,
        ));
    }
    if set_output_mode(&cfg.display_env, &spec.display.name, target_w, target_h) {
        tokio::time::sleep(Duration::from_millis(250)).await;
        if let Ok(fresh) = query_host_displays(cfg, host_id) {
            *cached_displays = fresh;
            if let Some(d) = cached_displays.iter().find(|d| d.id == spec.display.id) {
                spec.display = d.clone();
            }
        }
    }
}

async fn launch_stream_tasks(
    stream: &mut ActiveStream,
    conn: &Connection,
    cfg: &HostConfig,
    ext_cursor_enabled: bool,
    ctrl_tx: &mpsc::Sender<Vec<u8>>,
    injector: &Arc<Mutex<Option<InputBackend>>>,
    can_send_input: bool,
) {
    match cfg.backend {
        DisplayBackend::Wayland(wl_mode) => {
            let mailbox = FrameMailbox::new();
            let connector = stream.spec.display.name.clone();
            let state_dir = cfg.state_dir.clone();
            let fps = stream.spec.fps;
            let wire_id = stream.wire_id;
            let mb_clone = mailbox.clone();
            let cursor_tx = if ext_cursor_enabled {
                Some(ctrl_tx.clone())
            } else {
                None
            };
            let opened = tokio::task::spawn_blocking(move || {
                WaylandSession::open(
                    wl_mode,
                    &connector,
                    &state_dir,
                    ext_cursor_enabled,
                    fps,
                    wire_id,
                    mb_clone,
                    cursor_tx,
                )
            })
            .await;

            match opened {
                Ok(Ok(session)) => {
                    let sess = Arc::new(session);
                    if can_send_input {
                        if let Ok(mut guard) = injector.lock() {
                            *guard = Some(InputBackend::Wayland(sess.clone()));
                        }
                    }
                    stream.wayland_session = Some(sess);
                    stream.video_task = Some(tokio::spawn(run_video_sender(
                        conn.clone(),
                        stream.spec.clone(),
                        stream.stop.clone(),
                        stream.idr_notify.clone(),
                        Some(mailbox),
                    )));
                }
                Ok(Err(e)) => {
                    eprintln!("Wayland session open failed: {e}");
                }
                Err(e) => {
                    eprintln!("Wayland session open join error: {e}");
                }
            }
        }
        DisplayBackend::X11 => {
            if can_send_input {
                match X11InputInjector::connect(&cfg.display_env, &stream.spec.display) {
                    Ok(inj) => {
                        if let Ok(mut guard) = injector.lock() {
                            *guard = Some(InputBackend::X11(inj));
                        }
                    }
                    Err(e) => eprintln!("XTest injector unavailable: {e}"),
                }
            }

            stream.video_task = Some(tokio::spawn(run_video_sender(
                conn.clone(),
                stream.spec.clone(),
                stream.stop.clone(),
                stream.idr_notify.clone(),
                None,
            )));

            if ext_cursor_enabled {
                let display_env = cfg.display_env.clone();
                let display = stream.spec.display.clone();
                let wire_id = stream.wire_id;
                let stop = stream.stop.clone();
                let tx = ctrl_tx.clone();
                stream.cursor_task = Some(tokio::spawn(async move {
                    let Ok(mut tracker) = X11CursorTracker::connect(&display_env, &display) else {
                        return;
                    };
                    let mut ticker = tokio::time::interval(Duration::from_millis(33));
                    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                    while !stop.load(Ordering::Acquire) {
                        ticker.tick().await;
                        if let Some(payload) = tracker.poll_update(wire_id) {
                            let frame =
                                wrap_envelope(KIND_CURSOR_UPDATE, FLAG_NOTIFICATION, 0, 0, &payload);
                            if tx.try_send(frame).is_err() && tx.is_closed() {
                                break;
                            }
                        }
                    }
                }));
            }
        }
    }

    if cfg.enable_audio {
        stream.audio_task = Some(tokio::spawn(run_audio_sender(
            conn.clone(),
            stream.wire_id,
            stream.stop.clone(),
        )));
    }
}

fn apply_reliable_edge(inj: &mut InputBackend, edge: Edge) {
    match edge {
        Edge::Key {
            page,
            usage,
            pressed,
            ..
        } => inj.key(page, usage, pressed),
        Edge::Button {
            x,
            y,
            button,
            pressed,
        } => inj.pointer_button(x, y, button, pressed),
        Edge::Scroll {
            at,
            vertical,
            horizontal,
        } => inj.scroll(at, vertical, horizontal),
        Edge::Touch { .. } => {}
    }
}

// --- Protocol Helpers ---

fn random_uuid() -> [u8; 16] {
    let mut b = [0u8; 16];
    OsRng.fill_bytes(&mut b);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    b
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

fn displays_equal(a: &[X11Display], b: &[X11Display]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b.iter()).all(|(x, y)| {
            x.id == y.id
                && x.width == y.width
                && x.height == y.height
                && x.origin_x == y.origin_x
                && x.origin_y == y.origin_y
                && x.primary == y.primary
        })
}

async fn read_env(recv: &mut quinn::RecvStream) -> Result<(Envelope, Vec<u8>), String> {
    let mut hdr = [0u8; Envelope::SIZE];
    recv.read_exact(&mut hdr)
        .await
        .map_err(|e| format!("read env header: {e}"))?;
    let env = Envelope::decode(&hdr).ok_or("malformed SQM1 envelope")?;
    if env.payload_len as usize > MAX_CONTROL_PAYLOAD {
        return Err("control payload exceeds limit".into());
    }
    let mut body = vec![0u8; env.payload_len as usize];
    if !body.is_empty() {
        recv.read_exact(&mut body)
            .await
            .map_err(|e| format!("read env body: {e}"))?;
    }
    Ok((env, body))
}

fn put_tlv(out: &mut Vec<u8>, id: u16, flags: u16, value: &[u8]) {
    out.extend_from_slice(&id.to_be_bytes());
    out.extend_from_slice(&flags.to_be_bytes());
    out.extend_from_slice(&(value.len() as u32).to_be_bytes());
    out.extend_from_slice(value);
}

fn put_scalar(out: &mut Vec<u8>, id: u16, value: &[u8]) {
    put_tlv(out, id, 0, value);
}

fn put_repeated(out: &mut Vec<u8>, id: u16, value: &[u8]) {
    put_tlv(out, id, 1, value);
}

fn wrap_envelope(kind: u16, flags: u16, status: u32, correlation: u64, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(Envelope::SIZE + payload.len());
    out.extend_from_slice(
        &Envelope {
            kind,
            flags,
            payload_len: payload.len() as u32,
            status,
            correlation,
        }
        .encode(),
    );
    out.extend_from_slice(payload);
    out
}

struct TlvReader<'a>(&'a [u8]);

impl<'a> TlvReader<'a> {
    fn peek_id(&self) -> Option<u16> {
        let h = self.0.get(..2)?;
        Some(u16::from_be_bytes([h[0], h[1]]))
    }

    fn next_field(&mut self) -> Result<(u16, u16, &'a [u8]), String> {
        if self.0.len() < 8 {
            return Err("truncated TLV header".into());
        }
        let id = u16::from_be_bytes([self.0[0], self.0[1]]);
        let flags = u16::from_be_bytes([self.0[2], self.0[3]]);
        let len = u32::from_be_bytes([self.0[4], self.0[5], self.0[6], self.0[7]]) as usize;
        let rest = &self.0[8..];
        if rest.len() < len {
            return Err("truncated TLV value".into());
        }
        let (val, tail) = rest.split_at(len);
        self.0 = tail;
        Ok((id, flags, val))
    }

    fn expect_value(&mut self, expected_id: u16, expected_flags: u16) -> Result<&'a [u8], String> {
        let (id, flags, val) = self.next_field()?;
        if id != expected_id || flags != expected_flags {
            return Err(format!(
                "unexpected TLV ({id}, flags={flags}), expected ({expected_id}, flags={expected_flags})"
            ));
        }
        Ok(val)
    }

    fn expect_scalar<const N: usize>(&mut self, expected_id: u16) -> Result<[u8; N], String> {
        let v = self.expect_value(expected_id, 0)?;
        v.try_into()
            .map_err(|_| format!("TLV {expected_id} len {} != {N}", v.len()))
    }

    fn finish(self) -> Result<(), String> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err("trailing TLV bytes".into())
        }
    }
}

fn pairing_proof_transcript(
    exporter: &[u8; 32],
    host_id: &[u8; 16],
    host_pin: &[u8; 32],
    scheme: u8,
    client_spki: &[u8],
    admission_hash: &[u8; 32],
) -> [u8; 190] {
    let mut out = [0u8; 190];
    let mut pos = 0;
    let spki_hash = sha256(client_spki);
    let parts: [&[u8]; 8] = [
        b"Sunshine-Pairing-Proof-v1\x01",
        exporter,
        b"\x0fsunshine-pair/1\x01\x00\x01",
        host_id,
        host_pin,
        &[scheme],
        &spki_hash,
        admission_hash,
    ];
    for p in parts {
        out[pos..pos + p.len()].copy_from_slice(p);
        pos += p.len();
    }
    debug_assert_eq!(pos, 190);
    out
}

#[allow(clippy::too_many_arguments)]
fn streaming_proof_transcript(
    exporter: &[u8; 32],
    minor: u16,
    host_id: &[u8; 16],
    host_pin: &[u8; 32],
    principal_id: &[u8; 16],
    epoch: u64,
    observed_generation: u64,
    scheme: u8,
    client_spki: &[u8],
    hello_hash: &[u8; 32],
) -> [u8; 226] {
    let mut out = [0u8; 226];
    let mut pos = 0;
    let minor_be = minor.to_be_bytes();
    let epoch_be = epoch.to_be_bytes();
    let gen_be = observed_generation.to_be_bytes();
    let spki_hash = sha256(client_spki);
    let parts: [&[u8]; 12] = [
        b"Sunshine-Streaming-Proof-v1\x01",
        exporter,
        b"\x11sunshine-stream/1\x01",
        &minor_be,
        host_id,
        host_pin,
        principal_id,
        &epoch_be,
        &gen_be,
        &[scheme],
        &spki_hash,
        hello_hash,
    ];
    for p in parts {
        out[pos..pos + p.len()].copy_from_slice(p);
        pos += p.len();
    }
    debug_assert_eq!(pos, 226);
    out
}

fn parse_offered_extensions(payload: &[u8]) -> Result<u64, String> {
    let mut r = TlvReader(payload);
    let offered = u64::from_be_bytes(r.expect_scalar::<8>(1)?);
    r.finish()?;
    Ok(offered)
}

fn parse_start_request(
    payload: &[u8],
    displays: &[X11Display],
    cfg: &HostConfig,
    ext_cursor_enabled: bool,
) -> Result<VideoStreamSpec, u32> {
    let mut r = TlvReader(payload);
    let display_id = r.expect_scalar::<16>(1).map_err(|_| STATUS_INVALID)?;
    let _catalog_rev = u64::from_be_bytes(r.expect_scalar::<8>(2).map_err(|_| STATUS_INVALID)?);
    let req_w = u16::from_be_bytes(r.expect_scalar::<2>(3).map_err(|_| STATUS_INVALID)?);
    let req_h = u16::from_be_bytes(r.expect_scalar::<2>(4).map_err(|_| STATUS_INVALID)?);
    let fps_num = u32::from_be_bytes(r.expect_scalar::<4>(5).map_err(|_| STATUS_INVALID)?);
    let fps_den = u32::from_be_bytes(r.expect_scalar::<4>(6).map_err(|_| STATUS_INVALID)?);
    let bitrate_kbps = u32::from_be_bytes(r.expect_scalar::<4>(7).map_err(|_| STATUS_INVALID)?);
    let mut offered_codecs: Vec<u16> = Vec::with_capacity(4);
    while r.peek_id() == Some(8) {
        let raw = r.expect_value(8, 1).map_err(|_| STATUS_INVALID)?;
        let c = u16::from_be_bytes(raw.try_into().map_err(|_| STATUS_INVALID)?);
        if (c == CODEC_H264 || c == CODEC_HEVC) && !offered_codecs.contains(&c) {
            offered_codecs.push(c);
        }
    }
    let selected_codec = if cfg.encoder == VideoEncoder::Software && offered_codecs.contains(&CODEC_H264) {
        // Software x264 with sliced-threads=1 has sub-10ms zero-frame-buffer latency and ~7x lower
        // CPU load than software x265 (especially on ARM64 where distro libx265 is built noasm).
        Some(CODEC_H264)
    } else {
        offered_codecs.first().copied()
    };
    let [range] = r.expect_scalar::<1>(9).map_err(|_| STATUS_INVALID)?;
    let [chroma] = r.expect_scalar::<1>(10).map_err(|_| STATUS_INVALID)?;
    r.finish().map_err(|_| STATUS_INVALID)?;

    if range != 0 || chroma != 0 {
        return Err(STATUS_UNSUPPORTED_CONFIG);
    }
    let codec = selected_codec.ok_or(STATUS_UNSUPPORTED_CONFIG)?;
    let display = displays
        .iter()
        .find(|d| d.id == display_id)
        .or_else(|| displays.first())
        .cloned()
        .ok_or(STATUS_NOT_FOUND)?;

    let width = req_w.clamp(320, 3840) & !1;
    let height = req_h.clamp(240, 2160) & !1;
    let fps = if fps_den > 0 {
        (fps_num / fps_den).clamp(15, 60)
    } else {
        30
    };
    let bitrate_kbps = bitrate_kbps.clamp(500, 100_000);

    Ok(VideoStreamSpec {
        display_env: cfg.display_env.clone(),
        display,
        encoder: cfg.encoder,
        wire_id: 0,
        codec,
        width,
        height,
        fps,
        bitrate_kbps,
        max_shard: MAX_VIDEO_SHARD,
        fec_pct: cfg.fec_pct.min(25),
        enable_audio: cfg.enable_audio,
        draw_mouse: !ext_cursor_enabled,
    })
}

fn build_start_proposal(session_id: [u8; 16], spec: &VideoStreamSpec) -> Vec<u8> {
    let profile_idc: u16 = if spec.codec == CODEC_HEVC { 1 } else { 100 };
    let mut video = Vec::with_capacity(160);
    put_scalar(&mut video, 1, &spec.codec.to_be_bytes());
    put_scalar(&mut video, 2, &profile_idc.to_be_bytes());
    put_scalar(&mut video, 3, &[8u8]); // 8-bit SDR
    put_scalar(&mut video, 4, &[0u8]); // YUV420
    put_scalar(&mut video, 5, &[0u8]); // SDR
    put_scalar(&mut video, 6, &spec.width.to_be_bytes());
    put_scalar(&mut video, 7, &spec.height.to_be_bytes());
    put_scalar(&mut video, 8, &spec.fps.to_be_bytes());
    put_scalar(&mut video, 9, &1u32.to_be_bytes());
    put_scalar(&mut video, 10, &spec.bitrate_kbps.to_be_bytes());
    put_scalar(&mut video, 11, &[spec.fec_pct]);
    put_scalar(&mut video, 12, &1u32.to_be_bytes());
    put_scalar(&mut video, 13, &[0u8]);
    put_scalar(&mut video, 14, &[25u8]);

    let mut body = Vec::with_capacity(video.len() + 96);
    put_scalar(&mut body, 1, &session_id);
    put_scalar(&mut body, 2, &spec.wire_id.to_be_bytes());
    put_scalar(&mut body, 3, &1u32.to_be_bytes()); // media_epoch = 1
    put_scalar(&mut body, 4, &MAX_COMPLETE_DATAGRAM.to_be_bytes());
    put_scalar(&mut body, 5, &MAX_VIDEO_SHARD.to_be_bytes());
    put_scalar(&mut body, 6, &video);
    body
}

fn parse_ready_payload(payload: &[u8]) -> Result<([u8; 16], u32, u16), String> {
    let mut r = TlvReader(payload);
    let sid = r.expect_scalar::<16>(1)?;
    let wire = u32::from_be_bytes(r.expect_scalar::<4>(2)?);
    let _epoch = u32::from_be_bytes(r.expect_scalar::<4>(3)?);
    let _dg = u16::from_be_bytes(r.expect_scalar::<2>(4)?);
    let shard = u16::from_be_bytes(r.expect_scalar::<2>(5)?);
    let _max_au = u32::from_be_bytes(r.expect_scalar::<4>(6)?);
    r.finish()?;
    Ok((sid, wire, shard))
}

fn parse_prepare_replacement(payload: &[u8]) -> Result<([u8; 16], u32, &[u8]), String> {
    let mut r = TlvReader(payload);
    let pred_sid = r.expect_scalar::<16>(1)?;
    let pred_wire = u32::from_be_bytes(r.expect_scalar::<4>(2)?);
    let succ_start = r.expect_value(3, 0)?;
    r.finish()?;
    Ok((pred_sid, pred_wire, succ_start))
}

fn parse_commit_replacement(payload: &[u8]) -> Result<([u8; 16], [u8; 16], &[u8]), String> {
    let mut r = TlvReader(payload);
    let rep_id = r.expect_scalar::<16>(1)?;
    let pred_sid = r.expect_scalar::<16>(2)?;
    let succ_ready = r.expect_value(3, 0)?;
    r.finish()?;
    Ok((rep_id, pred_sid, succ_ready))
}

fn parse_stop_session_id(payload: &[u8]) -> Result<[u8; 16], String> {
    let mut r = TlvReader(payload);
    let sid = r.expect_scalar::<16>(1)?;
    r.finish()?;
    Ok(sid)
}
