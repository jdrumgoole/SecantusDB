//! `secantus-auth` — the SCRAM-SHA-256 server-side mechanism (R5).
//!
//! A faithful, pure-Rust port of the SCRAM core of `src/secantus/auth.py`
//! (RFC 5802 / RFC 7677): credential derivation and the
//! `begin_scram` → `continue_scram` server handshake. The auth *command*
//! handlers (`saslStart` / `saslContinue` / `createUser` / …), user storage,
//! and per-connection auth state wire this in (R5b+).
//!
//! **Scope:** SCRAM-SHA-256 (the modern driver default) and SCRAM-SHA-1, with
//! MongoDB's legacy MD5 password prepass -- mongod 8.2 still creates both for
//! every user by default and authenticates either (measured 2026-09-30).
//!
//! **`saslprep`:** RFC 4013 SASLprep is applied to every password (mapping
//! table B.1 → nothing and C.1.2 → ASCII space, NFKC normalisation, the
//! prohibited-table + bidirectional checks). ASCII passwords are unaffected,
//! and non-ASCII passwords hash identically to a SASLprep-compliant client
//! (pymongo) and to the Python server's `auth.saslprep`.

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

/// MongoDB's default SCRAM-SHA-256 iteration count.
pub const DEFAULT_ITERATIONS: u32 = 15_000;
/// Server-nonce length in bytes (base64-encoded into the nonce string).
const NONCE_BYTES: usize = 24;
/// Salt length in bytes for SCRAM-SHA-256 (RFC 7677).
const SALT_BYTES: usize = 28;

type HmacSha256 = Hmac<Sha256>;
type HmacSha1 = Hmac<sha1::Sha1>;

/// MongoDB's default SCRAM-SHA-1 iteration count (mongod 8.2.11 stores 10000).
pub const DEFAULT_ITERATIONS_SHA1: u32 = 10_000;
/// Salt length in bytes for SCRAM-SHA-1 (mongod stores 16).
const SALT_BYTES_SHA1: usize = 16;

/// Which SCRAM hash a conversation runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mechanism {
    Sha1,
    #[default]
    Sha256,
}

impl Mechanism {
    /// The SASL mechanism name.
    pub fn name(self) -> &'static str {
        match self {
            Mechanism::Sha1 => "SCRAM-SHA-1",
            Mechanism::Sha256 => "SCRAM-SHA-256",
        }
    }

    /// The mechanism a SASL name selects, if it is one of these.
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "SCRAM-SHA-1" => Some(Mechanism::Sha1),
            "SCRAM-SHA-256" => Some(Mechanism::Sha256),
            _ => None,
        }
    }

    fn hmac(self, key: &[u8], msg: &[u8]) -> Vec<u8> {
        match self {
            Mechanism::Sha1 => {
                let mut mac = HmacSha1::new_from_slice(key).expect("HMAC accepts any key length");
                mac.update(msg);
                mac.finalize().into_bytes().to_vec()
            }
            Mechanism::Sha256 => hmac(key, msg),
        }
    }

    fn hash(self, data: &[u8]) -> Vec<u8> {
        match self {
            Mechanism::Sha1 => sha1::Sha1::digest(data).to_vec(),
            Mechanism::Sha256 => Sha256::digest(data).to_vec(),
        }
    }
}

/// Derive SCRAM-SHA-1 credentials as MongoDB does.
///
/// SCRAM-SHA-1 in MongoDB hashes a PREPASS of the password, not the password:
/// `hex(MD5("<username>:mongo:<password>"))`, with no SASLprep -- which is why
/// it needs the username. The rest is RFC 5802 over HMAC-SHA-1. `salt` /
/// `iterations` default to a fresh 16-byte salt and 10000.
pub fn derive_credentials_sha1(
    username: &str,
    password: &str,
    iterations: Option<u32>,
    salt: Option<Vec<u8>>,
) -> StoredCredentials {
    let digest = md5::Md5::digest(format!("{username}:mongo:{password}").as_bytes());
    let prepass: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    derive_credentials_sha1_digested(&prepass, iterations, salt)
}

/// Derive SCRAM-SHA-1 credentials from a password the CLIENT already
/// digested: the `hex(MD5("<username>:mongo:<password>"))` that `createUser`
/// / `updateUser` take as `pwd` under `digestPassword: false` (mongod 8.2.11
/// allows that for SCRAM-SHA-1 only).
pub fn derive_credentials_sha1_digested(
    prepass: &str,
    iterations: Option<u32>,
    salt: Option<Vec<u8>>,
) -> StoredCredentials {
    let iterations = iterations.unwrap_or(DEFAULT_ITERATIONS_SHA1);
    let salt = salt.unwrap_or_else(|| {
        let bytes: [u8; SALT_BYTES_SHA1] = rand::random();
        bytes.to_vec()
    });
    let mut salted = [0u8; 20];
    pbkdf2::pbkdf2_hmac::<sha1::Sha1>(prepass.as_bytes(), &salt, iterations, &mut salted);
    let client_key = Mechanism::Sha1.hmac(&salted, b"Client Key");
    StoredCredentials {
        iteration_count: iterations,
        salt,
        stored_key: Mechanism::Sha1.hash(&client_key),
        server_key: Mechanism::Sha1.hmac(&salted, b"Server Key"),
    }
}

/// A SCRAM authentication failure. The `Display` text is internal; the command
/// layer maps it to `AuthenticationFailed` (18) on the wire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthError(pub String);

impl std::fmt::Display for AuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}
impl std::error::Error for AuthError {}

fn err(msg: &str) -> AuthError {
    AuthError(msg.to_string())
}

/// The stored SCRAM credentials for a user (RFC 5802 §3). The plaintext password
/// never persists — only the salt, iteration count, and derived keys.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredCredentials {
    pub iteration_count: u32,
    pub salt: Vec<u8>,
    pub stored_key: Vec<u8>,
    pub server_key: Vec<u8>,
}

/// SASLprep a password per RFC 4013 (a stringprep profile): map table B.1 to
/// nothing and C.1.2 to ASCII space, NFKC-normalise, then enforce the
/// prohibited-character tables and the bidirectional check. ASCII passwords are
/// the identity; non-ASCII passwords are normalised so they hash identically to
/// a compliant client. A prohibited character or a bidi violation is an
/// `AuthError`. Mirrors `secantus.auth.saslprep`.
fn saslprep(password: &str) -> Result<Vec<u8>, AuthError> {
    stringprep::saslprep(password)
        .map(|s| s.into_owned().into_bytes())
        .map_err(|e| err(&format!("SASLprep: {e}")))
}

/// SCRAM-SHA-256's `SaltedPassword` (RFC 5802 section 3):
/// `PBKDF2(HMAC-SHA-256, SASLprep(password), salt, iterations)`. What both
/// ends of a conversation derive their keys from: the server when it stores
/// a user ([`derive_credentials`]), and a SCRAM client when it answers the
/// server's challenge (the admin console's login, `secantus-admin`).
///
/// Errors only when the password fails RFC 4013 SASLprep.
pub fn salted_password(
    password: &str,
    salt: &[u8],
    iterations: u32,
) -> Result<[u8; 32], AuthError> {
    let prepped = saslprep(password)?;
    let mut salted = [0u8; 32];
    pbkdf2::pbkdf2_hmac::<Sha256>(&prepped, salt, iterations, &mut salted);
    Ok(salted)
}

/// Derive SCRAM-SHA-256 credentials from a plaintext password.
///
/// `SaltedPassword = PBKDF2(HMAC-SHA-256, SASLprep(password), salt, iterations)`,
/// `ClientKey = HMAC(SaltedPassword, "Client Key")`,
/// `StoredKey = SHA-256(ClientKey)`,
/// `ServerKey = HMAC(SaltedPassword, "Server Key")`.
///
/// `salt` / `iterations` default to a fresh 28-byte salt and 15000 when `None`.
///
/// Errors only when the password fails RFC 4013 SASLprep (a prohibited
/// character or a bidirectional-check violation).
pub fn derive_credentials(
    password: &str,
    iterations: Option<u32>,
    salt: Option<Vec<u8>>,
) -> Result<StoredCredentials, AuthError> {
    let iterations = iterations.unwrap_or(DEFAULT_ITERATIONS);
    let salt = salt.unwrap_or_else(|| {
        let bytes: [u8; SALT_BYTES] = rand::random();
        bytes.to_vec()
    });
    let salted = salted_password(password, &salt, iterations)?;
    let client_key = hmac(&salted, b"Client Key");
    let stored_key = Sha256::digest(&client_key).to_vec();
    let server_key = hmac(&salted, b"Server Key");
    Ok(StoredCredentials {
        iteration_count: iterations,
        salt,
        stored_key,
        server_key,
    })
}

impl StoredCredentials {
    /// Base64 of the salt / stored key / server key, for the stored user record
    /// (`{SCRAM-SHA-256: {iterationCount, salt, storedKey, serverKey}}`).
    pub fn salt_b64(&self) -> String {
        B64.encode(&self.salt)
    }
    pub fn stored_key_b64(&self) -> String {
        B64.encode(&self.stored_key)
    }
    pub fn server_key_b64(&self) -> String {
        B64.encode(&self.server_key)
    }

    /// Reconstruct credentials from the stored base64 record fields.
    pub fn from_b64(
        iteration_count: u32,
        salt_b64: &str,
        stored_key_b64: &str,
        server_key_b64: &str,
    ) -> Result<Self, AuthError> {
        Ok(StoredCredentials {
            iteration_count,
            salt: B64
                .decode(salt_b64)
                .map_err(|_| err("invalid stored salt base64"))?,
            stored_key: B64
                .decode(stored_key_b64)
                .map_err(|_| err("invalid storedKey base64"))?,
            server_key: B64
                .decode(server_key_b64)
                .map_err(|_| err("invalid serverKey base64"))?,
        })
    }
}

/// Per-conversation SCRAM state across one `saslStart` → `saslContinue`.
#[derive(Debug, Clone)]
pub struct ScramState {
    pub conversation_id: i32,
    pub db_name: String,
    pub username: String,
    pub creds: StoredCredentials,
    pub server_nonce: String,
    pub client_first_bare: Vec<u8>,
    pub server_first: Vec<u8>,
    /// Whether the looked-up user actually existed (the proof still runs when
    /// not, for constant-time-ish behaviour, then fails — matching mongod).
    pub user_exists: bool,
    pub step: u8,
    /// The hash this conversation runs.
    pub mechanism: Mechanism,
}

/// Process a SCRAM client-first message → `(server-first payload, state)`.
///
/// `creds` is the looked-up credentials for `(db, user)`, or `None` if the user
/// doesn't exist — in which case fabricated credentials let the handshake finish
/// and fail only at the proof step (mongod's timing).
pub fn begin_scram(
    conversation_id: i32,
    db_name: &str,
    payload: &[u8],
    creds: Option<StoredCredentials>,
) -> Result<(Vec<u8>, ScramState), AuthError> {
    begin(
        conversation_id,
        db_name,
        payload,
        creds,
        false,
        Mechanism::Sha256,
    )
}

/// `begin_scram` for a chosen mechanism (SCRAM-SHA-1 or SCRAM-SHA-256).
pub fn begin_scram_with(
    conversation_id: i32,
    db_name: &str,
    payload: &[u8],
    creds: Option<StoredCredentials>,
    mechanism: Mechanism,
) -> Result<(Vec<u8>, ScramState), AuthError> {
    begin(conversation_id, db_name, payload, creds, false, mechanism)
}

/// `begin_scram` as PostgreSQL's SASL exchange runs it. Two differences from
/// MongoDB's: the client-first message carries an EMPTY user name (`n=,`),
/// because the server takes the user from the startup packet, and a client
/// that supports channel binding the server did not offer sends the `y,,`
/// GS2 header rather than `n,,`. Both are part of the bare message the proof
/// is computed over, so neither may be rewritten -- only accepted.
pub fn begin_scram_pg(
    payload: &[u8],
    creds: Option<StoredCredentials>,
) -> Result<(Vec<u8>, ScramState), AuthError> {
    begin(0, "", payload, creds, true, Mechanism::Sha256)
}

fn begin(
    conversation_id: i32,
    db_name: &str,
    payload: &[u8],
    creds: Option<StoredCredentials>,
    postgres: bool,
    mechanism: Mechanism,
) -> Result<(Vec<u8>, ScramState), AuthError> {
    let header_ok = payload.starts_with(b"n,") || (postgres && payload.starts_with(b"y,"));
    if !header_ok {
        return Err(err("invalid SCRAM client-first: expected GS2 header 'n,,'"));
    }
    // Skip the GS2 header ("n,," — no channel binding / authzid) to the bare.
    let gs2_end = payload[2..]
        .iter()
        .position(|&b| b == b',')
        .map(|i| i + 2)
        .ok_or_else(|| err("invalid SCRAM client-first: malformed GS2 header"))?;
    let bare = payload[gs2_end + 1..].to_vec();
    let attrs = parse_attrs(&bare);
    // An undecodable name is no user: the "missing user" refusal below.
    let username = attrs
        .get("n")
        .and_then(|n| unescape_saslname(n))
        .unwrap_or_default();
    let client_nonce = attrs.get("r").cloned().unwrap_or_default();
    if (username.is_empty() && !postgres) || client_nonce.is_empty() {
        return Err(err("invalid SCRAM client-first: missing user or nonce"));
    }

    let (creds, user_exists) = match creds {
        Some(c) => (c, true),
        None => {
            // Fabricate same-shape creds so the proof step (not the lookup)
            // surfaces the failure.
            let fake: [u8; 16] = rand::random();
            let fake_creds = match mechanism {
                Mechanism::Sha1 => {
                    derive_credentials_sha1(&username, &B64.encode(fake), None, None)
                }
                // The base64 alphabet is pure ASCII, so SASLprep never fails here.
                Mechanism::Sha256 => derive_credentials(&B64.encode(fake), None, None)
                    .expect("base64 nonce is ASCII and saslpreps cleanly"),
            };
            (fake_creds, false)
        }
    };

    let server_nonce_bytes: [u8; NONCE_BYTES] = rand::random();
    let server_nonce = B64.encode(server_nonce_bytes);
    let combined_nonce = format!("{client_nonce}{server_nonce}");
    let salt_b64 = B64.encode(&creds.salt);
    let server_first = format!(
        "r={combined_nonce},s={salt_b64},i={}",
        creds.iteration_count
    )
    .into_bytes();

    let state = ScramState {
        conversation_id,
        db_name: db_name.to_string(),
        username,
        creds,
        server_nonce,
        client_first_bare: bare,
        server_first: server_first.clone(),
        user_exists,
        step: 1,
        mechanism,
    };
    Ok((server_first, state))
}

/// Process a SCRAM client-final message → server-final `v=...` payload.
/// Verifies the client proof; any mismatch (wrong password, unknown user,
/// malformed input) is an `AuthError`.
pub fn continue_scram(state: &mut ScramState, payload: &[u8]) -> Result<Vec<u8>, AuthError> {
    if state.step != 1 {
        return Err(err("SCRAM conversation out of order"));
    }
    let attrs = parse_attrs(payload);
    let client_proof_b64 = attrs.get("p").cloned().unwrap_or_default();
    let received_nonce = attrs.get("r").cloned().unwrap_or_default();
    if client_proof_b64.is_empty() {
        return Err(err("invalid SCRAM client-final: missing proof"));
    }
    if !received_nonce.ends_with(&state.server_nonce) {
        return Err(err("invalid SCRAM nonce"));
    }

    // client-final-without-proof = the message minus the `p=` attribute.
    let without_proof: Vec<&[u8]> = payload
        .split(|&b| b == b',')
        .filter(|seg| !seg.starts_with(b"p="))
        .collect();
    let client_final_without_proof = without_proof.join(&b","[..]);

    let mut auth_message = state.client_first_bare.clone();
    auth_message.push(b',');
    auth_message.extend_from_slice(&state.server_first);
    auth_message.push(b',');
    auth_message.extend_from_slice(&client_final_without_proof);

    let mech = state.mechanism;
    let client_signature = mech.hmac(&state.creds.stored_key, &auth_message);
    let client_proof = B64
        .decode(client_proof_b64.as_bytes())
        .map_err(|_| err("invalid SCRAM client proof encoding"))?;
    if client_proof.len() != client_signature.len() {
        return Err(err("authentication failed"));
    }
    let received_client_key: Vec<u8> = client_proof
        .iter()
        .zip(client_signature.iter())
        .map(|(a, b)| a ^ b)
        .collect();
    let expected_stored = mech.hash(&received_client_key);
    if !constant_time_eq(&expected_stored, &state.creds.stored_key) || !state.user_exists {
        return Err(err("authentication failed"));
    }

    let server_signature = mech.hmac(&state.creds.server_key, &auth_message);
    state.step = 2;
    Ok(format!("v={}", B64.encode(server_signature)).into_bytes())
}

/// HMAC-SHA-256(key, msg).
fn hmac(key: &[u8], msg: &[u8]) -> Vec<u8> {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(msg);
    mac.finalize().into_bytes().to_vec()
}

/// Constant-time byte-slice equality (guards the proof check against timing
/// oracles even when the user doesn't exist). Delegates to the `subtle` crate
/// so both the length comparison and the content comparison are constant-time.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.ct_eq(b).into()
}

/// Peek the username (`n=`) out of a SCRAM client-first payload, so the caller
/// can look up the user's credentials before `begin_scram`. Returns `None` if
/// the payload is malformed or carries no username.
pub fn peek_username(payload: &[u8]) -> Option<String> {
    if !payload.starts_with(b"n,") {
        return None;
    }
    let gs2_end = payload[2..]
        .iter()
        .position(|&b| b == b',')
        .map(|i| i + 2)?;
    let bare = &payload[gs2_end + 1..];
    parse_attrs(bare)
        .get("n")
        .and_then(|n| unescape_saslname(n))
}

/// The user name a SCRAM client sent, decoded: RFC 5802's `saslname` writes
/// `,` as `=2C` and `=` as `=3D`, since both are the message's own
/// separators, and every other `=` is malformed (`None`). A user named
/// `a,b` or `a=b` logs in on mongod 8.2.11; with the name left encoded the
/// lookup here was for `a=2Cb`, and such a user could never authenticate
/// (measured 2026-12-20).
fn unescape_saslname(name: &str) -> Option<String> {
    let mut out = String::with_capacity(name.len());
    let mut rest = name;
    while let Some(at) = rest.find('=') {
        out.push_str(&rest[..at]);
        match rest.get(at + 1..at + 3) {
            Some("2C") => out.push(','),
            Some("3D") => out.push('='),
            _ => return None,
        }
        rest = &rest[at + 3..];
    }
    out.push_str(rest);
    Some(out)
}

/// Parse a SCRAM `key=value,key=value` payload into a map.
fn parse_attrs(payload: &[u8]) -> std::collections::HashMap<String, String> {
    let mut out = std::collections::HashMap::new();
    for chunk in payload.split(|&b| b == b',') {
        if chunk.is_empty() {
            continue;
        }
        let mut it = chunk.splitn(2, |&b| b == b'=');
        let key = it.next().unwrap_or(&[]);
        let val = it.next().unwrap_or(&[]);
        if !key.is_empty() {
            out.insert(
                String::from_utf8_lossy(key).into_owned(),
                String::from_utf8_lossy(val).into_owned(),
            );
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_saslname_is_decoded_and_a_stray_equals_refused() {
        assert_eq!(unescape_saslname("plain").as_deref(), Some("plain"));
        assert_eq!(unescape_saslname("a=2Cb=3Dc").as_deref(), Some("a,b=c"));
        assert_eq!(unescape_saslname("=3D=2C").as_deref(), Some("=,"));
        assert_eq!(unescape_saslname("a=b"), None);
        assert_eq!(unescape_saslname("a=2"), None);
        assert_eq!(unescape_saslname("a=2c"), None);
    }

    /// A minimal SCRAM-SHA-256 *client*, to drive the server side end-to-end.
    fn client_final(password: &str, server_first: &[u8], client_first_bare: &[u8]) -> Vec<u8> {
        let attrs = parse_attrs(server_first);
        let combined_nonce = attrs.get("r").unwrap().clone();
        let salt = B64.decode(attrs.get("s").unwrap()).unwrap();
        let iters: u32 = attrs.get("i").unwrap().parse().unwrap();

        let mut salted = [0u8; 32];
        pbkdf2::pbkdf2_hmac::<Sha256>(password.as_bytes(), &salt, iters, &mut salted);
        let client_key = hmac(&salted, b"Client Key");
        let stored_key = Sha256::digest(&client_key);

        let without_proof = format!("c=biws,r={combined_nonce}");
        let mut auth_message = client_first_bare.to_vec();
        auth_message.push(b',');
        auth_message.extend_from_slice(server_first);
        auth_message.push(b',');
        auth_message.extend_from_slice(without_proof.as_bytes());

        let client_sig = hmac(&stored_key, &auth_message);
        let proof: Vec<u8> = client_key
            .iter()
            .zip(client_sig.iter())
            .map(|(a, b)| a ^ b)
            .collect();
        format!("{without_proof},p={}", B64.encode(proof)).into_bytes()
    }

    fn client_first(user: &str, nonce: &str) -> (Vec<u8>, Vec<u8>) {
        let bare = format!("n={user},r={nonce}").into_bytes();
        let full = format!("n,,n={user},r={nonce}").into_bytes();
        (full, bare)
    }

    /// mongod 8.2.11 created `u1` / `pw1` in db `test` with exactly these
    /// SCRAM-SHA-1 credentials (2026-09-30): same salt in, same keys out.
    #[test]
    fn sha1_credentials_match_mongod() {
        let salt = B64.decode("WlrBYkBIEQW18rHAvVs0eA==").unwrap();
        let c = derive_credentials_sha1("u1", "pw1", Some(10_000), Some(salt));
        assert_eq!(c.stored_key_b64(), "s1cOJsQyE9gRUkoI/xjo1iKE9iU=");
        assert_eq!(c.server_key_b64(), "WKe+iyriDFtgbTCyrB5qYkt4NxQ=");
    }

    /// A SCRAM-SHA-1 client, as a driver runs it: the MD5 prepass, then RFC 5802.
    fn client_final_sha1(
        user: &str,
        password: &str,
        server_first: &[u8],
        client_first_bare: &[u8],
    ) -> Vec<u8> {
        let attrs = parse_attrs(server_first);
        let combined_nonce = attrs.get("r").unwrap().clone();
        let salt = B64.decode(attrs.get("s").unwrap()).unwrap();
        let iters: u32 = attrs.get("i").unwrap().parse().unwrap();
        let digest = md5::Md5::digest(format!("{user}:mongo:{password}").as_bytes());
        let prepass: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        let mut salted = [0u8; 20];
        pbkdf2::pbkdf2_hmac::<sha1::Sha1>(prepass.as_bytes(), &salt, iters, &mut salted);
        let client_key = Mechanism::Sha1.hmac(&salted, b"Client Key");
        let stored_key = Mechanism::Sha1.hash(&client_key);
        let without_proof = format!("c=biws,r={combined_nonce}");
        let mut auth_message = client_first_bare.to_vec();
        auth_message.push(b',');
        auth_message.extend_from_slice(server_first);
        auth_message.push(b',');
        auth_message.extend_from_slice(without_proof.as_bytes());
        let sig = Mechanism::Sha1.hmac(&stored_key, &auth_message);
        let proof: Vec<u8> = client_key
            .iter()
            .zip(sig.iter())
            .map(|(a, b)| a ^ b)
            .collect();
        format!("{without_proof},p={}", B64.encode(proof)).into_bytes()
    }

    #[test]
    fn sha1_roundtrip_succeeds_and_rejects_a_wrong_password() {
        let creds = derive_credentials_sha1("bob", "pw", None, None);
        for (password, ok) in [("pw", true), ("nope", false)] {
            let (first, bare) = client_first("bob", "nonceSHA1");
            let (server_first, mut state) =
                begin_scram_with(1, "admin", &first, Some(creds.clone()), Mechanism::Sha1).unwrap();
            let cf = client_final_sha1("bob", password, &server_first, &bare);
            assert_eq!(
                continue_scram(&mut state, &cf).is_ok(),
                ok,
                "password {password}"
            );
        }
    }

    #[test]
    fn full_scram_roundtrip_succeeds() {
        let creds = derive_credentials("s3cr3t", None, None).unwrap();
        let (first, bare) = client_first("alice", "clientNonceAAA");
        let (server_first, mut state) =
            begin_scram(1, "admin", &first, Some(creds.clone())).unwrap();
        assert!(state.user_exists);
        let cf = client_final("s3cr3t", &server_first, &bare);
        let server_final = continue_scram(&mut state, &cf).unwrap();
        assert!(server_final.starts_with(b"v="));
        assert_eq!(state.step, 2);

        // The server-final signature must verify against the server key.
        let v = String::from_utf8(server_final).unwrap();
        let got = B64.decode(&v[2..]).unwrap();
        let attrs = parse_attrs(&server_first);
        let without_proof = format!("c=biws,r={}", attrs.get("r").unwrap());
        let mut auth_message = bare.clone();
        auth_message.push(b',');
        auth_message.extend_from_slice(&server_first);
        auth_message.push(b',');
        auth_message.extend_from_slice(without_proof.as_bytes());
        assert_eq!(got, hmac(&creds.server_key, &auth_message));
    }

    #[test]
    fn wrong_password_fails() {
        let creds = derive_credentials("right", None, None).unwrap();
        let (first, bare) = client_first("alice", "nonceBBB");
        let (server_first, mut state) = begin_scram(1, "admin", &first, Some(creds)).unwrap();
        let cf = client_final("wrong", &server_first, &bare);
        assert_eq!(
            continue_scram(&mut state, &cf),
            Err(AuthError("authentication failed".into()))
        );
    }

    #[test]
    fn unknown_user_fails_at_proof() {
        // creds=None ⇒ fabricated; the handshake runs but the proof fails.
        let (first, bare) = client_first("ghost", "nonceCCC");
        let (server_first, mut state) = begin_scram(1, "admin", &first, None).unwrap();
        assert!(!state.user_exists);
        let cf = client_final("anything", &server_first, &bare);
        assert_eq!(
            continue_scram(&mut state, &cf),
            Err(AuthError("authentication failed".into()))
        );
    }

    #[test]
    fn derive_is_deterministic_for_fixed_salt() {
        let salt = vec![7u8; SALT_BYTES];
        let a = derive_credentials("pw", Some(1000), Some(salt.clone())).unwrap();
        let b = derive_credentials("pw", Some(1000), Some(salt)).unwrap();
        assert_eq!(a, b);
        assert_eq!(a.iteration_count, 1000);
        assert_eq!(a.stored_key.len(), 32);
    }

    #[test]
    fn saslprep_maps_and_normalises() {
        // ASCII is the identity.
        assert_eq!(saslprep("s3cr3t").unwrap(), b"s3cr3t".to_vec());
        // C.1.2 non-ASCII space (U+00A0 NO-BREAK SPACE) maps to ASCII space.
        assert_eq!(saslprep("a\u{00A0}b").unwrap(), b"a b".to_vec());
        // NFKC normalisation: a full-width digit folds to its ASCII form.
        assert_eq!(saslprep("\u{FF11}").unwrap(), b"1".to_vec());
        // B.1 (commonly mapped to nothing): U+00AD SOFT HYPHEN is deleted.
        assert_eq!(saslprep("a\u{00AD}b").unwrap(), b"ab".to_vec());
    }

    #[test]
    fn saslprep_rejects_prohibited() {
        // A prohibited control character (RFC 4013 §2.3 → table C.2.1).
        assert!(saslprep("a\u{0007}b").is_err());
        // The failure propagates through credential derivation.
        assert!(derive_credentials("a\u{0007}b", None, None).is_err());
    }

    #[test]
    fn malformed_client_first_rejected() {
        assert!(begin_scram(1, "admin", b"garbage", None).is_err());
        // missing nonce
        assert!(begin_scram(1, "admin", b"n,,n=alice", None).is_err());
    }

    #[test]
    fn nonce_mismatch_rejected() {
        let creds = derive_credentials("pw", None, None).unwrap();
        let (first, _bare) = client_first("alice", "nonceDDD");
        let (_sf, mut state) = begin_scram(1, "admin", &first, Some(creds)).unwrap();
        // client-final with a nonce that doesn't end in the server nonce
        let bad = b"c=biws,r=totally-different,p=AAAA";
        assert!(continue_scram(&mut state, bad).is_err());
    }
}
