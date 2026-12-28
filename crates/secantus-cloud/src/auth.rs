//! Passwords, at the gateway. A database's record holds a SCRAM-SHA-256
//! verifier (salt, iterations, `StoredKey`, `ServerKey`), never the password.
//!
//! A login for a database or a user that does not exist runs the same
//! exchange against made-up credentials and fails at the same step with the
//! same error as a wrong password. Their salt is derived from the name under
//! this gateway's own secret, as PostgreSQL's `mock_scram_secret` does: a
//! salt that changed from one attempt to the next would say that nothing is
//! stored.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use hmac::{Hmac, Mac};
use secantus_auth::{AuthError, ScramState, StoredCredentials};
use serde::{Deserialize, Serialize};
use sha2::Sha256;

/// PBKDF2 rounds: PostgreSQL's default, and the least MongoDB's drivers
/// accept. They slow a guess at a password a person chose; these passwords
/// are 192 random bits, so more rounds would only slow the clients.
const ITERATIONS: u32 = 4096;
/// Salt bytes, as `secantus_auth` makes them. A decoy's must be as long.
const SALT_BYTES: usize = 28;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Verifier {
    iterations: u32,
    salt: String,
    stored_key: String,
    server_key: String,
}

impl Verifier {
    pub fn derive(password: &str) -> Result<Verifier, AuthError> {
        let c = secantus_auth::derive_credentials(password, Some(ITERATIONS), None)?;
        Ok(Verifier {
            iterations: c.iteration_count,
            salt: c.salt_b64(),
            stored_key: c.stored_key_b64(),
            server_key: c.server_key_b64(),
        })
    }

    pub fn credentials(&self) -> Result<StoredCredentials, AuthError> {
        StoredCredentials::from_b64(
            self.iterations,
            &self.salt,
            &self.stored_key,
            &self.server_key,
        )
    }
}

/// A new password: 192 random bits in characters a URL carries unescaped.
pub fn new_password() -> String {
    URL_SAFE_NO_PAD.encode(rand::random::<[u8; 24]>())
}

/// The credentials a name nobody holds is answered with.
#[derive(Clone)]
pub struct Decoys {
    secret: [u8; 32],
}

impl Decoys {
    pub fn new(secret: [u8; 32]) -> Decoys {
        Decoys { secret }
    }

    fn derive(&self, what: &[u8], name: &str) -> Vec<u8> {
        let mut mac =
            Hmac::<Sha256>::new_from_slice(&self.secret).expect("HMAC takes a key of any length");
        mac.update(what);
        mac.update(name.as_bytes());
        mac.finalize().into_bytes().to_vec()
    }

    fn credentials(&self, name: &str) -> StoredCredentials {
        let mut salt = self.derive(b"salt\0", name);
        salt.truncate(SALT_BYTES);
        StoredCredentials {
            iteration_count: ITERATIONS,
            salt,
            stored_key: self.derive(b"stored\0", name),
            server_key: self.derive(b"server\0", name),
        }
    }

    /// The credentials to run an exchange with, and whether they are real.
    /// `name` is all the client said of who it is.
    pub fn or_real(
        &self,
        name: &str,
        real: Option<StoredCredentials>,
    ) -> (StoredCredentials, bool) {
        // Made in either case, so that neither takes longer than the other.
        let decoy = self.credentials(name);
        match real {
            Some(real) => (real, true),
            None => (decoy, false),
        }
    }
}

/// Mark an exchange that began with a decoy, so that it fails whatever proof
/// the client sends.
pub fn settle(state: &mut ScramState, real: bool) {
    state.user_exists = real;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_decoy_looks_like_a_verifier_and_stays_the_same() {
        let decoys = Decoys::new([7; 32]);
        let (a, real) = decoys.or_real("app.nope", None);
        assert!(!real);
        assert_eq!(a, decoys.or_real("app.nope", None).0);
        assert_ne!(a.salt, decoys.or_real("app.nope2", None).0.salt);
        assert_ne!(
            a.salt,
            Decoys::new([8; 32]).or_real("app.nope", None).0.salt
        );
        let v = Verifier::derive("pw").unwrap().credentials().unwrap();
        assert_eq!(a.salt.len(), v.salt.len());
        assert_eq!(a.stored_key.len(), v.stored_key.len());
        assert_eq!(a.server_key.len(), v.server_key.len());
        assert_eq!(a.iteration_count, v.iteration_count);
        assert_eq!(decoys.or_real("app.x", Some(v.clone())), (v, true));
    }
}
