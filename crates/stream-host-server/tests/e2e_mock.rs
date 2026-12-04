//! Layer-1 hardware-free end-to-end integration tests for `stream-host-server`.
//! Uses a synthetic `MockBackend` implementing `HostBackend` + `InputSink` over real loopback QUIC:
//! - State-dir advisory `flock` prevents concurrent servers sharing one state directory
//! - Pairing admission (`sunshine-pair/1`) + single-use invite rejection
//! - Streaming admission (`sunshine-stream/1`), `HOST_INFO`, `DISPLAY_LIST_EXTENDED (EXT_CURSOR)`
//! - `START` / `READY`, reliable `Key`/`Button`/`Scroll`/`Touch`, datagram `Pointer`/`Touch` motion
//! - Real in-process `libx264` + `VideoPacketizer` + RS-FEC shard recovery on Linux
//! - Same-principal reconnect takeover (`0x1005`) and live `revoke.sock` instant disconnect (`0x1004`)

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use p256::ecdsa::{Signature, SigningKey, signature::Signer};
use p256::pkcs8::EncodePublicKey;
use quinn::crypto::rustls::QuicClientConfig;
use quinn::{ClientConfig, Connection, Endpoint, TransportConfig};
use rand::rngs::OsRng;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::ring::default_provider;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use stream_host_core::{
    CaptureHandle, CapturedFrame, CursorFrame, CursorSender, DisplayInfo, FrameMailbox,
    HostBackend, InputSink, TouchPhase, encode_cursor_notification, stable_display_id,
};
use stream_host_encode::{EncoderPreference, FecMode};
use stream_host_server::creds::{sha256, spki_pin_from_cert_der};
use stream_host_server::{
    CredentialStore, HostConfig, ServerAudioConfig, notify_live_revoke, start_server,
};
use stream_wire::hello::{CONTROL_PREFACE, ClientHello, STREAMING_MINOR};
use stream_wire::reliable::{Envelope, Lane};
use stream_wire::{DatagramHeader, HEADER_LEN};

const ALPN_PAIR: &[u8] = b"sunshine-pair/1";
const ALPN_STREAM: &[u8] = b"sunshine-stream/1";
const EXPORTER_LABEL: &[u8] = b"EXPORTER-Sunshine-Client-Auth-v1";

#[derive(Debug, PartialEq, Eq)]
enum RecordedInput {
    Pointer(u16, u16),
    Button(u16, u16, u8, bool),
    Scroll(Option<(u16, u16)>, i16, i16),
    Key(u16, u16, bool),
    Touch(u32, TouchPhase, u16, u16),
    ReleaseAll,
}

struct MockInput {
    log: Arc<Mutex<Vec<RecordedInput>>>,
}

impl InputSink for MockInput {
    fn move_pointer(&self, nx: u16, ny: u16) {
        self.log.lock().unwrap().push(RecordedInput::Pointer(nx, ny));
    }
    fn pointer_button(&self, nx: u16, ny: u16, proto_button: u8, pressed: bool) {
        self.log
            .lock()
            .unwrap()
            .push(RecordedInput::Button(nx, ny, proto_button, pressed));
    }
    fn scroll(&self, at: Option<(u16, u16)>, vertical: i16, horizontal: i16) {
        self.log
            .lock()
            .unwrap()
            .push(RecordedInput::Scroll(at, vertical, horizontal));
    }
    fn key(&self, usage_page: u16, usage: u16, pressed: bool) {
        self.log
            .lock()
            .unwrap()
            .push(RecordedInput::Key(usage_page, usage, pressed));
    }
    fn touch(&self, contact: u32, phase: TouchPhase, nx: u16, ny: u16) {
        self.log
            .lock()
            .unwrap()
            .push(RecordedInput::Touch(contact, phase, nx, ny));
    }
    fn release_all(&self) {
        self.log.lock().unwrap().push(RecordedInput::ReleaseAll);
    }
}

struct MockGuard {
    stop: Arc<AtomicBool>,
    mailbox: Arc<FrameMailbox>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for MockGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.mailbox.close();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

struct MockBackend {
    input_log: Arc<Mutex<Vec<RecordedInput>>>,
}

impl MockBackend {
    fn new() -> Self {
        Self {
            input_log: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

impl HostBackend for MockBackend {
    fn name(&self) -> &'static str {
        "mock"
    }

    fn supports_touch(&self) -> bool {
        true
    }

    fn query_displays(&self, host_id: &[u8; 16]) -> Result<Vec<DisplayInfo>, String> {
        Ok(vec![
            DisplayInfo {
                id: stable_display_id(host_id, "Mock-Primary"),
                name: "Mock-Primary".into(),
                width: 640,
                height: 360,
                refresh_num: 60,
                refresh_den: 1,
                origin_x: 0,
                origin_y: 0,
                primary: true,
            },
            DisplayInfo {
                id: stable_display_id(host_id, "Mock-Secondary"),
                name: "Mock-Secondary".into(),
                width: 1280,
                height: 720,
                refresh_num: 60,
                refresh_den: 1,
                origin_x: 640,
                origin_y: 0,
                primary: false,
            },
        ])
    }

    fn open_capture(
        &self,
        display: &DisplayInfo,
        wire_id: u32,
        target_fps: u32,
        ext_cursor: bool,
        can_send_input: bool,
        cursor_tx: Option<CursorSender>,
    ) -> Result<CaptureHandle, String> {
        let mailbox = FrameMailbox::new();
        let stop = Arc::new(AtomicBool::new(false));
        let w = display.width;
        let h = display.height;
        let mb = mailbox.clone();
        let st = stop.clone();

        if ext_cursor {
            if let Some(tx) = cursor_tx {
                let frame = encode_cursor_notification(&CursorFrame {
                    wire_id,
                    src_w: w,
                    src_h: h,
                    x: 100,
                    y: 120,
                    bitmap: None,
                });
                tx(frame);
            }
        }

        let thread = std::thread::spawn(move || {
            let stride = (w as usize) * 4;
            let len = stride * (h as usize);
            let step = Duration::from_millis((1000 / target_fps.max(1)).max(10) as u64);
            let mut n: u8 = 0;
            while !st.load(Ordering::Acquire) {
                let mut buf = mb.take_recycle_buf(len);
                for (i, chunk) in buf.chunks_exact_mut(4).enumerate() {
                    let x = (i % w as usize) as u8;
                    chunk[0] = x.wrapping_add(n);
                    chunk[1] = n.wrapping_mul(3);
                    chunk[2] = 255u8.wrapping_sub(x);
                    chunk[3] = 255;
                }
                n = n.wrapping_add(5);
                mb.publish(CapturedFrame {
                    bgra: buf,
                    width: w,
                    height: h,
                    stride,
                    capture_us: 100,
                    captured_at: Instant::now(),
                    force_idr: false,
                });
                std::thread::sleep(step);
            }
        });

        let input: Option<Arc<dyn InputSink>> = if can_send_input {
            Some(Arc::new(MockInput {
                log: self.input_log.clone(),
            }))
        } else {
            None
        };

        Ok(CaptureHandle {
            mailbox: mailbox.clone(),
            event_driven: false,
            input,
            _guard: Box::new(MockGuard {
                stop,
                mailbox,
                thread: Some(thread),
            }),
        })
    }
}

#[derive(Debug)]
struct PinVerifier {
    expected_pin: [u8; 32],
}

impl ServerCertVerifier for PinVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let actual = spki_pin_from_cert_der(end_entity.as_ref())
            .map_err(|_| rustls::Error::InvalidCertificate(rustls::CertificateError::BadEncoding))?;
        if actual == self.expected_pin {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::ApplicationVerificationFailure,
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        _msg: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _msg: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![
            SignatureScheme::ECDSA_NISTP256_SHA256,
            SignatureScheme::RSA_PSS_SHA256,
            SignatureScheme::ED25519,
        ]
    }
}

fn temp_state_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos()
        % 1_000_000;
    PathBuf::from(format!("/tmp/shl-{tag}-{}-{nanos}", std::process::id()))
}

fn make_client_endpoint(host_pin: [u8; 32], alpn: &[u8]) -> Endpoint {
    let provider = Arc::new(default_provider());
    let mut tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(PinVerifier {
            expected_pin: host_pin,
        }))
        .with_no_client_auth();
    tls.alpn_protocols = vec![alpn.to_vec()];
    let mut cfg = ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls).unwrap()));
    let mut tr = TransportConfig::default();
    tr.datagram_receive_buffer_size(Some(512 * 1024));
    tr.datagram_send_buffer_size(256 * 1024);
    tr.initial_mtu(1350);
    cfg.transport_config(Arc::new(tr));
    let mut ep = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    ep.set_default_client_config(cfg);
    ep
}

fn sign_low_s(key: &SigningKey, msg: &[u8]) -> Vec<u8> {
    let sig: Signature = key.sign(msg);
    let norm = sig.normalize_s().unwrap_or(sig);
    norm.to_der().as_bytes().to_vec()
}

fn put_tlv(out: &mut Vec<u8>, id: u16, flags: u16, value: &[u8]) {
    out.extend_from_slice(&id.to_be_bytes());
    out.extend_from_slice(&flags.to_be_bytes());
    out.extend_from_slice(&(value.len() as u32).to_be_bytes());
    out.extend_from_slice(value);
}

fn wrap_env(kind: u16, flags: u16, status: u32, corr: u64, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(Envelope::SIZE + payload.len());
    out.extend_from_slice(
        &Envelope {
            kind,
            flags,
            payload_len: payload.len() as u32,
            status,
            correlation: corr,
        }
        .encode(),
    );
    out.extend_from_slice(payload);
    out
}

async fn try_read_env(recv: &mut quinn::RecvStream) -> Result<(Envelope, Vec<u8>), String> {
    let mut hdr = [0u8; Envelope::SIZE];
    recv.read_exact(&mut hdr)
        .await
        .map_err(|e| format!("{e}"))?;
    let env = Envelope::decode(&hdr).ok_or("bad envelope")?;
    let mut body = vec![0u8; env.payload_len as usize];
    if !body.is_empty() {
        recv.read_exact(&mut body)
            .await
            .map_err(|e| format!("{e}"))?;
    }
    Ok((env, body))
}

async fn read_env(recv: &mut quinn::RecvStream) -> (Envelope, Vec<u8>) {
    try_read_env(recv).await.unwrap()
}

fn encode_reliable_input(seq: u32, subtype: u16, body: &[u8]) -> Vec<u8> {
    let mut payload = Vec::with_capacity(30 + body.len());
    put_tlv(&mut payload, 1, 0, &seq.to_be_bytes());
    put_tlv(&mut payload, 2, 0, &subtype.to_be_bytes());
    put_tlv(&mut payload, 3, 0, body);
    wrap_env(0x0400, 4, 0, 0, &payload)
}

fn encode_motion_pointer(wire_id: u32, seq: u32, x: u16, y: u16) -> Vec<u8> {
    let mut pkt = Vec::with_capacity(HEADER_LEN + 12);
    pkt.extend_from_slice(
        &DatagramHeader {
            channel: 5,
            flags: 0,
            session_wire_id: wire_id,
            media_epoch: 0,
            sequence: seq,
        }
        .encode(),
    );
    pkt.extend_from_slice(&seq.to_be_bytes());
    pkt.extend_from_slice(&2u16.to_be_bytes()); // Motion::Pointer
    pkt.extend_from_slice(&4u16.to_be_bytes());
    pkt.extend_from_slice(&x.to_be_bytes());
    pkt.extend_from_slice(&y.to_be_bytes());
    pkt
}

fn encode_motion_touch(wire_id: u32, seq: u32, contact: u32, x: u16, y: u16) -> Vec<u8> {
    let mut pkt = Vec::with_capacity(HEADER_LEN + 24);
    pkt.extend_from_slice(
        &DatagramHeader {
            channel: 5,
            flags: 0,
            session_wire_id: wire_id,
            media_epoch: 0,
            sequence: seq,
        }
        .encode(),
    );
    pkt.extend_from_slice(&seq.to_be_bytes());
    pkt.extend_from_slice(&3u16.to_be_bytes()); // Motion::Touch
    pkt.extend_from_slice(&16u16.to_be_bytes());
    pkt.extend_from_slice(&contact.to_be_bytes());
    pkt.extend_from_slice(&x.to_be_bytes());
    pkt.extend_from_slice(&y.to_be_bytes());
    pkt.extend_from_slice(&[0u8; 8]); // pressure, major, minor, rotation
    pkt
}

async fn pair_client(
    addr: SocketAddr,
    host_id: [u8; 16],
    host_pin: [u8; 32],
    invite_uri: &str,
    client_key: &SigningKey,
) -> Result<[u8; 16], u32> {
    let frag_b64 = invite_uri.split('#').nth(1).unwrap();
    let frag = URL_SAFE_NO_PAD.decode(frag_b64).unwrap();
    assert_eq!(frag.len(), 97);
    let token: [u8; 16] = frag[17..33].try_into().unwrap();
    let secret: [u8; 32] = frag[33..65].try_into().unwrap();
    let spki = client_key
        .verifying_key()
        .to_public_key_der()
        .unwrap()
        .as_bytes()
        .to_vec();

    let ep = make_client_endpoint(host_pin, ALPN_PAIR);
    let conn = ep.connect(addr, "stream-host").unwrap().await.unwrap();
    let (mut send, mut recv) = conn.open_bi().await.unwrap();

    let mut pair_body = Vec::new();
    put_tlv(&mut pair_body, 1, 0, &host_id);
    put_tlv(&mut pair_body, 2, 0, &token);
    put_tlv(&mut pair_body, 3, 0, &secret);
    put_tlv(&mut pair_body, 4, 0, b"e2e-test-client");
    let pair_rec = wrap_env(0x0100, 0, 0, 2, &pair_body);
    let adm_hash = sha256(&pair_rec);

    let mut exporter = [0u8; 32];
    conn.export_keying_material(&mut exporter, EXPORTER_LABEL, &[])
        .unwrap();
    let mut transcript = Vec::with_capacity(190);
    transcript.extend_from_slice(b"Sunshine-Pairing-Proof-v1\x01");
    transcript.extend_from_slice(&exporter);
    transcript.extend_from_slice(b"\x0fsunshine-pair/1\x01\x00\x01");
    transcript.extend_from_slice(&host_id);
    transcript.extend_from_slice(&host_pin);
    transcript.push(1);
    transcript.extend_from_slice(&sha256(&spki));
    transcript.extend_from_slice(&adm_hash);
    let sig = sign_low_s(client_key, &transcript);

    let mut proof_body = Vec::new();
    put_tlv(&mut proof_body, 1, 0, &[1u8]);
    put_tlv(&mut proof_body, 2, 0, &[1u8]);
    put_tlv(&mut proof_body, 3, 0, &spki);
    put_tlv(&mut proof_body, 4, 0, &adm_hash);
    put_tlv(&mut proof_body, 5, 0, &sig);
    let proof_rec = wrap_env(0x0004, 0, 0, 1, &proof_body);

    let preface = Lane {
        kind: 0x01,
        wire_id: 0,
    }
    .encode();
    send.write_all(&preface).await.unwrap();
    send.write_all(&proof_rec).await.unwrap();
    send.write_all(&pair_rec).await.unwrap();
    send.finish().unwrap();

    let (e1, _) = read_env(&mut recv).await;
    assert_eq!(e1.kind, 0x0004);
    assert_eq!(e1.status, 0);
    let (e2, p2) = read_env(&mut recv).await;
    assert_eq!(e2.kind, 0x0100);
    conn.close(0u32.into(), b"done");
    if e2.status != 0 {
        return Err(e2.status);
    }
    // TLV 1 = 16-byte principal_id (starts at offset 8)
    let pid: [u8; 16] = p2[8..24].try_into().unwrap();
    Ok(pid)
}

async fn connect_streaming(
    addr: SocketAddr,
    host_id: [u8; 16],
    host_pin: [u8; 32],
    principal_id: [u8; 16],
    client_key: &SigningKey,
) -> Result<(Connection, quinn::SendStream, quinn::RecvStream), u32> {
    let spki = client_key
        .verifying_key()
        .to_public_key_der()
        .unwrap()
        .as_bytes()
        .to_vec();
    let ep = make_client_endpoint(host_pin, ALPN_STREAM);
    let conn = ep.connect(addr, "stream-host").unwrap().await.unwrap();
    let (mut send, mut recv) = conn.open_bi().await.unwrap();

    let caps: u64 = (1 << 1) | (1 << 8) | (1 << 9) | (1 << 10) | (1 << 11) | (1 << 12);
    let hello_wire = ClientHello {
        minor: STREAMING_MINOR,
        capabilities: caps,
        software_version: "e2e-test/0.1",
    }
    .encode_early_hello()
    .unwrap();
    let hello_rec = &hello_wire[CONTROL_PREFACE.len()..];
    let hello_hash = sha256(hello_rec);

    let mut exporter = [0u8; 32];
    conn.export_keying_material(&mut exporter, EXPORTER_LABEL, &[])
        .unwrap();
    let mut transcript = Vec::with_capacity(226);
    transcript.extend_from_slice(b"Sunshine-Streaming-Proof-v1\x01");
    transcript.extend_from_slice(&exporter);
    transcript.extend_from_slice(b"\x11sunshine-stream/1\x01");
    transcript.extend_from_slice(&STREAMING_MINOR.to_be_bytes());
    transcript.extend_from_slice(&host_id);
    transcript.extend_from_slice(&host_pin);
    transcript.extend_from_slice(&principal_id);
    transcript.extend_from_slice(&1u64.to_be_bytes()); // epoch
    transcript.extend_from_slice(&1u64.to_be_bytes()); // generation
    transcript.push(1);
    transcript.extend_from_slice(&sha256(&spki));
    transcript.extend_from_slice(&hello_hash);
    let sig = sign_low_s(client_key, &transcript);

    let mut proof_body = Vec::new();
    put_tlv(&mut proof_body, 1, 0, &[1u8]);
    put_tlv(&mut proof_body, 2, 0, &principal_id);
    put_tlv(&mut proof_body, 3, 0, &1u64.to_be_bytes());
    put_tlv(&mut proof_body, 4, 0, &1u64.to_be_bytes());
    put_tlv(&mut proof_body, 5, 0, &hello_hash);
    put_tlv(&mut proof_body, 6, 0, &sig);
    let proof_rec = wrap_env(0x0004, 0, 0, 1, &proof_body);

    send.write_all(CONTROL_PREFACE).await.unwrap();
    send.write_all(&proof_rec).await.unwrap();
    send.write_all(hello_rec).await.unwrap();

    let (e1, _) = try_read_env(&mut recv).await.map_err(|_| 4u32)?;
    if e1.status != 0 {
        return Err(e1.status);
    }
    let (e2, _) = try_read_env(&mut recv).await.map_err(|_| 4u32)?;
    assert_eq!(e2.kind, 0x0001);
    assert_eq!(e2.status, 0);
    Ok((conn, send, recv))
}

#[tokio::test]
async fn state_lock_prevents_duplicate_servers() {
    let dir = temp_state_dir("flock");
    let store = CredentialStore::open(&dir).unwrap();
    let cfg = HostConfig {
        bind: "127.0.0.1:0".parse().unwrap(),
        host_name: "lock-test".into(),
        fec_mode: FecMode::Auto { max_pct: 20 },
        audio: ServerAudioConfig {
            enabled: false,
            enable_mic: false,
            local_audio: true,
            audio_sink: None,
        },
        encoder: EncoderPreference::Software,
        render_device: None,
    };

    let srv1 = start_server(store.clone(), cfg.clone(), Arc::new(MockBackend::new()))
        .await
        .expect("first server must acquire state lock");
    let dup = start_server(store.clone(), cfg.clone(), Arc::new(MockBackend::new())).await;
    assert!(dup.is_err(), "second server on same state dir must fail");

    srv1.shutdown().await.unwrap();
    let srv2 = start_server(store, cfg, Arc::new(MockBackend::new()))
        .await
        .expect("server must acquire lock after prior shutdown");
    srv2.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn end_to_end_pair_stream_input_touch_takeover_and_live_revoke() {
    let dir = temp_state_dir("e2e");
    let store = CredentialStore::open(&dir).unwrap();
    let backend = Arc::new(MockBackend::new());
    let cfg = HostConfig {
        bind: "127.0.0.1:0".parse().unwrap(),
        host_name: "e2e-mock-host".into(),
        fec_mode: FecMode::Fixed(15),
        audio: ServerAudioConfig {
            enabled: false,
            enable_mic: false,
            local_audio: true,
            audio_sink: None,
        },
        encoder: EncoderPreference::Software,
        render_device: None,
    };

    let srv = start_server(store.clone(), cfg, backend.clone())
        .await
        .unwrap();
    let addr = srv.local_addr;
    let host_id = store.host_id();
    let host_pin = store.host_pin();

    // 1. Pair with single-use invite and verify replay rejection.
    let uri = store
        .create_invitation(Some("127.0.0.1"), addr.port(), 60, false)
        .unwrap();
    let key = SigningKey::random(&mut OsRng);
    let pid = pair_client(addr, host_id, host_pin, &uri, &key)
        .await
        .expect("initial pairing must succeed");
    assert!(
        pair_client(addr, host_id, host_pin, &uri, &key)
            .await
            .is_err(),
        "single-use invite replay must be rejected"
    );

    // 2. Connect streaming session and run control RPCs.
    let (conn1, mut send1, mut recv1) = connect_streaming(addr, host_id, host_pin, pid, &key)
        .await
        .expect("streaming admission must succeed");

    // DISPLAY_LIST_EXTENDED with EXT_CURSOR (1 << 13)
    let mut ext_body = Vec::new();
    put_tlv(&mut ext_body, 1, 0, &(1u64 << 13).to_be_bytes());
    send1
        .write_all(&wrap_env(0x0204, 0, 0, 10, &ext_body))
        .await
        .unwrap();
    let (disp_env, _disp_body) = read_env(&mut recv1).await;
    assert_eq!(disp_env.kind, 0x0204);
    assert_eq!(disp_env.status, 0);

    // START H.264 640x360@30fps 1500 kbps
    let disp_id = stable_display_id(&host_id, "Mock-Primary");
    let mut start_body = Vec::new();
    put_tlv(&mut start_body, 1, 0, &disp_id);
    put_tlv(&mut start_body, 2, 0, &1u64.to_be_bytes());
    put_tlv(&mut start_body, 3, 0, &640u16.to_be_bytes());
    put_tlv(&mut start_body, 4, 0, &360u16.to_be_bytes());
    put_tlv(&mut start_body, 5, 0, &30u32.to_be_bytes());
    put_tlv(&mut start_body, 6, 0, &1u32.to_be_bytes());
    put_tlv(&mut start_body, 7, 0, &1500u32.to_be_bytes());
    put_tlv(&mut start_body, 8, 1, &1u16.to_be_bytes()); // H.264
    put_tlv(&mut start_body, 9, 0, &[0u8]);
    put_tlv(&mut start_body, 10, 0, &[0u8]);
    send1
        .write_all(&wrap_env(0x0320, 0, 0, 11, &start_body))
        .await
        .unwrap();
    let (start_env, start_resp) = read_env(&mut recv1).await;
    assert_eq!(start_env.kind, 0x0320);
    assert_eq!(start_env.status, 0);
    let session_id: [u8; 16] = start_resp[8..24].try_into().unwrap();
    let wire_id = u32::from_be_bytes(start_resp[32..36].try_into().unwrap());

    // READY
    let mut ready_body = Vec::new();
    put_tlv(&mut ready_body, 1, 0, &session_id);
    put_tlv(&mut ready_body, 2, 0, &wire_id.to_be_bytes());
    put_tlv(&mut ready_body, 3, 0, &1u32.to_be_bytes());
    put_tlv(&mut ready_body, 4, 0, &1192u16.to_be_bytes());
    put_tlv(&mut ready_body, 5, 0, &1152u16.to_be_bytes());
    put_tlv(&mut ready_body, 6, 0, &1_000_000u32.to_be_bytes());
    send1
        .write_all(&wrap_env(0x0321, 0, 0, 12, &ready_body))
        .await
        .unwrap();
    let (ready_env, _) = read_env(&mut recv1).await;
    assert_eq!(ready_env.kind, 0x0321);
    assert_eq!(ready_env.status, 0);

    // Wait briefly for open_capture to install injector and emit initial cursor notification.
    let (cur_env, _) = tokio::time::timeout(Duration::from_secs(2), read_env(&mut recv1))
        .await
        .expect("cursor notification should arrive");
    assert_eq!(cur_env.kind, 0x0334);

    // 3. Verify reliable Key, Button, Scroll, Touch(Down/Up) + datagram Pointer & Touch Motion.
    let mut uni = conn1.open_uni().await.unwrap();
    uni.write_all(
        &Lane {
            kind: 0x11,
            wire_id,
        }
        .encode(),
    )
    .await
    .unwrap();
    // Key 'A' (usage_page=7, usage=4, pressed=1)
    let key_down = [0, 7, 0, 4, 1, 0, 0, 0];
    uni.write_all(&encode_reliable_input(1, 0x0101, &key_down))
        .await
        .unwrap();
    // Left button press at (1000, 2000) — subtype 0x0106 (6 bytes)
    let btn_down = [0x03, 0xe8, 0x07, 0xd0, 1, 1];
    uni.write_all(&encode_reliable_input(2, 0x0106, &btn_down))
        .await
        .unwrap();
    // Vertical scroll +120 — subtype 0x0105 (4 bytes)
    let scroll_ev = [0, 120, 0, 0];
    uni.write_all(&encode_reliable_input(3, 0x0105, &scroll_ev))
        .await
        .unwrap();
    // Touch Down (contact=7, phase=1(Down), x=4000, y=5000) — subtype 0x0104 (18 bytes)
    let mut touch_down = Vec::new();
    touch_down.extend_from_slice(&7u32.to_be_bytes());
    touch_down.push(1); // Down
    touch_down.push(0);
    touch_down.extend_from_slice(&4000u16.to_be_bytes());
    touch_down.extend_from_slice(&5000u16.to_be_bytes());
    touch_down.extend_from_slice(&[0u8; 8]);
    assert_eq!(touch_down.len(), 18);
    uni.write_all(&encode_reliable_input(4, 0x0104, &touch_down))
        .await
        .unwrap();
    // Touch Up (contact=7, phase=2(Up))
    let mut touch_up = touch_down.clone();
    touch_up[4] = 2;
    uni.write_all(&encode_reliable_input(5, 0x0104, &touch_up))
        .await
        .unwrap();
    uni.finish().unwrap();

    conn1
        .send_datagram(encode_motion_pointer(wire_id, 1, 12345, 54321).into())
        .unwrap();
    conn1
        .send_datagram(encode_motion_touch(wire_id, 2, 7, 4500, 5500).into())
        .unwrap();

    // On Linux, also receive real encoded H.264 datagrams and reassemble an IDR access unit
    // while intentionally dropping 1 data shard to verify end-to-end RS-FEC recovery!
    #[cfg(target_os = "linux")]
    {
        use stream_wire::media::{Packet, VideoLimits};
        use stream_wire::video::receive::{Receiver, Status};

        let limits = VideoLimits::new(wire_id, 1, 1192, 1152, true).unwrap();
        let mut rx = Receiver::new(4 * 1024 * 1024, 1, 25).unwrap();
        let mut got_keyframe = false;
        let mut dropped_one = false;
        let mut fec_recovered = 0usize;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !got_keyframe {
            let Ok(Ok(pkt)) =
                tokio::time::timeout(Duration::from_millis(500), conn1.read_datagram()).await
            else {
                continue;
            };
            let Ok(packet) = Packet::decode(&pkt) else {
                continue;
            };
            let Ok(Some((shard, payload))) = limits.shard(packet) else {
                continue;
            };
            // Intentionally drop 1 data shard when parity is present to test real RS-FEC recovery.
            if !dropped_one && shard.parity > 0 && shard.row == 0 && shard.data > 1 {
                dropped_one = true;
                continue;
            }
            let out = rx.push(shard, payload);
            fec_recovered += out.recovered;
            if out.status == Status::Ready {
                for f in out.frames.into_iter().flatten() {
                    if f.is_key() && f.access_unit_bytes() > 32 {
                        got_keyframe = true;
                    }
                }
            }
        }
        assert!(
            got_keyframe,
            "must receive and reassemble a real encoded H.264 IDR frame over QUIC"
        );
        if dropped_one {
            assert!(
                fec_recovered > 0,
                "expected RS-FEC to recover the intentionally dropped data shard"
            );
        }
    }

    let input_deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let ready = {
            let log = backend.input_log.lock().unwrap();
            log.contains(&RecordedInput::Key(7, 4, true))
                && log.contains(&RecordedInput::Button(1000, 2000, 1, true))
                && log.contains(&RecordedInput::Scroll(None, 120, 0))
                && log.contains(&RecordedInput::Touch(7, TouchPhase::Down, 4000, 5000))
                && log.contains(&RecordedInput::Touch(7, TouchPhase::Up, 4000, 5000))
                && log.contains(&RecordedInput::Pointer(12345, 54321))
                && log.contains(&RecordedInput::Touch(7, TouchPhase::Move, 4500, 5500))
        };
        if ready || Instant::now() >= input_deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    {
        let log = backend.input_log.lock().unwrap();
        assert!(log.contains(&RecordedInput::Key(7, 4, true)), "log={log:?}");
        assert!(
            log.contains(&RecordedInput::Button(1000, 2000, 1, true)),
            "log={log:?}"
        );
        assert!(log.contains(&RecordedInput::Scroll(None, 120, 0)), "log={log:?}");
        assert!(
            log.contains(&RecordedInput::Touch(7, TouchPhase::Down, 4000, 5000)),
            "log={log:?}"
        );
        assert!(
            log.contains(&RecordedInput::Touch(7, TouchPhase::Up, 4000, 5000)),
            "log={log:?}"
        );
        assert!(log.contains(&RecordedInput::Pointer(12345, 54321)), "log={log:?}");
        assert!(
            log.contains(&RecordedInput::Touch(7, TouchPhase::Move, 4500, 5500)),
            "log={log:?}"
        );
    }

    // 4. Same-principal reconnect takeover: conn2 supersedes conn1 immediately.
    let (conn2, _send2, _recv2) = connect_streaming(addr, host_id, host_pin, pid, &key)
        .await
        .expect("takeover reconnect must succeed");
    let err1 = tokio::time::timeout(Duration::from_secs(2), conn1.closed())
        .await
        .expect("superseded connection must close promptly");
    assert!(
        format!("{err1:?}").contains("superseded") || format!("{err1:?}").contains("1005"),
        "expected superseded close reason, got {err1:?}"
    );

    // 5. Live revoke via revoke.sock disconnects conn2 immediately and blocks future reconnects.
    assert!(store.revoke_client(&pid).unwrap());
    assert!(
        notify_live_revoke(&dir, &pid),
        "revoke.sock must accept live revocation"
    );
    let err2 = tokio::time::timeout(Duration::from_secs(2), conn2.closed())
        .await
        .expect("revoked connection must close promptly");
    assert!(
        format!("{err2:?}").contains("revoked") || format!("{err2:?}").contains("1004"),
        "expected revoked close reason, got {err2:?}"
    );
    assert!(
        connect_streaming(addr, host_id, host_pin, pid, &key)
            .await
            .is_err(),
        "revoked client must be rejected on reconnect"
    );

    srv.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}
