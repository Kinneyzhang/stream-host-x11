//! Backend-agnostic QUIC v1 server implementing the `gegenbild/stream-*` v1 protocol:
//! - ALPN `sunshine-pair/1` (pairing admission + single-use invite redemption)
//! - ALPN `sunshine-stream/1` (cold 1-RTT PROOF_FIRST and 0-RTT HELLO_FIRST admission)
//! - Control stream 0 RPCs: PING, HOST_INFO, DISPLAY_LIST / EXTENDED (EXT_CURSOR, EXT_VIRTUAL_DISPLAY),
//!   START, READY, STOP, PREPARE/COMMIT/CANCEL_REPLACEMENT, REQUEST_IDR, CURSOR_UPDATE (0x0334)
//! - Reliable input uni streams (Lane 0x11) + ch 5 pointer/touch motion + ch 8 mic uplink
//! - Advisory `flock` state lock, live `revoke.sock` disconnect, same-principal takeover, dual-stack bind

use crate::creds::{
    CREDENTIAL_SCHEME_P256, CredentialStore, SEND_INPUT, format_uuid, parse_uuid_loose, sha256,
    verify_p256_low_s,
};
use crate::pipeline::{VideoStreamSpec, run_video_pipeline};
use quinn::crypto::rustls::{HandshakeData, QuicServerConfig};
use quinn::{Connection, Endpoint, EndpointConfig, ServerConfig, TransportConfig, VarInt};
use rand::RngCore;
use rand::rngs::OsRng;
use rustls::crypto::ring::default_provider;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use socket2::{Domain, Protocol, Socket, Type};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
#[cfg(feature = "audio")]
use stream_host_audio::{AudioConfig, run_audio_sender, run_mic_receiver};
use stream_host_core::{
    CursorSender, DisplayInfo, HostBackend, InputSink, TouchPhase, displays_equal,
};
use stream_host_encode::{EncoderPreference, FecMode, VideoEncoder};
use stream_wire::hello::{CONTROL_PREFACE, HostHello, STREAMING_MINOR, decode_hello_request};
use stream_wire::input::{Edge, Motion, TouchEdge, decode_motion, decode_reliable};
#[cfg(feature = "audio")]
use stream_wire::media::MICROPHONE_CHANNEL;
use stream_wire::reliable::{Envelope, Lane};
#[cfg(feature = "audio")]
use stream_wire::{DatagramHeader, HEADER_LEN};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::UnixListener;
use tokio::sync::{Notify, mpsc, watch};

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

const FLAG_REQUEST: u16 = 0;
const FLAG_RESPONSE_OK: u16 = 1;
const FLAG_RESPONSE_ERR: u16 = 3;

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

#[derive(Clone, Debug)]
pub struct ServerAudioConfig {
    pub enabled: bool,
    pub enable_mic: bool,
    pub local_audio: bool,
    pub audio_sink: Option<String>,
}

impl Default for ServerAudioConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            enable_mic: true,
            local_audio: false,
            audio_sink: None,
        }
    }
}

#[derive(Clone)]
pub struct HostConfig {
    pub bind: SocketAddr,
    pub host_name: String,
    pub fec_mode: FecMode,
    pub audio: ServerAudioConfig,
    pub encoder: EncoderPreference,
    pub render_device: Option<String>,
}

impl HostConfig {
    fn audio_active(&self) -> bool {
        self.audio.enabled && cfg!(feature = "audio")
    }

    fn mic_active(&self) -> bool {
        self.audio_active() && self.audio.enable_mic
    }

    #[cfg(feature = "audio")]
    fn to_audio_config(&self) -> AudioConfig {
        AudioConfig {
            enabled: self.audio.enabled,
            enable_mic: self.audio.enable_mic,
            local_audio: self.audio.local_audio,
            audio_sink: self.audio.audio_sink.clone(),
        }
    }
}

type ActiveRegistry = Arc<Mutex<HashMap<[u8; 16], Vec<(u64, Connection)>>>>;

struct RegistryGuard {
    registry: ActiveRegistry,
    principal_id: [u8; 16],
    conn_id: u64,
}

impl Drop for RegistryGuard {
    fn drop(&mut self) {
        if let Ok(mut map) = self.registry.lock() {
            if let Some(entries) = map.get_mut(&self.principal_id) {
                entries.retain(|(id, _)| *id != self.conn_id);
                if entries.is_empty() {
                    map.remove(&self.principal_id);
                }
            }
        }
    }
}

fn register_and_supersede(
    registry: &ActiveRegistry,
    principal_id: [u8; 16],
    conn_id: u64,
    conn: Connection,
) -> RegistryGuard {
    let superseded: Vec<Connection> = {
        let mut map = registry.lock().unwrap();
        let old = map
            .remove(&principal_id)
            .unwrap_or_default()
            .into_iter()
            .map(|(_, c)| c)
            .collect();
        map.insert(principal_id, vec![(conn_id, conn)]);
        old
    };
    for old_conn in superseded {
        old_conn.close(0x1005u32.into(), b"superseded");
    }
    RegistryGuard {
        registry: registry.clone(),
        principal_id,
        conn_id,
    }
}

fn disconnect_revoked(registry: &ActiveRegistry, principal_id: &[u8; 16]) -> usize {
    let conns: Vec<Connection> = {
        let mut map = registry.lock().unwrap();
        map.remove(principal_id)
            .unwrap_or_default()
            .into_iter()
            .map(|(_, c)| c)
            .collect()
    };
    let n = conns.len();
    for conn in conns {
        conn.close(0x1004u32.into(), b"revoked");
    }
    n
}

fn bind_udp_endpoint(server_cfg: ServerConfig, bind: SocketAddr) -> Result<Endpoint, String> {
    if let SocketAddr::V6(v6) = bind {
        if v6.ip().is_unspecified() {
            if let Ok(sock) = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP)) {
                let _ = sock.set_only_v6(false);
                if sock.set_nonblocking(true).is_ok() && sock.bind(&bind.into()).is_ok() {
                    let std_sock: std::net::UdpSocket = sock.into();
                    let runtime = quinn::default_runtime().ok_or("no async runtime for quinn")?;
                    return Endpoint::new(
                        EndpointConfig::default(),
                        Some(server_cfg),
                        std_sock,
                        runtime,
                    )
                    .map_err(|e| format!("init dual-stack QUIC endpoint {bind}: {e}"));
                }
            }
            let v4 = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), v6.port());
            eprintln!("IPv6 dual-stack bind unavailable on {bind}, falling back to {v4}");
            return Endpoint::server(server_cfg, v4)
                .map_err(|e| format!("bind QUIC endpoint {v4}: {e}"));
        }
    }
    Endpoint::server(server_cfg, bind).map_err(|e| format!("bind QUIC endpoint {bind}: {e}"))
}

struct SocketCleanup(PathBuf);
impl Drop for SocketCleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

pub struct RunningServer {
    pub local_addr: SocketAddr,
    shutdown_tx: watch::Sender<bool>,
    handle: tokio::task::JoinHandle<Result<(), String>>,
}

impl RunningServer {
    pub async fn shutdown(self) -> Result<(), String> {
        let _ = self.shutdown_tx.send(true);
        self.handle
            .await
            .map_err(|e| format!("server task join: {e}"))?
    }
}

/// Starts the QUIC server, acquires the state-dir `flock`, binds `<state_dir>/revoke.sock`,
/// and returns a `RunningServer` handle suitable for both CLI and integration tests.
pub async fn start_server(
    store: CredentialStore,
    cfg: HostConfig,
    backend: Arc<dyn HostBackend>,
) -> Result<RunningServer, String> {
    let state_lock = store.lock_server()?;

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

    let endpoint = bind_udp_endpoint(server_cfg, cfg.bind)?;
    let local_addr = endpoint.local_addr().map_err(|e| e.to_string())?;

    let pin_hex = hex_lower(&store.host_pin());
    eprintln!(
        "stream-host-linux listening on udp://{} (backend={}, encoder={}, host_id={}, pin={}, fec={}, audio={}, mic={})",
        local_addr,
        backend.name(),
        cfg.encoder.name(),
        format_uuid(&store.host_id()),
        &pin_hex[..16],
        cfg.fec_mode.describe(),
        cfg.audio_active(),
        cfg.mic_active(),
    );

    match backend.query_displays(&store.host_id()) {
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

    let registry: ActiveRegistry = Arc::new(Mutex::new(HashMap::new()));
    let revoke_sock_path = store.state_dir().join("revoke.sock");
    let _ = std::fs::remove_file(&revoke_sock_path);
    let revoke_listener = match UnixListener::bind(&revoke_sock_path) {
        Ok(l) => {
            let _ = std::fs::set_permissions(
                &revoke_sock_path,
                std::fs::Permissions::from_mode(0o600),
            );
            Some(l)
        }
        Err(e) => {
            eprintln!(
                "  warning: unable to bind {}: {e}",
                revoke_sock_path.display()
            );
            None
        }
    };

    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let next_wire = Arc::new(AtomicU32::new(1));
    let next_conn_id = Arc::new(AtomicU64::new(1));
    let cfg = Arc::new(cfg);

    let handle = tokio::spawn(async move {
        let _lock = state_lock;
        let _sock_guard = SocketCleanup(revoke_sock_path);

        let revoke_task = revoke_listener.map(|listener| {
            let reg = registry.clone();
            tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    let mut reader = BufReader::new(stream);
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.is_ok() {
                        if let Ok(pid) = parse_uuid_loose(&line) {
                            let kicked = disconnect_revoked(&reg, &pid);
                            eprintln!(
                                "live revoke: {} (closed {} active session(s))",
                                format_uuid(&pid),
                                kicked
                            );
                        }
                    }
                }
            })
        });

        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        eprintln!("stream-host-linux shutting down...");
                        endpoint.close(0u32.into(), b"shutdown");
                        break;
                    }
                }
                incoming = endpoint.accept() => {
                    let Some(incoming) = incoming else { break; };
                    let store = store.clone();
                    let cfg = cfg.clone();
                    let backend = backend.clone();
                    let registry = registry.clone();
                    let next_wire = next_wire.clone();
                    let conn_id = next_conn_id.fetch_add(1, Ordering::Relaxed);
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
                                    backend,
                                    registry,
                                    conn_id,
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
                                        backend,
                                        registry,
                                        conn_id,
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

        if let Some(t) = revoke_task {
            t.abort();
        }
        Ok(())
    });

    Ok(RunningServer {
        local_addr,
        shutdown_tx,
        handle,
    })
}

pub async fn run_server(
    store: CredentialStore,
    cfg: HostConfig,
    backend: Arc<dyn HostBackend>,
) -> Result<(), String> {
    let running = start_server(store, cfg, backend).await?;
    let _ = tokio::signal::ctrl_c().await;
    running.shutdown().await
}

#[allow(clippy::too_many_arguments)]
async fn handle_connection(
    conn: Connection,
    zero_rtt: Option<quinn::ZeroRttAccepted>,
    store: CredentialStore,
    cfg: Arc<HostConfig>,
    backend: Arc<dyn HostBackend>,
    registry: ActiveRegistry,
    conn_id: u64,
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
        return handle_streaming(
            conn, zero_rtt, store, cfg, backend, registry, conn_id, port, next_wire,
        )
        .await;
    }
    conn.close(0x1002u32.into(), b"unsupported ALPN");
    Err(format!(
        "unsupported ALPN: {:?}",
        String::from_utf8_lossy(&alpn)
    ))
}

async fn handle_pairing(conn: Connection, store: CredentialStore) -> Result<(), String> {
    let remote = conn.remote_address();
    let Ok((mut send, mut recv)) = conn.accept_bi().await else {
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
    capture_guard: Option<Box<dyn Send + Sync>>,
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
        drop(self.capture_guard.take());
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

fn clear_injector(injector: &Arc<Mutex<Option<Arc<dyn InputSink>>>>) {
    if let Ok(mut guard) = injector.lock() {
        if let Some(old) = guard.take() {
            old.release_all();
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_streaming(
    conn: Connection,
    zero_rtt: Option<quinn::ZeroRttAccepted>,
    store: CredentialStore,
    cfg: Arc<HostConfig>,
    backend: Arc<dyn HostBackend>,
    registry: ActiveRegistry,
    conn_id: u64,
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
    let audio_active = cfg.audio_active();
    let mic_active = cfg.mic_active();
    let mut host_caps = CAP_REALTIME_INPUT
        | CAP_KEYBOARD
        | CAP_SCROLL
        | CAP_POINTER
        | CAP_VIDEO_RS_FEC
        | CAP_FRAME_SCOPED_SHARDS;
    if audio_active {
        host_caps |= CAP_AUDIO;
    }
    if mic_active {
        host_caps |= CAP_MICROPHONE;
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
        return Err(format!(
            "rejected unknown principal {}",
            format_uuid(&principal_id)
        ));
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

    // Same-principal reconnect takeover: immediately supersede any stale connection from this client.
    let _reg_guard = register_and_supersede(&registry, principal_id, conn_id, conn.clone());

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

    let (ctrl_tx, mut ctrl_rx) = mpsc::channel::<Vec<u8>>(64);
    let writer_task = tokio::spawn(async move {
        while let Some(buf) = ctrl_rx.recv().await {
            if send.write_all(&buf).await.is_err() {
                break;
            }
        }
    });

    let active_wire = Arc::new(AtomicU32::new(0));
    let injector: Arc<Mutex<Option<Arc<dyn InputSink>>>> = Arc::new(Mutex::new(None));

    #[cfg(feature = "audio")]
    let (mic_tx, mic_task) = {
        let (tx, rx) = mpsc::channel::<Vec<u8>>(64);
        let task = if mic_active && can_send_input {
            Some(tokio::spawn(run_mic_receiver(rx)))
        } else {
            drop(rx);
            None
        };
        (Some(tx), task)
    };
    #[cfg(not(feature = "audio"))]
    let (mic_tx, mic_task): (Option<mpsc::Sender<Vec<u8>>>, Option<tokio::task::JoinHandle<()>>) =
        (None, None);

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
                        let inj = inj_ref.lock().ok().and_then(|g| g.clone());
                        if let Some(inj) = inj {
                            apply_reliable_edge(inj.as_ref(), edge);
                        }
                    }
                }
            });
        }
    });

    let dg_conn = conn.clone();
    let dg_wire = active_wire.clone();
    let dg_inj = injector.clone();
    #[cfg(feature = "audio")]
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
                        let inj = dg_inj.lock().ok().and_then(|g| g.clone());
                        if let Some(inj) = inj {
                            match motion {
                                Motion::Pointer { x, y } => inj.move_pointer(x, y),
                                Motion::Touch { contact, sample } => {
                                    inj.touch(contact, TouchPhase::Move, sample.x, sample.y);
                                }
                            }
                        }
                    }
                }
                #[cfg(feature = "audio")]
                Some(MICROPHONE_CHANNEL) if mic_active && can_send_input => {
                    if let (Some(tx), Ok(hdr)) = (&dg_mic_tx, DatagramHeader::decode(&pkt)) {
                        if hdr.session_wire_id == wire
                            && hdr.sequence != 0
                            && pkt.len() > HEADER_LEN
                        {
                            let _ = tx.try_send(pkt[HEADER_LEN..].to_vec());
                        }
                    }
                }
                _ => {}
            }
        }
    });

    let mut catalog_rev: u64 = 1;
    let mut cached_displays: Vec<DisplayInfo> =
        backend.query_displays(&host_id).unwrap_or_default();
    let mut ext_cursor_enabled = false;
    let mut active_stream: Option<ActiveStream> = None;
    let mut pending_rep: Option<PendingReplacement> = None;
    let mut saved_mode: Option<(String, u32, u32)> = None;

    while let Ok((env, payload)) = read_env(&mut recv).await {
        if env.flags == FLAG_RESPONSE_OK && env.kind == KIND_PING {
            continue;
        }
        let reply = match env.kind {
            KIND_PING if env.flags == FLAG_REQUEST => wrap_envelope(
                KIND_PING,
                FLAG_RESPONSE_OK,
                STATUS_OK,
                env.correlation,
                &payload,
            ),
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
                wrap_envelope(
                    KIND_HOST_INFO,
                    FLAG_RESPONSE_OK,
                    STATUS_OK,
                    env.correlation,
                    &body,
                )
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

                if let Ok(fresh) = backend.query_displays(&host_id) {
                    if !displays_equal(&cached_displays, &fresh) {
                        catalog_rev += 1;
                        cached_displays = fresh;
                    }
                }
                let mut body = Vec::with_capacity(256);
                put_scalar(&mut body, 1, &catalog_rev.to_be_bytes());
                for d in &cached_displays {
                    let flags: u32 = (if d.primary { 1 } else { 0 }) | 4;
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
            KIND_START => {
                match parse_start_request(&payload, &cached_displays, &cfg, ext_cursor_enabled) {
                    Ok(mut spec) => {
                        clear_injector(&injector);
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
                            capture_guard: None,
                        });
                        active_wire.store(wire_id, Ordering::Release);
                        wrap_envelope(
                            KIND_START,
                            FLAG_RESPONSE_OK,
                            STATUS_OK,
                            env.correlation,
                            &body,
                        )
                    }
                    Err(status) => {
                        wrap_envelope(KIND_START, FLAG_RESPONSE_ERR, status, env.correlation, &[])
                    }
                }
            }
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
                                &backend,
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
                                &backend,
                                ext_cursor_enabled,
                                &ctrl_tx,
                                &injector,
                                can_send_input,
                            )
                            .await;
                            eprintln!(
                                "[{remote}] streaming started wire={} {}x{}@{}fps {}kbps codec={} src={}x{} cursor={} fec={}",
                                stream.wire_id,
                                stream.spec.width,
                                stream.spec.height,
                                stream.spec.fps,
                                stream.spec.bitrate_kbps,
                                stream.spec.encoder.label(stream.spec.codec),
                                stream.spec.display.width,
                                stream.spec.display.height,
                                ext_cursor_enabled,
                                stream.spec.fec_mode.describe(),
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
                    } else if let Ok((succ_sid, succ_wire, shard)) =
                        parse_ready_payload(succ_ready_raw)
                    {
                        let rep = pending_rep.take().unwrap();
                        if succ_sid != rep.successor_session_id
                            || succ_wire != rep.successor_wire_id
                        {
                            wrap_envelope(
                                KIND_COMMIT_REPLACEMENT,
                                FLAG_RESPONSE_ERR,
                                STATUS_CONFLICT,
                                env.correlation,
                                &[],
                            )
                        } else {
                            clear_injector(&injector);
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
                                capture_guard: None,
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
                                &backend,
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
                                &backend,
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
                        clear_injector(&injector);
                        if let Some(mut old) = active_stream.take() {
                            old.shutdown();
                        }
                        pending_rep = None;
                        active_wire.store(0, Ordering::Release);
                        if let Some((out, w, h)) = saved_mode.take() {
                            backend.restore_display_mode(&out, w, h);
                            eprintln!("[{remote}] restored {out} -> {w}x{h}");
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

    active_wire.store(0, Ordering::Release);
    clear_injector(&injector);
    if let Some(mut stream) = active_stream.take() {
        stream.shutdown();
    }
    if let Some((out, w, h)) = saved_mode.take() {
        backend.restore_display_mode(&out, w, h);
        eprintln!("[{remote}] restored {out} -> {w}x{h}");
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
    backend: &Arc<dyn HostBackend>,
    host_id: &[u8; 16],
    spec: &mut VideoStreamSpec,
    saved_mode: &mut Option<(String, u32, u32)>,
    cached_displays: &mut Vec<DisplayInfo>,
) {
    if let Ok(fresh) = backend.query_displays(host_id) {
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
    let b = backend.clone();
    let disp = spec.display.clone();
    let applied =
        tokio::task::spawn_blocking(move || b.prepare_display_mode(&disp, target_w, target_h))
            .await
            .ok()
            .flatten();
    if let Some(prev) = applied {
        if saved_mode.is_none() {
            *saved_mode = Some(prev);
        }
        if let Ok(fresh) = backend.query_displays(host_id) {
            *cached_displays = fresh;
            if let Some(d) = cached_displays.iter().find(|d| d.id == spec.display.id) {
                spec.display = d.clone();
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn launch_stream_tasks(
    stream: &mut ActiveStream,
    conn: &Connection,
    cfg: &HostConfig,
    backend: &Arc<dyn HostBackend>,
    ext_cursor_enabled: bool,
    ctrl_tx: &mpsc::Sender<Vec<u8>>,
    injector: &Arc<Mutex<Option<Arc<dyn InputSink>>>>,
    can_send_input: bool,
) {
    // Defer cursor notifications emitted synchronously inside `open_capture` until after
    // `injector` is installed, so clients acting on initial stream readiness never race input setup.
    let pending_cursors: Arc<Mutex<Option<Vec<Vec<u8>>>>> =
        Arc::new(Mutex::new(Some(Vec::new())));
    let cursor_tx: Option<CursorSender> = if ext_cursor_enabled {
        let tx = ctrl_tx.clone();
        let pending = pending_cursors.clone();
        Some(Arc::new(move |frame: Vec<u8>| {
            if let Ok(mut guard) = pending.lock() {
                if let Some(buf) = guard.as_mut() {
                    buf.push(frame);
                    return;
                }
            }
            let _ = tx.try_send(frame);
        }))
    } else {
        None
    };

    let b = backend.clone();
    let disp = stream.spec.display.clone();
    let wire_id = stream.wire_id;
    let fps = stream.spec.fps;
    let opened = tokio::task::spawn_blocking(move || {
        b.open_capture(
            &disp,
            wire_id,
            fps,
            ext_cursor_enabled,
            can_send_input,
            cursor_tx,
        )
    })
    .await;

    match opened {
        Ok(Ok(handle)) => {
            if let Some(inp) = handle.input {
                if let Ok(mut guard) = injector.lock() {
                    *guard = Some(inp);
                }
            }
            if let Some(buf) = pending_cursors.lock().ok().and_then(|mut g| g.take()) {
                for frame in buf {
                    let _ = ctrl_tx.try_send(frame);
                }
            }
            stream.capture_guard = Some(handle._guard);
            stream.video_task = Some(tokio::spawn(run_video_pipeline(
                conn.clone(),
                stream.spec.clone(),
                handle.mailbox,
                handle.event_driven,
                stream.stop.clone(),
                stream.idr_notify.clone(),
            )));
        }
        Ok(Err(e)) => {
            eprintln!("backend '{}' open_capture failed: {e}", backend.name());
        }
        Err(e) => {
            eprintln!("backend '{}' open_capture join error: {e}", backend.name());
        }
    }

    #[cfg(feature = "audio")]
    if cfg.audio_active() {
        stream.audio_task = Some(tokio::spawn(run_audio_sender(
            conn.clone(),
            stream.wire_id,
            cfg.to_audio_config(),
            stream.stop.clone(),
        )));
    }
    #[cfg(not(feature = "audio"))]
    let _ = cfg;
}

fn apply_reliable_edge(inj: &dyn InputSink, edge: Edge) {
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
        Edge::Touch {
            contact,
            phase,
            sample,
        } => {
            let mapped = match phase {
                TouchEdge::Down => TouchPhase::Down,
                TouchEdge::Up => TouchPhase::Up,
                TouchEdge::Cancel => TouchPhase::Cancel,
            };
            inj.touch(contact, mapped, sample.x, sample.y);
        }
    }
}

fn select_codec_and_encoder(
    offered: &[u16],
    pref: EncoderPreference,
    render_device: Option<&str>,
) -> Option<(u16, VideoEncoder)> {
    if offered.is_empty() {
        return None;
    }
    match pref {
        EncoderPreference::Auto => {
            for &c in offered {
                let resolved = pref.resolve_for_codec(c, render_device);
                if resolved != VideoEncoder::Software {
                    return Some((c, resolved));
                }
            }
            if offered.contains(&CODEC_H264) {
                Some((CODEC_H264, VideoEncoder::Software))
            } else {
                Some((offered[0], VideoEncoder::Software))
            }
        }
        EncoderPreference::Software => {
            if offered.contains(&CODEC_H264) {
                Some((CODEC_H264, VideoEncoder::Software))
            } else {
                Some((offered[0], VideoEncoder::Software))
            }
        }
        explicit => {
            let enc = explicit.resolve_for_codec(offered[0], render_device);
            Some((offered[0], enc))
        }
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
    displays: &[DisplayInfo],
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
    let [range] = r.expect_scalar::<1>(9).map_err(|_| STATUS_INVALID)?;
    let [chroma] = r.expect_scalar::<1>(10).map_err(|_| STATUS_INVALID)?;
    r.finish().map_err(|_| STATUS_INVALID)?;

    if range != 0 || chroma != 0 {
        return Err(STATUS_UNSUPPORTED_CONFIG);
    }
    let (codec, encoder) =
        select_codec_and_encoder(&offered_codecs, cfg.encoder, cfg.render_device.as_deref())
            .ok_or(STATUS_UNSUPPORTED_CONFIG)?;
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
        display,
        encoder,
        render_device: cfg.render_device.clone(),
        wire_id: 0,
        codec,
        width,
        height,
        fps,
        bitrate_kbps,
        max_shard: MAX_VIDEO_SHARD,
        fec_mode: cfg.fec_mode,
        enable_audio: cfg.audio_active(),
        draw_mouse: !ext_cursor_enabled,
    })
}

fn build_start_proposal(session_id: [u8; 16], spec: &VideoStreamSpec) -> Vec<u8> {
    let profile_idc: u16 = if spec.codec == CODEC_HEVC { 1 } else { 100 };
    let mut video = Vec::with_capacity(160);
    put_scalar(&mut video, 1, &spec.codec.to_be_bytes());
    put_scalar(&mut video, 2, &profile_idc.to_be_bytes());
    put_scalar(&mut video, 3, &[8u8]);
    put_scalar(&mut video, 4, &[0u8]);
    put_scalar(&mut video, 5, &[0u8]);
    put_scalar(&mut video, 6, &spec.width.to_be_bytes());
    put_scalar(&mut video, 7, &spec.height.to_be_bytes());
    put_scalar(&mut video, 8, &spec.fps.to_be_bytes());
    put_scalar(&mut video, 9, &1u32.to_be_bytes());
    put_scalar(&mut video, 10, &spec.bitrate_kbps.to_be_bytes());
    put_scalar(&mut video, 11, &[spec.fec_mode.initial_pct()]);
    put_scalar(&mut video, 12, &1u32.to_be_bytes());
    put_scalar(&mut video, 13, &[0u8]);
    put_scalar(&mut video, 14, &[spec.fec_mode.max_pct().max(15)]);

    let mut body = Vec::with_capacity(video.len() + 96);
    put_scalar(&mut body, 1, &session_id);
    put_scalar(&mut body, 2, &spec.wire_id.to_be_bytes());
    put_scalar(&mut body, 3, &1u32.to_be_bytes());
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
