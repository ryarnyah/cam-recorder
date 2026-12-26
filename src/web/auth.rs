//! Password authentication, HMAC-signed sessions, CSRF and login rate limiting.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use hmac_sha256::HMAC;
use http::HeaderMap;
use pbkdf2::pbkdf2_hmac;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::config::{PBKDF2_ITERATIONS, WebConfig};
use crate::v4l2::now_ms;

pub const SESSION_COOKIE: &str = "camrec_session";
pub const CSRF_COOKIE: &str = "camrec_csrf";
pub const CSRF_HEADER: &str = "x-csrf-token";

const MAX_FAILED_ATTEMPTS: u32 = 5;
const ATTEMPT_WINDOW: Duration = Duration::from_secs(60);
const MAX_REVOKED_SESSIONS: usize = 65_536;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    pub csrf: String,
    pub expires_ms: i64,
}

#[derive(Debug, Clone)]
struct PasswordHash {
    rounds: u32,
    salt: Vec<u8>,
    hash: [u8; 32],
}

/// Formats a PBKDF2-HMAC-SHA256 password hash for `web.password_hash`.
pub fn hash_password(password: &str, rounds: u32) -> String {
    let rounds = rounds.clamp(100_000, 2_000_000);
    let mut salt = [0u8; 16];
    rand::rng().fill_bytes(&mut salt);
    let mut hash = [0u8; 32];
    pbkdf2_hmac::<Sha256>(password.as_bytes(), &salt, rounds, &mut hash);
    format!(
        "pbkdf2-sha256${rounds}${}${}",
        STANDARD.encode(salt),
        STANDARD.encode(hash)
    )
}

fn derive(password: &str, salt: &[u8], rounds: u32) -> [u8; 32] {
    let mut out = [0u8; 32];
    pbkdf2_hmac::<Sha256>(password.as_bytes(), salt, rounds, &mut out);
    out
}

fn parse_hash(encoded: &str) -> Result<PasswordHash> {
    let parts: Vec<&str> = encoded.split('$').collect();
    if parts.len() != 4 || parts[0] != "pbkdf2-sha256" {
        bail!("password_hash must be pbkdf2-sha256$<rounds>$<salt_b64>$<hash_b64>");
    }
    let rounds: u32 = parts[1].parse().context("invalid PBKDF2 rounds")?;
    if !(100_000..=2_000_000).contains(&rounds) {
        bail!("PBKDF2 rounds must be between 100000 and 2000000");
    }
    let salt = STANDARD.decode(parts[2]).context("invalid salt base64")?;
    let hash_bytes = STANDARD.decode(parts[3]).context("invalid hash base64")?;
    if salt.len() < 8 || hash_bytes.len() != 32 {
        bail!("invalid PBKDF2 salt or digest length");
    }
    let mut hash = [0u8; 32];
    hash.copy_from_slice(&hash_bytes);
    Ok(PasswordHash { rounds, salt, hash })
}

impl PasswordHash {
    fn verify(&self, password: &str) -> bool {
        let candidate = derive(password, &self.salt, self.rounds);
        bool::from(candidate.ct_eq(&self.hash))
    }
}

struct Attempt {
    failures: u32,
    window_start: Instant,
}

pub struct Auth {
    username: String,
    password_hash: PasswordHash,
    secret: [u8; 32],
    ttl_secs: u64,
    attempts: Mutex<HashMap<IpAddr, Attempt>>,
    /// SHA-256 of revoked session tokens -> token expiry in ms since Unix epoch.
    revoked: Mutex<HashMap<[u8; 32], i64>>,
}

impl Auth {
    pub fn new(cfg: &WebConfig) -> Result<Self> {
        let password_hash = match (&cfg.password_hash, &cfg.password) {
            (Some(hash), _) => parse_hash(hash)?,
            (None, Some(password)) => {
                tracing::warn!(
                    "web.password is set in plaintext; generate a hash with --hash-password and use web.password_hash instead"
                );
                let hash_str = hash_password(password, PBKDF2_ITERATIONS);
                parse_hash(&hash_str)?
            }
            (None, None) => bail!("no web password configured"),
        };
        let mut secret = [0u8; 32];
        if let Some(encoded) = &cfg.session_secret {
            let bytes = STANDARD.decode(encoded).context("invalid session_secret")?;
            if bytes.len() < 32 {
                bail!("session_secret must decode to at least 32 bytes");
            }
            secret.copy_from_slice(&bytes[..32]);
        } else {
            rand::rng().fill_bytes(&mut secret);
            tracing::info!("generated ephemeral session secret (sessions expire on restart)");
        }
        Ok(Self {
            username: cfg.username.clone(),
            password_hash,
            secret,
            ttl_secs: cfg.session_ttl_secs,
            attempts: Mutex::new(HashMap::new()),
            revoked: Mutex::new(HashMap::new()),
        })
    }

    pub fn verify_credentials(&self, username: &str, password: &str) -> bool {
        let user_ok = bool::from(username.as_bytes().ct_eq(self.username.as_bytes()));
        let pass_ok = self.password_hash.verify(password);
        user_ok & pass_ok
    }

    pub fn create_session(&self) -> (String, Session) {
        let expires_ms = now_ms() + (self.ttl_secs as i64) * 1000;
        let mut nonce = [0u8; 16];
        let mut csrf_bytes = [0u8; 24];
        let mut rng = rand::rng();
        rng.fill_bytes(&mut nonce);
        rng.fill_bytes(&mut csrf_bytes);
        let nonce = URL_SAFE_NO_PAD.encode(nonce);
        let csrf = URL_SAFE_NO_PAD.encode(csrf_bytes);
        let sig = self.sign(expires_ms, &nonce, &csrf);
        let token = format!(
            "{expires_ms}.{nonce}.{csrf}.{}",
            URL_SAFE_NO_PAD.encode(sig)
        );
        (token, Session { csrf, expires_ms })
    }

    fn sign(&self, expires_ms: i64, nonce: &str, csrf: &str) -> [u8; 32] {
        let mut mac = HMAC::new(self.secret);
        mac.update(b"camrec-session:v1|");
        mac.update(expires_ms.to_string().as_bytes());
        mac.update(b"|");
        mac.update(nonce.as_bytes());
        mac.update(b"|");
        mac.update(csrf.as_bytes());
        mac.finalize()
    }

    /// Revokes a session token so it cannot be replayed after logout.
    pub fn revoke(&self, token: &str) {
        let digest: [u8; 32] = Sha256::digest(token.as_bytes()).into();
        let now = now_ms();
        // Only unexpired tokens need revocation; parse the signed expiry from the token so
        // entries can be pruned safely once they would no longer pass verify_session().
        let expires_ms = token
            .split('.')
            .next()
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(now + (self.ttl_secs as i64) * 1000)
            .min(now + 86_400_000 * 31);
        if expires_ms <= now {
            return; // already expired; verify_session() rejects it anyway
        }
        let mut revoked = self.revoked.lock().unwrap();
        revoked.retain(|_, expires| *expires > now);
        if revoked.len() >= MAX_REVOKED_SESSIONS {
            // Extremely unlikely in normal use; drop the entry closest to expiry rather than
            // clearing all revocations (which would resurrect logged-out sessions).
            if let Some(oldest) = revoked
                .iter()
                .min_by_key(|(_, expires)| **expires)
                .map(|(digest, _)| *digest)
            {
                revoked.remove(&oldest);
            }
        }
        revoked.insert(digest, expires_ms);
    }

    pub fn verify_session(&self, token: &str) -> Option<Session> {
        let digest: [u8; 32] = Sha256::digest(token.as_bytes()).into();
        if self.revoked.lock().unwrap().contains_key(&digest) {
            return None;
        }
        let parts: Vec<&str> = token.split('.').collect();
        if parts.len() != 4 {
            return None;
        }
        let expires_ms: i64 = parts[0].parse().ok()?;
        if expires_ms <= now_ms() {
            return None;
        }
        // Cap session lifetime to prevent tokens with absurd expiry values.
        if expires_ms > now_ms() + 86_400_000 * 31 {
            return None;
        }
        let sig = URL_SAFE_NO_PAD.decode(parts[3]).ok()?;
        if sig.len() != 32 {
            return None;
        }
        let expected = self.sign(expires_ms, parts[1], parts[2]);
        if !bool::from(sig.as_slice().ct_eq(expected.as_slice())) {
            return None;
        }
        let csrf = parts[2].to_string();
        if URL_SAFE_NO_PAD.decode(&csrf).is_err() {
            return None;
        }
        Some(Session { csrf, expires_ms })
    }

    /// Validates the per-session CSRF header and same-origin request properties.
    pub fn is_valid_mutation(&self, headers: &HeaderMap, session: &Session) -> bool {
        let Some(header_token) = headers.get(CSRF_HEADER).and_then(|v| v.to_str().ok()) else {
            return false;
        };
        if !bool::from(header_token.as_bytes().ct_eq(session.csrf.as_bytes())) {
            return false;
        }
        if let Some(cookie_token) = cookie_value(headers, CSRF_COOKIE) {
            if !bool::from(cookie_token.as_bytes().ct_eq(session.csrf.as_bytes())) {
                return false;
            }
        }
        valid_origin(headers)
    }

    pub fn rate_limited(&self, ip: IpAddr) -> bool {
        let mut attempts = self.attempts.lock().unwrap();
        let now = Instant::now();
        attempts.retain(|_, a| now.duration_since(a.window_start) < ATTEMPT_WINDOW);
        attempts
            .get(&ip)
            .is_some_and(|a| a.failures >= MAX_FAILED_ATTEMPTS)
    }

    pub fn record_failure(&self, ip: IpAddr) {
        let mut attempts = self.attempts.lock().unwrap();
        let entry = attempts.entry(ip).or_insert(Attempt {
            failures: 0,
            window_start: Instant::now(),
        });
        if entry.window_start.elapsed() >= ATTEMPT_WINDOW {
            entry.failures = 0;
            entry.window_start = Instant::now();
        }
        entry.failures += 1;
    }

    pub fn clear_failures(&self, ip: IpAddr) {
        self.attempts.lock().unwrap().remove(&ip);
    }

    pub fn ttl_secs(&self) -> u64 {
        self.ttl_secs
    }
}

/// Rejects cross-site browser requests using Origin and Sec-Fetch-Site headers.
pub fn valid_origin(headers: &HeaderMap) -> bool {
    if let Some(site) = headers.get("sec-fetch-site").and_then(|v| v.to_str().ok()) {
        if site != "same-origin" && site != "none" {
            return false;
        }
    }
    if let Some(origin) = headers.get("origin").and_then(|v| v.to_str().ok()) {
        let Some(host) = headers.get("host").and_then(|v| v.to_str().ok()) else {
            return false;
        };
        if origin != format!("https://{host}") {
            return false;
        }
    }
    true
}

pub fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    for value in headers.get_all("cookie") {
        let Ok(s) = value.to_str() else { continue };
        for part in s.split(';') {
            let part = part.trim();
            if let Some((k, v)) = part.split_once('=') {
                if k.trim() == name {
                    return Some(v.trim().to_string());
                }
            }
        }
    }
    None
}

pub fn session_cookie(token: &str, ttl_secs: u64) -> String {
    format!(
        "{SESSION_COOKIE}={token}; Path=/; Max-Age={ttl_secs}; HttpOnly; Secure; SameSite=Strict"
    )
}

pub fn csrf_cookie(csrf: &str, ttl_secs: u64) -> String {
    format!("{CSRF_COOKIE}={csrf}; Path=/; Max-Age={ttl_secs}; Secure; SameSite=Strict")
}

pub fn clear_session_cookie() -> String {
    format!("{SESSION_COOKIE}=; Path=/; Max-Age=0; HttpOnly; Secure; SameSite=Strict")
}

pub fn clear_csrf_cookie() -> String {
    format!("{CSRF_COOKIE}=; Path=/; Max-Age=0; Secure; SameSite=Strict")
}

/// Constant-time-ish delay to slow down online password guessing.
pub async fn login_delay() {
    tokio::time::sleep(Duration::from_millis(350)).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::HeaderValue;

    fn test_auth() -> Auth {
        let hash = hash_password("s3cr3t-pass", 100_000);
        Auth::new(&WebConfig {
            password: None,
            password_hash: Some(hash),
            session_secret: Some(STANDARD.encode([42u8; 32])),
            session_ttl_secs: 3600,
            ..WebConfig::default()
        })
        .unwrap()
    }

    #[test]
    fn password_hash_verifies() {
        let auth = test_auth();
        assert!(auth.verify_credentials("admin", "s3cr3t-pass"));
        assert!(!auth.verify_credentials("admin", "wrong"));
        assert!(!auth.verify_credentials("other", "s3cr3t-pass"));
        assert!(parse_hash("not-a-hash").is_err());
    }

    #[test]
    fn session_signature_and_tampering() {
        let auth = test_auth();
        let (token, session) = auth.create_session();
        assert_eq!(auth.verify_session(&token).unwrap().csrf, session.csrf);
        let mut tampered = token.clone();
        tampered.pop();
        tampered.push(if token.ends_with('A') { 'B' } else { 'A' });
        assert!(auth.verify_session(&tampered).is_none());
        let forged = format!("{}.AAAA.AAAA.AAAA", now_ms() + 60_000);
        assert!(auth.verify_session(&forged).is_none());
        let expired = "1.AAAA.AAAA.AAAA".to_string();
        assert!(auth.verify_session(&expired).is_none());
    }

    #[test]
    fn logout_revokes_session() {
        let auth = test_auth();
        let (token, _) = auth.create_session();
        assert!(auth.verify_session(&token).is_some());
        auth.revoke(&token);
        assert!(auth.verify_session(&token).is_none());
    }

    #[test]
    fn revocations_survive_many_logouts_and_prune_expired_entries() {
        let auth = test_auth();
        let tokens: Vec<String> = (0..5000).map(|_| auth.create_session().0).collect();
        for token in &tokens {
            auth.revoke(token);
        }
        // None of the revoked sessions may become valid again.
        for token in &tokens {
            assert!(auth.verify_session(token).is_none());
        }
        // Expired revocations are pruned on the next revoke without dropping live ones.
        let expired = "1.AAAA.AAAA.AAAA".to_string();
        auth.revoke(&expired);
        assert_eq!(auth.revoked.lock().unwrap().len(), 5000);
        assert!(auth.verify_session(&tokens[0]).is_none());
    }

    #[test]
    fn csrf_and_origin_validation() {
        let auth = test_auth();
        let (_, session) = auth.create_session();
        let mut headers = HeaderMap::new();
        headers.insert("host", HeaderValue::from_static("cam.local:8443"));
        headers.insert("origin", HeaderValue::from_static("https://cam.local:8443"));
        headers.insert(CSRF_HEADER, HeaderValue::from_str(&session.csrf).unwrap());
        headers.insert("sec-fetch-site", HeaderValue::from_static("same-origin"));
        assert!(auth.is_valid_mutation(&headers, &session));

        headers.insert("origin", HeaderValue::from_static("https://evil.example"));
        assert!(!auth.is_valid_mutation(&headers, &session));
        headers.insert("origin", HeaderValue::from_static("https://cam.local:8443"));
        headers.insert(CSRF_HEADER, HeaderValue::from_static("wrong"));
        assert!(!auth.is_valid_mutation(&headers, &session));
        headers.insert(CSRF_HEADER, HeaderValue::from_str(&session.csrf).unwrap());
        headers.insert("sec-fetch-site", HeaderValue::from_static("cross-site"));
        assert!(!auth.is_valid_mutation(&headers, &session));
    }

    #[test]
    fn rate_limit_blocks_after_five_failures() {
        let auth = test_auth();
        let ip: IpAddr = "203.0.113.7".parse().unwrap();
        for _ in 0..5 {
            assert!(!auth.rate_limited(ip));
            auth.record_failure(ip);
        }
        assert!(auth.rate_limited(ip));
        auth.clear_failures(ip);
        assert!(!auth.rate_limited(ip));
    }

    #[test]
    fn parses_cookies() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "cookie",
            HeaderValue::from_static("foo=bar; camrec_session=abc.def"),
        );
        assert_eq!(
            cookie_value(&headers, SESSION_COOKIE).as_deref(),
            Some("abc.def")
        );
        assert_eq!(cookie_value(&headers, "foo").as_deref(), Some("bar"));
    }
}
