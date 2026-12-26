//! Cryptographic authentication and replay protection for `evolve-serve`
//! control-plane endpoints (`POST /upgrade`, `POST /rollback`, `POST /shutdown`).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use sha2::{Digest, Sha256};

use super::sha256_hex;

pub const DEFAULT_MAX_SKEW_SECS: u64 = 300;
const MAX_REPLAY_CACHE_ENTRIES: usize = 65_536;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthError {
    pub status: u16,
    pub detail: String,
}

impl AuthError {
    fn unauthenticated(detail: impl Into<String>) -> Self {
        Self {
            status: 401,
            detail: detail.into(),
        }
    }

    fn forbidden(detail: impl Into<String>) -> Self {
        Self {
            status: 403,
            detail: detail.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthIdentity {
    pub principal: String,
    pub method: &'static str,
    pub peer_cert_sha256: Option<String>,
    pub nonce: Option<String>,
}

/// Control-plane authorization policy.
#[derive(Debug, Clone, Default)]
pub enum ControlPlaneAuth {
    #[default]
    Open,
    Ed25519 {
        trusted_keys: BTreeMap<String, VerifyingKey>,
        max_skew_secs: u64,
    },
    HmacSha256 {
        key_id: String,
        secret: Vec<u8>,
        max_skew_secs: u64,
    },
    MtlsPinned {
        allowed_cert_sha256: BTreeSet<String>,
    },
    And(Vec<ControlPlaneAuth>),
}

impl ControlPlaneAuth {
    pub fn is_open(&self) -> bool {
        matches!(self, Self::Open)
    }

    pub fn requires_mtls(&self) -> bool {
        match self {
            Self::MtlsPinned { .. } => true,
            Self::And(parts) => parts.iter().any(Self::requires_mtls),
            _ => false,
        }
    }
}

/// Stateful verifier enforcing timestamp skew and nonce replay protection.
pub struct AuthVerifier {
    policy: ControlPlaneAuth,
    seen_nonces: Mutex<HashMap<(String, String), u64>>,
}

impl AuthVerifier {
    pub fn new(policy: ControlPlaneAuth) -> Self {
        Self {
            policy,
            seen_nonces: Mutex::new(HashMap::new()),
        }
    }

    pub fn policy(&self) -> &ControlPlaneAuth {
        &self.policy
    }

    pub fn verify(
        &self,
        method: &str,
        path: &str,
        headers: &BTreeMap<String, String>,
        body: &[u8],
        peer_cert_sha256: Option<&str>,
    ) -> Result<AuthIdentity, AuthError> {
        self.verify_policy(&self.policy, method, path, headers, body, peer_cert_sha256)
    }

    fn verify_policy(
        &self,
        policy: &ControlPlaneAuth,
        method: &str,
        path: &str,
        headers: &BTreeMap<String, String>,
        body: &[u8],
        peer_cert_sha256: Option<&str>,
    ) -> Result<AuthIdentity, AuthError> {
        match policy {
            ControlPlaneAuth::Open => Ok(AuthIdentity {
                principal: "local-operator".to_owned(),
                method: "open",
                peer_cert_sha256: peer_cert_sha256.map(ToOwned::to_owned),
                nonce: None,
            }),
            ControlPlaneAuth::MtlsPinned {
                allowed_cert_sha256,
            } => {
                let Some(fp) = peer_cert_sha256 else {
                    return Err(AuthError::unauthenticated(
                        "mTLS client certificate is required",
                    ));
                };
                if !allowed_cert_sha256.contains(fp) {
                    return Err(AuthError::forbidden(format!(
                        "client certificate fingerprint '{fp}' is not in the trusted allowlist"
                    )));
                }
                Ok(AuthIdentity {
                    principal: format!("mtls:{fp}"),
                    method: "mtls_pinned",
                    peer_cert_sha256: Some(fp.to_owned()),
                    nonce: None,
                })
            }
            ControlPlaneAuth::Ed25519 {
                trusted_keys,
                max_skew_secs,
            } => {
                let (key_id, timestamp, nonce, sig_hex) = extract_signed_headers(headers)?;
                let verifying_key = trusted_keys.get(key_id).ok_or_else(|| {
                    AuthError::forbidden(format!("unknown control-plane key id '{key_id}'"))
                })?;
                let sig_bytes = hex_decode(sig_hex).ok_or_else(|| {
                    AuthError::unauthenticated("malformed hex signature in X-Iris-Signature")
                })?;
                let signature = Signature::from_slice(&sig_bytes)
                    .map_err(|_| AuthError::unauthenticated("invalid Ed25519 signature length"))?;
                let payload = canonical_signing_payload(method, path, timestamp, nonce, body);
                verifying_key
                    .verify(payload.as_bytes(), &signature)
                    .map_err(|_| AuthError::forbidden("Ed25519 signature verification failed"))?;
                self.check_timestamp_and_nonce(key_id, timestamp, nonce, *max_skew_secs)?;
                Ok(AuthIdentity {
                    principal: format!("ed25519:{key_id}"),
                    method: "ed25519",
                    peer_cert_sha256: peer_cert_sha256.map(ToOwned::to_owned),
                    nonce: Some(nonce.to_owned()),
                })
            }
            ControlPlaneAuth::HmacSha256 {
                key_id,
                secret,
                max_skew_secs,
            } => {
                let (hdr_key_id, timestamp, nonce, sig_hex) = extract_signed_headers(headers)?;
                if hdr_key_id != key_id {
                    return Err(AuthError::forbidden(format!(
                        "unknown control-plane key id '{hdr_key_id}'"
                    )));
                }
                let provided = hex_decode(sig_hex).ok_or_else(|| {
                    AuthError::unauthenticated("malformed hex signature in X-Iris-Signature")
                })?;
                if provided.len() != 32 {
                    return Err(AuthError::unauthenticated("invalid HMAC-SHA256 length"));
                }
                let payload = canonical_signing_payload(method, path, timestamp, nonce, body);
                let expected = hmac_sha256_bytes(secret, payload.as_bytes());
                let mut diff = 0u8;
                for (&a, &b) in expected.iter().zip(provided.iter()) {
                    diff |= a ^ b;
                }
                if diff != 0 {
                    return Err(AuthError::forbidden(
                        "HMAC-SHA256 signature verification failed",
                    ));
                }
                self.check_timestamp_and_nonce(hdr_key_id, timestamp, nonce, *max_skew_secs)?;
                Ok(AuthIdentity {
                    principal: format!("hmac:{key_id}"),
                    method: "hmac_sha256",
                    peer_cert_sha256: peer_cert_sha256.map(ToOwned::to_owned),
                    nonce: Some(nonce.to_owned()),
                })
            }
            ControlPlaneAuth::And(parts) => {
                let mut principals = Vec::with_capacity(parts.len());
                let mut nonce = None;
                for part in parts {
                    let id =
                        self.verify_policy(part, method, path, headers, body, peer_cert_sha256)?;
                    principals.push(id.principal);
                    if id.nonce.is_some() {
                        nonce = id.nonce;
                    }
                }
                Ok(AuthIdentity {
                    principal: principals.join("+"),
                    method: "multi",
                    peer_cert_sha256: peer_cert_sha256.map(ToOwned::to_owned),
                    nonce,
                })
            }
        }
    }

    fn check_timestamp_and_nonce(
        &self,
        key_id: &str,
        timestamp: u64,
        nonce: &str,
        max_skew_secs: u64,
    ) -> Result<(), AuthError> {
        let now = unix_now_secs();
        if timestamp.abs_diff(now) > max_skew_secs {
            return Err(AuthError::forbidden(format!(
                "request timestamp {timestamp} outside allowed skew ({max_skew_secs}s around {now})"
            )));
        }
        let expiry = timestamp.saturating_add(max_skew_secs);
        let mut cache = self.seen_nonces.lock().unwrap_or_else(|p| p.into_inner());
        cache.retain(|_, &mut exp| exp >= now);
        if cache.len() >= MAX_REPLAY_CACHE_ENTRIES {
            // Evict oldest expirations if saturated under heavy traffic.
            if let Some(oldest_key) = cache
                .iter()
                .min_by_key(|(_, &exp)| exp)
                .map(|(k, _)| k.clone())
            {
                cache.remove(&oldest_key);
            }
        }
        let key = (key_id.to_owned(), nonce.to_owned());
        if cache.contains_key(&key) {
            return Err(AuthError::forbidden("control-plane nonce replay detected"));
        }
        cache.insert(key, expiry);
        Ok(())
    }
}

fn extract_signed_headers(
    headers: &BTreeMap<String, String>,
) -> Result<(&str, u64, &str, &str), AuthError> {
    let key_id = headers
        .get("x-iris-key-id")
        .map(String::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AuthError::unauthenticated("missing X-Iris-Key-Id header"))?;
    let ts_raw = headers
        .get("x-iris-timestamp")
        .map(String::as_str)
        .ok_or_else(|| AuthError::unauthenticated("missing X-Iris-Timestamp header"))?;
    let timestamp = ts_raw
        .trim()
        .parse::<u64>()
        .map_err(|_| AuthError::unauthenticated("invalid X-Iris-Timestamp header"))?;
    let nonce = headers
        .get("x-iris-nonce")
        .map(String::as_str)
        .filter(|s| !s.is_empty() && s.len() <= 128)
        .ok_or_else(|| AuthError::unauthenticated("missing X-Iris-Nonce header"))?;
    let signature = headers
        .get("x-iris-signature")
        .map(String::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AuthError::unauthenticated("missing X-Iris-Signature header"))?;
    Ok((key_id, timestamp, nonce, signature))
}

pub fn canonical_signing_payload(
    method: &str,
    path: &str,
    timestamp: u64,
    nonce: &str,
    body: &[u8],
) -> String {
    let body_hash = sha256_hex(body);
    format!("{method}\n{path}\n{timestamp}\n{nonce}\n{body_hash}")
}

pub fn sign_control_request_ed25519(
    signing_key: &SigningKey,
    key_id: &str,
    method: &str,
    path: &str,
    body: &[u8],
    timestamp: u64,
    nonce: &str,
) -> Vec<(String, String)> {
    let payload = canonical_signing_payload(method, path, timestamp, nonce, body);
    let sig = signing_key.sign(payload.as_bytes());
    let sig_hex = hex_encode(&sig.to_bytes());
    vec![
        ("X-Iris-Key-Id".to_owned(), key_id.to_owned()),
        ("X-Iris-Timestamp".to_owned(), timestamp.to_string()),
        ("X-Iris-Nonce".to_owned(), nonce.to_owned()),
        ("X-Iris-Signature".to_owned(), sig_hex),
    ]
}

pub fn sign_control_request_hmac(
    secret: &[u8],
    key_id: &str,
    method: &str,
    path: &str,
    body: &[u8],
    timestamp: u64,
    nonce: &str,
) -> Vec<(String, String)> {
    let payload = canonical_signing_payload(method, path, timestamp, nonce, body);
    let mac = hmac_sha256_bytes(secret, payload.as_bytes());
    let sig_hex = hex_encode(&mac);
    vec![
        ("X-Iris-Key-Id".to_owned(), key_id.to_owned()),
        ("X-Iris-Timestamp".to_owned(), timestamp.to_string()),
        ("X-Iris-Nonce".to_owned(), nonce.to_owned()),
        ("X-Iris-Signature".to_owned(), sig_hex),
    ]
}

pub fn parse_ed25519_verifying_key_hex(hex: &str) -> Result<VerifyingKey, String> {
    let bytes =
        hex_decode(hex.trim()).ok_or_else(|| "Ed25519 public key must be valid hex".to_owned())?;
    let array: [u8; 32] = bytes
        .try_into()
        .map_err(|_| "Ed25519 public key must be 32 bytes (64 hex chars)".to_owned())?;
    VerifyingKey::from_bytes(&array).map_err(|e| format!("invalid Ed25519 public key: {e}"))
}

pub fn hmac_sha256_bytes(key: &[u8], data: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut k_block = [0u8; BLOCK];
    if key.len() > BLOCK {
        let digest = Sha256::digest(key);
        k_block[..32].copy_from_slice(&digest);
    } else {
        k_block[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; BLOCK];
    let mut opad = [0x5cu8; BLOCK];
    for i in 0..BLOCK {
        ipad[i] ^= k_block[i];
        opad[i] ^= k_block[i];
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(data);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    outer.finalize().into()
}

pub fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        use std::fmt::Write;
        let _ = write!(out, "{b:02x}");
    }
    out
}

pub fn hex_decode(text: &str) -> Option<Vec<u8>> {
    let text = text.trim();
    if !text.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(text.len() / 2);
    let bytes = text.as_bytes();
    for pair in bytes.as_chunks::<2>().0 {
        let hi = hex_nibble(pair[0])?;
        let lo = hex_nibble(pair[1])?;
        out.push((hi << 4) | lo);
    }
    Some(out)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}
