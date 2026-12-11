//! Ed25519 public/private key identity, persistent trust store, and replay-protected
//! signed remote-control messages for FlacCast.
//!
//! Every device (PC or Android) generates a persistent Ed25519 keypair once.
//! Remote settings changes (`CtrlSet`) MUST be signed by a trusted peer's private key
//! and carry a fresh timestamp + nonce to prevent unauthorized LAN tampering or replays.

use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use rand_core::{OsRng, RngCore};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub fn to_hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

pub fn from_hex(hex: &str) -> Option<Vec<u8>> {
    let h = hex.trim();
    if h.len() % 2 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(h.len() / 2);
    let bytes = h.as_bytes();
    for i in (0..bytes.len()).step_by(2) {
        let hi = (bytes[i] as char).to_digit(16)?;
        let lo = (bytes[i + 1] as char).to_digit(16)?;
        out.push(((hi << 4) | lo) as u8);
    }
    Some(out)
}

/// Short human-readable 12-hex-char fingerprint like `A3F1-9C4B-72E0`.
pub fn key_fingerprint(pubkey_bytes: &[u8; 32]) -> String {
    let hash = Sha256::digest(pubkey_bytes);
    let h = to_hex(&hash[..6]).to_uppercase();
    format!("{}-{}-{}", &h[0..4], &h[4..8], &h[8..12])
}

pub fn fingerprint_from_hex(pubkey_hex: &str) -> Option<String> {
    let bytes = from_hex(pubkey_hex)?;
    if bytes.len() != 32 {
        return None;
    }
    let arr: [u8; 32] = bytes.try_into().ok()?;
    Some(key_fingerprint(&arr))
}

#[derive(Debug, Clone)]
pub struct TrustedPeer {
    pub pubkey_hex: String,
    pub fingerprint: String,
    pub name: String,
}

#[derive(Debug, Clone)]
pub struct PendingTrustRequest {
    pub pubkey_hex: String,
    pub fingerprint: String,
    pub name: String,
    pub source_ip: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerifyOutcome {
    /// Signature valid and peer is in trusted list; contains verified command body & peer info.
    Authorized {
        pubkey_hex: String,
        peer_name: String,
        body: String,
    },
    /// Signature is cryptographically valid (peer truly owns this key), but peer is NOT trusted yet!
    UntrustedValidPeer {
        pubkey_hex: String,
        fingerprint: String,
        peer_name: String,
    },
    /// Malformed, invalid signature, stale timestamp, or replayed nonce.
    Rejected(&'static str),
}

pub struct DeviceTrustStore {
    dir: PathBuf,
    signing_key: SigningKey,
    pub device_name: String,
    /// Map: pubkey_hex -> peer_name
    trusted: BTreeMap<String, String>,
    /// Recent nonces for anti-replay protection
    seen_nonces: VecDeque<u64>,
}

impl DeviceTrustStore {
    /// Load or generate persistent Ed25519 keypair + trusted peers file in `dir`.
    pub fn load_or_create(dir: &Path, device_name: String) -> Self {
        let _ = fs::create_dir_all(dir);
        let key_path = dir.join("identity.key");
        let signing_key = load_signing_key(&key_path).unwrap_or_else(|| {
            let sk = SigningKey::generate(&mut OsRng);
            let _ = fs::write(&key_path, to_hex(&sk.to_bytes()));
            sk
        });

        let mut store = Self {
            dir: dir.to_path_buf(),
            signing_key,
            device_name: sanitize_label(&device_name),
            trusted: BTreeMap::new(),
            seen_nonces: VecDeque::with_capacity(256),
        };
        store.load_trusted();
        store
    }

    pub fn pubkey_bytes(&self) -> [u8; 32] {
        self.signing_key.verifying_key().to_bytes()
    }

    pub fn pubkey_hex(&self) -> String {
        to_hex(&self.pubkey_bytes())
    }

    pub fn fingerprint(&self) -> String {
        key_fingerprint(&self.pubkey_bytes())
    }

    pub fn is_trusted(&self, pubkey_hex: &str) -> bool {
        let k = pubkey_hex.trim().to_ascii_lowercase();
        // Device always trusts its own key too
        k == self.pubkey_hex() || self.trusted.contains_key(&k)
    }

    pub fn trust_peer(&mut self, pubkey_hex: &str, name: &str) -> bool {
        let k = pubkey_hex.trim().to_ascii_lowercase();
        let Some(bytes) = from_hex(&k) else {
            return false;
        };
        if bytes.len() != 32 {
            return false;
        }
        let arr: [u8; 32] = match bytes.try_into() {
            Ok(a) => a,
            Err(_) => return false,
        };
        if VerifyingKey::from_bytes(&arr).is_err() {
            return false;
        }
        self.trusted.insert(k, sanitize_label(name));
        self.save_trusted();
        true
    }

    pub fn untrust_peer(&mut self, pubkey_hex: &str) {
        let k = pubkey_hex.trim().to_ascii_lowercase();
        if self.trusted.remove(&k).is_some() {
            self.save_trusted();
        }
    }

    pub fn list_trusted(&self) -> Vec<TrustedPeer> {
        self.trusted
            .iter()
            .filter_map(|(hex, name)| {
                let fp = fingerprint_from_hex(hex)?;
                Some(TrustedPeer {
                    pubkey_hex: hex.clone(),
                    fingerprint: fp,
                    name: name.clone(),
                })
            })
            .collect()
    }

    fn load_trusted(&mut self) {
        let path = self.dir.join("trusted_peers.txt");
        let Ok(text) = fs::read_to_string(&path) else {
            return;
        };
        self.trusted.clear();
        for line in text.lines() {
            if let Some((hex, name)) = line.trim().split_once('|') {
                let k = hex.trim().to_ascii_lowercase();
                if k.len() == 64 && from_hex(&k).is_some() {
                    self.trusted.insert(k, sanitize_label(name));
                }
            }
        }
    }

    fn save_trusted(&self) {
        let path = self.dir.join("trusted_peers.txt");
        let mut content = String::new();
        for (hex, name) in &self.trusted {
            content.push_str(hex);
            content.push('|');
            content.push_str(name);
            content.push('\n');
        }
        let _ = fs::write(&path, content);
    }

    /// Sign a control command (or pair request) with our Ed25519 private key using local clock.
    pub fn sign_envelope(&self, body: &str) -> String {
        self.sign_envelope_at(body, now_unix_ms())
    }

    /// Sign a control command using an explicit Unix millisecond timestamp (e.g. peer-synced clock).
    pub fn sign_envelope_at(&self, body: &str, ts_ms: u64) -> String {
        let nonce = OsRng.next_u64();
        let msg = format!("{ts_ms}|{nonce}|{body}");
        let sig: Signature = self.signing_key.sign(msg.as_bytes());
        format!(
            "pub={}\nname={}\nts={ts_ms}\nnonce={nonce}\nsig={}\n---\n{body}",
            self.pubkey_hex(),
            self.device_name,
            to_hex(&sig.to_bytes())
        )
    }

    /// Verify a signed control envelope: checks Ed25519 signature, freshness (±120s),
    /// anti-replay nonce, and whether the sender's public key is in our trusted list.
    pub fn verify_envelope(&mut self, raw: &str) -> VerifyOutcome {
        let Some((header_part, body_part)) = raw.split_once("\n---\n") else {
            return VerifyOutcome::Rejected("missing envelope separator");
        };

        let mut pub_hex = "";
        let mut peer_name = "Unknown";
        let mut ts_ms: Option<u64> = None;
        let mut nonce: Option<u64> = None;
        let mut sig_hex = "";

        for line in header_part.lines() {
            if let Some((k, v)) = line.split_once('=') {
                match k.trim() {
                    "pub" => pub_hex = v.trim(),
                    "name" => peer_name = v.trim(),
                    "ts" => ts_ms = v.trim().parse().ok(),
                    "nonce" => nonce = v.trim().parse().ok(),
                    "sig" => sig_hex = v.trim(),
                    _ => {}
                }
            }
        }

        let (Some(ts), Some(n)) = (ts_ms, nonce) else {
            return VerifyOutcome::Rejected("missing ts/nonce");
        };

        // Check clock window (±120 seconds tolerates minor phone/PC clock skew)
        let now = now_unix_ms();
        let skew = now.abs_diff(ts);
        if skew > 120_000 {
            return VerifyOutcome::Rejected("timestamp out of range");
        }

        // Anti-replay nonce check
        if self.seen_nonces.contains(&n) {
            return VerifyOutcome::Rejected("replayed nonce");
        }

        let Some(pub_bytes_vec) = from_hex(pub_hex) else {
            return VerifyOutcome::Rejected("invalid pubkey hex");
        };
        let Ok(pub_bytes): Result<[u8; 32], _> = pub_bytes_vec.try_into() else {
            return VerifyOutcome::Rejected("invalid pubkey len");
        };
        let Ok(verifying_key) = VerifyingKey::from_bytes(&pub_bytes) else {
            return VerifyOutcome::Rejected("invalid ed25519 pubkey");
        };

        let Some(sig_bytes_vec) = from_hex(sig_hex) else {
            return VerifyOutcome::Rejected("invalid sig hex");
        };
        let Ok(sig_bytes): Result<[u8; 64], _> = sig_bytes_vec.try_into() else {
            return VerifyOutcome::Rejected("invalid sig len");
        };
        let signature = Signature::from_bytes(&sig_bytes);

        let msg = format!("{ts}|{n}|{body_part}");
        if verifying_key.verify(msg.as_bytes(), &signature).is_err() {
            return VerifyOutcome::Rejected("signature verification failed");
        }

        // Record nonce after signature verifies
        self.seen_nonces.push_back(n);
        if self.seen_nonces.len() > 256 {
            self.seen_nonces.pop_front();
        }

        let pub_lower = pub_hex.to_ascii_lowercase();
        if self.is_trusted(&pub_lower) {
            let known_name = self
                .trusted
                .get(&pub_lower)
                .cloned()
                .unwrap_or_else(|| sanitize_label(peer_name));
            VerifyOutcome::Authorized {
                pubkey_hex: pub_lower,
                peer_name: known_name,
                body: body_part.to_string(),
            }
        } else {
            VerifyOutcome::UntrustedValidPeer {
                pubkey_hex: pub_lower,
                fingerprint: key_fingerprint(&pub_bytes),
                peer_name: sanitize_label(peer_name),
            }
        }
    }
}

fn load_signing_key(path: &Path) -> Option<SigningKey> {
    let text = fs::read_to_string(path).ok()?;
    let bytes = from_hex(text.trim())?;
    let arr: [u8; 32] = bytes.try_into().ok()?;
    Some(SigningKey::from_bytes(&arr))
}

fn sanitize_label(s: &str) -> String {
    let clean: String = s
        .chars()
        .filter(|c| !c.is_control() && *c != '|' && *c != '=')
        .take(48)
        .collect();
    if clean.is_empty() {
        "FlacCast Device".to_string()
    } else {
        clean
    }
}

pub fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ed25519_trust_signing_and_replay_protection() {
        let dir_a = std::env::temp_dir().join("flaccast_auth_test_a");
        let dir_b = std::env::temp_dir().join("flaccast_auth_test_b");
        let _ = fs::remove_dir_all(&dir_a);
        let _ = fs::remove_dir_all(&dir_b);

        let phone = DeviceTrustStore::load_or_create(&dir_a, "Pixel 8 (Android)".into());
        let mut pc = DeviceTrustStore::load_or_create(&dir_b, "MyPC (PC)".into());

        // 1. Before trusting, PC verifies signature is authentic but returns UntrustedValidPeer
        let env1 = phone.sign_envelope("mode=send\ntx_start=1");
        match pc.verify_envelope(&env1) {
            VerifyOutcome::UntrustedValidPeer {
                pubkey_hex,
                fingerprint,
                peer_name,
            } => {
                assert_eq!(pubkey_hex, phone.pubkey_hex());
                assert_eq!(fingerprint, phone.fingerprint());
                assert_eq!(peer_name, "Pixel 8 (Android)");
            }
            other => panic!("expected UntrustedValidPeer, got {other:?}"),
        }

        // 2. Replaying the exact same envelope must be rejected
        assert_eq!(pc.verify_envelope(&env1), VerifyOutcome::Rejected("replayed nonce"));

        // 3. Trust phone's public key on PC -> new signed command is Authorized!
        assert!(pc.trust_peer(&phone.pubkey_hex(), "Pixel 8 (Android)"));
        let env2 = phone.sign_envelope("mode=send\ntx_start=1");
        match pc.verify_envelope(&env2) {
            VerifyOutcome::Authorized { body, .. } => assert_eq!(body, "mode=send\ntx_start=1"),
            other => panic!("expected Authorized, got {other:?}"),
        }

        // 4. Tampering with command body fails Ed25519 verification!
        let tampered = env2.replace("tx_start=1", "tx_start=0");
        assert!(matches!(
            pc.verify_envelope(&tampered),
            VerifyOutcome::Rejected(_)
        ));

        // 5. Persistence across reload
        let pc_reloaded = DeviceTrustStore::load_or_create(&dir_b, "MyPC (PC)".into());
        assert_eq!(pc_reloaded.pubkey_hex(), pc.pubkey_hex());
        assert!(pc_reloaded.is_trusted(&phone.pubkey_hex()));

        // 6. Clock skew (+3 hours) is rejected, then succeeds immediately when signed with server_ts
        let skewed_ts = now_unix_ms() + 3 * 3600 * 1000;
        let skewed_env = phone.sign_envelope_at("vol=80", skewed_ts);
        assert_eq!(
            pc.verify_envelope(&skewed_env),
            VerifyOutcome::Rejected("timestamp out of range")
        );
        let synced_env = phone.sign_envelope_at("vol=80", now_unix_ms());
        assert!(matches!(
            pc.verify_envelope(&synced_env),
            VerifyOutcome::Authorized { body, .. } if body == "vol=80"
        ));

        let _ = fs::remove_dir_all(&dir_a);
        let _ = fs::remove_dir_all(&dir_b);
    }
}
