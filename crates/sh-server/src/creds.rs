//! Persistent host identity, self-signed P-256 TLS certificate, single-use pairing invitations,
//! enrolled client credentials, and strict ECDSA P-256 Low-S proof verification.

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use p256::ecdsa::{Signature as P256Signature, VerifyingKey, signature::Verifier};
use p256::pkcs8::DecodePublicKey;
use rand::RngCore;
use rand::rngs::OsRng;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use subtle::ConstantTimeEq;
use x509_parser::prelude::{FromDer, X509Certificate};

pub const VIEW_STREAM: u64 = 0x11;
pub const SEND_INPUT: u64 = 1 << 3;
pub const CREDENTIAL_SCHEME_P256: u8 = 1;

const EC_P256_SPKI_PREFIX: [u8; 27] = [
    0x30, 0x59, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08,
    0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x03, 0x42, 0x00, 0x04,
];

pub fn sha256(bytes: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(bytes);
    h.finalize().into()
}

pub fn format_uuid(id: &[u8; 16]) -> String {
    let hex = format!("{:032x}", u128::from_be_bytes(*id));
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

fn random_bytes<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    OsRng.fill_bytes(&mut b);
    b
}

fn new_uuid() -> [u8; 16] {
    let mut b = random_bytes::<16>();
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    b
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

pub fn spki_pin_from_cert_der(cert_der: &[u8]) -> Result<[u8; 32], String> {
    let (rem, cert) = X509Certificate::from_der(cert_der).map_err(|e| format!("x509 parse: {e}"))?;
    if !rem.is_empty() {
        return Err("trailing bytes in cert DER".into());
    }
    Ok(sha256(cert.tbs_certificate.subject_pki.raw))
}

pub fn verify_p256_low_s(spki: &[u8], message: &[u8], sig_der: &[u8]) -> Result<(), String> {
    if spki.len() != 91 || !spki.starts_with(&EC_P256_SPKI_PREFIX) {
        return Err("invalid P-256 SPKI DER".into());
    }
    if !(8..=72).contains(&sig_der.len()) {
        return Err("invalid ECDSA signature length".into());
    }
    let vk = VerifyingKey::from_public_key_der(spki).map_err(|_| "invalid P-256 public key")?;
    let sig = P256Signature::from_der(sig_der).map_err(|_| "malformed DER signature")?;
    if sig.normalize_s().is_some() || sig.to_der().as_bytes() != sig_der {
        return Err("non-canonical or high-S ECDSA signature".into());
    }
    vk.verify(message, &sig)
        .map_err(|_| "ECDSA signature verification failed".into())
}

#[derive(Clone, Serialize, Deserialize)]
pub struct EnrolledClient {
    pub principal_id: [u8; 16],
    pub scheme: u8,
    pub spki: Vec<u8>,
    pub epoch: u64,
    pub generation: u64,
    pub permissions: u64,
    pub name: String,
    pub enabled: bool,
}

#[derive(Clone, Serialize, Deserialize)]
struct InvitationRecord {
    token: [u8; 16],
    secret_hash: [u8; 32],
    expiry: i64,
    permissions: u64,
    used: bool,
}

#[derive(Clone, Serialize, Deserialize)]
struct PersistedState {
    host_id: [u8; 16],
    cert_der: Vec<u8>,
    key_der: Vec<u8>,
    clients: Vec<EnrolledClient>,
    invitations: Vec<InvitationRecord>,
}

#[derive(Clone)]
pub struct CredentialStore {
    path: PathBuf,
    inner: Arc<Mutex<PersistedState>>,
    host_pin: [u8; 32],
}

impl CredentialStore {
    pub fn open(state_dir: &Path) -> Result<Self, String> {
        DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(state_dir)
            .map_err(|e| format!("create state dir: {e}"))?;
        let path = state_dir.join("state.json");

        let state = if path.exists() {
            let raw = fs::read_to_string(&path).map_err(|e| format!("read state.json: {e}"))?;
            serde_json::from_str::<PersistedState>(&raw).map_err(|e| format!("parse state.json: {e}"))?
        } else {
            let host_id = new_uuid();
            let mut params = rcgen::CertificateParams::new(vec!["stream-host".to_owned()])
                .map_err(|e| format!("rcgen params: {e}"))?;
            params
                .distinguished_name
                .push(rcgen::DnType::CommonName, "stream-host");
            let kp = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)
                .map_err(|e| format!("rcgen keypair: {e}"))?;
            let cert = params
                .self_signed(&kp)
                .map_err(|e| format!("rcgen self_signed: {e}"))?;
            let state = PersistedState {
                host_id,
                cert_der: cert.der().to_vec(),
                key_der: kp.serialize_der(),
                clients: Vec::new(),
                invitations: Vec::new(),
            };
            write_state_atomic(&path, &state)?;
            state
        };

        let host_pin = spki_pin_from_cert_der(&state.cert_der)?;
        Ok(Self {
            path,
            inner: Arc::new(Mutex::new(state)),
            host_pin,
        })
    }

    /// Reload state.json from disk so invites created by CLI while `serve` is running are visible.
    fn reload_locked(&self, guard: &mut PersistedState) {
        if let Ok(raw) = fs::read_to_string(&self.path) {
            if let Ok(fresh) = serde_json::from_str::<PersistedState>(&raw) {
                *guard = fresh;
            }
        }
    }

    pub fn host_id(&self) -> [u8; 16] {
        self.inner.lock().unwrap().host_id
    }

    pub fn host_pin(&self) -> [u8; 32] {
        self.host_pin
    }

    pub fn tls_material(&self) -> (Vec<u8>, Vec<u8>) {
        let g = self.inner.lock().unwrap();
        (g.cert_der.clone(), g.key_der.clone())
    }

    pub fn create_invitation(
        &self,
        host_hint: Option<&str>,
        port: u16,
        ttl_secs: u16,
        view_only: bool,
    ) -> Result<String, String> {
        if port == 0 || !(1..=300).contains(&ttl_secs) {
            return Err("port must be 1..=65535 and ttl 1..=300".into());
        }
        let mut g = self.inner.lock().unwrap();
        self.reload_locked(&mut g);

        let now = now_secs();
        g.invitations.retain(|inv| inv.expiry > now && !inv.used);

        let token = random_bytes::<16>();
        let secret = random_bytes::<32>();
        let permissions = VIEW_STREAM | if view_only { 0 } else { SEND_INPUT };
        g.invitations.push(InvitationRecord {
            token,
            secret_hash: sha256(&secret),
            expiry: now + i64::from(ttl_secs),
            permissions,
            used: false,
        });
        write_state_atomic(&self.path, &g)?;

        let id_str = format_uuid(&g.host_id);
        let hint_q = host_hint
            .map(|h| format!("&host={}", URL_SAFE_NO_PAD.encode(h)))
            .unwrap_or_default();
        let mut frag = Vec::with_capacity(97);
        frag.push(1);
        frag.extend_from_slice(&g.host_id);
        frag.extend_from_slice(&token);
        frag.extend_from_slice(&secret);
        frag.extend_from_slice(&self.host_pin);

        Ok(format!(
            "sunshine://pair/v1/{id_str}?port={port}{hint_q}#{}",
            URL_SAFE_NO_PAD.encode(frag)
        ))
    }

    pub fn redeem_invitation(
        &self,
        token: &[u8; 16],
        secret: &[u8; 32],
        scheme: u8,
        spki: &[u8],
        client_name: &str,
    ) -> Result<Option<EnrolledClient>, String> {
        let mut g = self.inner.lock().unwrap();
        self.reload_locked(&mut g);
        let now = now_secs();
        let secret_hash = sha256(secret);

        let Some(inv) = g.invitations.iter_mut().find(|i| {
            !i.used
                && i.expiry > now
                && bool::from(i.token.ct_eq(token))
                && bool::from(i.secret_hash.ct_eq(&secret_hash))
        }) else {
            return Ok(None);
        };
        let permissions = inv.permissions;
        inv.used = true;

        // If the same SPKI re-pairs, update its entry cleanly or create a new principal.
        if let Some(existing) = g.clients.iter_mut().find(|c| c.spki == spki) {
            existing.enabled = true;
            existing.permissions = permissions;
            existing.name = client_name.to_owned();
            existing.generation += 1;
            let cloned = existing.clone();
            write_state_atomic(&self.path, &g)?;
            return Ok(Some(cloned));
        }

        let client = EnrolledClient {
            principal_id: new_uuid(),
            scheme,
            spki: spki.to_vec(),
            epoch: 1,
            generation: 1,
            permissions,
            name: client_name.to_owned(),
            enabled: true,
        };
        g.clients.push(client.clone());
        write_state_atomic(&self.path, &g)?;
        Ok(Some(client))
    }

    pub fn lookup_client(&self, principal_id: &[u8; 16]) -> Option<EnrolledClient> {
        let mut g = self.inner.lock().unwrap();
        self.reload_locked(&mut g);
        g.clients
            .iter()
            .find(|c| c.enabled && c.principal_id == *principal_id)
            .cloned()
    }

    pub fn list_clients(&self) -> Vec<EnrolledClient> {
        let mut g = self.inner.lock().unwrap();
        self.reload_locked(&mut g);
        g.clients.clone()
    }

    pub fn revoke_client(&self, principal_id: &[u8; 16]) -> Result<bool, String> {
        let mut g = self.inner.lock().unwrap();
        self.reload_locked(&mut g);
        if let Some(c) = g.clients.iter_mut().find(|c| c.principal_id == *principal_id && c.enabled) {
            c.enabled = false;
            c.generation += 1;
            write_state_atomic(&self.path, &g)?;
            return Ok(true);
        }
        Ok(false)
    }
}

fn write_state_atomic(path: &Path, state: &PersistedState) -> Result<(), String> {
    let tmp = path.with_extension("json.tmp");
    let json = serde_json::to_vec_pretty(state).map_err(|e| format!("serialize state: {e}"))?;
    let mut f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(|e| format!("open state tmp: {e}"))?;
    f.write_all(&json).map_err(|e| format!("write state tmp: {e}"))?;
    f.sync_all().map_err(|e| format!("sync state tmp: {e}"))?;
    fs::rename(&tmp, path).map_err(|e| format!("rename state.json: {e}"))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("chmod state.json: {e}"))?;
    Ok(())
}
