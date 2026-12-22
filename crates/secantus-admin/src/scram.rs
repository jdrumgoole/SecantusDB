//! The client half of SCRAM-SHA-256 (RFC 5802, RFC 7677), for the console's
//! login.
//!
//! Under `--auth` the console does not check a password itself and holds no
//! credentials: it runs the server's own `saslStart` / `saslContinue`
//! conversation, as a driver does, on the connection that is to be
//! authenticated, and this is the driver's side of it. `secantus-auth` is
//! the server's side, and the source of the one primitive both share
//! (`salted_password`: SASLprep, then PBKDF2).
//!
//! The conversation:
//!
//! 1. [`ScramClient::client_first`]: `n,,n=<user>,r=<client nonce>`.
//! 2. The server answers `r=<client nonce + its own>,s=<salt>,i=<count>`.
//! 3. [`ScramClient::client_final`]: `c=biws,r=<nonce>,p=<proof>`, the proof
//!    showing the password without sending it.
//! 4. The server answers `v=<its signature>`, which
//!    [`ServerSignature::verify`] checks: the server knows the password's
//!    keys too. A login is not complete until it does.

use std::io;

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use hmac::{Hmac, Mac as _};
use rand::TryRngCore as _;
use sha2::{Digest as _, Sha256};
use subtle::ConstantTimeEq as _;
use zeroize::Zeroizing;

/// The SASL mechanism name.
pub const MECHANISM: &str = "SCRAM-SHA-256";

/// Bytes of randomness in a client nonce (pymongo's is 32).
const NONCE_BYTES: usize = 24;

/// The most PBKDF2 iterations a server may ask for. mongod's default is
/// 15000; this only bounds the work a malformed challenge can demand.
const MAX_ITERATIONS: u32 = 10_000_000;

/// Why a conversation could not be carried on. The text never holds the
/// password or anything derived from it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScramError(pub String);

impl std::fmt::Display for ScramError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ScramError {}

fn err(what: &str) -> ScramError {
    ScramError(what.to_string())
}

fn hmac(key: &[u8], message: &[u8]) -> [u8; 32] {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(message);
    mac.finalize().into_bytes().into()
}

/// The value of attribute `name` in a `k=v,k=v` message. A value runs to
/// the next comma and may itself hold `=` (base64 padding).
fn attribute(message: &str, name: char) -> Option<&str> {
    message.split(',').find_map(|part| {
        let mut chars = part.chars();
        (chars.next() == Some(name) && chars.next() == Some('=')).then(|| &part[2..])
    })
}

/// A user name as a SCRAM message carries it (RFC 5802 section 5.1): `=`
/// and `,` are the message's own punctuation.
fn escape_user(user: &str) -> String {
    user.replace('=', "=3D").replace(',', "=2C")
}

/// One conversation, from the client's side.
#[derive(Debug, Clone)]
pub struct ScramClient {
    nonce: String,
    /// `n=<user>,r=<nonce>`: the first message without its GS2 header,
    /// which the proof is computed over.
    first_bare: String,
}

impl ScramClient {
    /// A conversation for `user`, with a nonce from the operating system's
    /// random source.
    pub fn new(user: &str) -> io::Result<ScramClient> {
        let mut bytes = [0u8; NONCE_BYTES];
        rand::rngs::OsRng
            .try_fill_bytes(&mut bytes)
            .map_err(|e| io::Error::other(format!("no random bytes for a SCRAM nonce: {e}")))?;
        Ok(ScramClient::with_nonce(user, &B64.encode(bytes)))
    }

    /// [`ScramClient::new`] with the nonce given: for a test vector.
    pub fn with_nonce(user: &str, nonce: &str) -> ScramClient {
        ScramClient {
            nonce: nonce.to_string(),
            first_bare: format!("n={},r={nonce}", escape_user(user)),
        }
    }

    /// The first message: no channel binding, no authorization identity.
    pub fn client_first(&self) -> Vec<u8> {
        format!("n,,{}", self.first_bare).into_bytes()
    }

    /// The answer to the server's challenge `server_first`: the final
    /// message, and the signature the server must answer it with.
    pub fn client_final(
        &self,
        password: &str,
        server_first: &[u8],
    ) -> Result<(Vec<u8>, ServerSignature), ScramError> {
        self.client_final_keeping(Secret::Password(password), server_first)
            .map(|(message, signature, _)| (message, signature))
    }

    /// [`ScramClient::client_final`], from the password or from the
    /// [`SaltedKeys`] an earlier conversation derived from it, and giving
    /// back the keys this one used: what a client keeps to authenticate a
    /// second connection as the same user without asking for the password
    /// again, as a driver does for the connections of its pool.
    ///
    /// Kept keys answer only a challenge with the salt and the iteration
    /// count they were derived for. A server whose record of the user has
    /// changed since (a new password is a new salt) asks for others, and
    /// that is refused here: the password is needed again.
    pub fn client_final_keeping(
        &self,
        secret: Secret<'_>,
        server_first: &[u8],
    ) -> Result<(Vec<u8>, ServerSignature, SaltedKeys), ScramError> {
        let server_first = std::str::from_utf8(server_first)
            .map_err(|_| err("the server's SCRAM challenge is not UTF-8"))?;
        let nonce = attribute(server_first, 'r')
            .ok_or_else(|| err("the server's SCRAM challenge has no nonce"))?;
        // The server's nonce continues ours: a challenge that does not is an
        // answer to some other conversation.
        if !nonce.starts_with(&self.nonce) || nonce.len() == self.nonce.len() {
            return Err(err(
                "the server's SCRAM challenge does not continue the client's nonce",
            ));
        }
        let salt = attribute(server_first, 's')
            .and_then(|s| B64.decode(s).ok())
            .filter(|salt| !salt.is_empty())
            .ok_or_else(|| err("the server's SCRAM challenge has no salt"))?;
        let iterations = attribute(server_first, 'i')
            .and_then(|i| i.parse::<u32>().ok())
            .filter(|i| (1..=MAX_ITERATIONS).contains(i))
            .ok_or_else(|| err("the server's SCRAM challenge has no usable iteration count"))?;

        let salted = match secret {
            Secret::Password(password) => Zeroizing::new(
                secantus_auth::salted_password(password, &salt, iterations)
                    .map_err(|_| err("the password is not one SCRAM allows (SASLprep)"))?,
            ),
            Secret::Keys(keys) => {
                if keys.salt != salt || keys.iterations != iterations {
                    return Err(err(
                        "the server's record of the user has changed since the login: \
                         the password is needed again",
                    ));
                }
                keys.salted.clone()
            }
        };
        let client_key = Zeroizing::new(hmac(salted.as_ref(), b"Client Key"));
        let stored_key: [u8; 32] = Sha256::digest(client_key.as_ref()).into();
        let server_key = Zeroizing::new(hmac(salted.as_ref(), b"Server Key"));

        // `biws` is base64 of the GS2 header `n,,`.
        let without_proof = format!("c=biws,r={nonce}");
        let auth_message = format!("{},{server_first},{without_proof}", self.first_bare);
        let client_signature = hmac(&stored_key, auth_message.as_bytes());
        let mut proof = Zeroizing::new([0u8; 32]);
        for (i, byte) in proof.iter_mut().enumerate() {
            *byte = client_key[i] ^ client_signature[i];
        }
        let server_signature = hmac(server_key.as_ref(), auth_message.as_bytes());
        Ok((
            format!("{without_proof},p={}", B64.encode(proof.as_ref())).into_bytes(),
            ServerSignature(server_signature),
            SaltedKeys {
                salt,
                iterations,
                salted,
            },
        ))
    }
}

/// What a conversation proves the password with.
#[derive(Clone, Copy)]
pub enum Secret<'a> {
    /// The password itself.
    Password(&'a str),
    /// What an earlier conversation derived from it.
    Keys(&'a SaltedKeys),
}

/// The password as SCRAM uses it, salted and stretched (RFC 5802's
/// `SaltedPassword`), with the salt and the iteration count it is for.
///
/// It is not the password and the password cannot be had from it, but with
/// it a client can authenticate as the user for as long as the server's
/// record of the user keeps that salt: it is a credential, held in memory
/// only, wiped when dropped, and never printed (`Debug` shows no key).
#[derive(Clone)]
pub struct SaltedKeys {
    salt: Vec<u8>,
    iterations: u32,
    salted: Zeroizing<[u8; 32]>,
}

impl std::fmt::Debug for SaltedKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SaltedKeys(..)")
    }
}

/// What the server's final message must carry: proof that it, too, holds
/// keys derived from the password.
#[derive(Debug, Clone)]
pub struct ServerSignature([u8; 32]);

impl ServerSignature {
    /// Check the server's final message `server_final` (`v=<signature>`).
    pub fn verify(&self, server_final: &[u8]) -> Result<(), ScramError> {
        let server_final = std::str::from_utf8(server_final)
            .map_err(|_| err("the server's final SCRAM message is not UTF-8"))?;
        if let Some(error) = attribute(server_final, 'e') {
            return Err(ScramError(format!("the server ended SCRAM with {error}")));
        }
        let signature = attribute(server_final, 'v')
            .and_then(|v| B64.decode(v).ok())
            .ok_or_else(|| err("the server's final SCRAM message has no signature"))?;
        if signature.ct_eq(&self.0).into() {
            Ok(())
        } else {
            Err(err("the server's SCRAM signature does not verify"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // RFC 7677 section 3: the SCRAM-SHA-256 example conversation.
    const USER: &str = "user";
    const PASSWORD: &str = "pencil";
    const CLIENT_NONCE: &str = "rOprNGfwEbeRWgbNEkqO";
    const CLIENT_FIRST: &str = "n,,n=user,r=rOprNGfwEbeRWgbNEkqO";
    const SERVER_FIRST: &str =
        "r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096";
    const CLIENT_FINAL: &str = "c=biws,r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,\
                                p=dHzbZapWIk4jUhN+Ute9ytag9zjfMHgsqmmiz7AndVQ=";
    const SERVER_FINAL: &str = "v=6rriTRBi23WpRR/wtup+mMhUZUn/dB5nLTJRsjl95G4=";

    #[test]
    fn the_rfc_7677_conversation_is_reproduced_message_for_message() {
        let client = ScramClient::with_nonce(USER, CLIENT_NONCE);
        assert_eq!(client.client_first(), CLIENT_FIRST.as_bytes());
        let (client_final, signature) = client
            .client_final(PASSWORD, SERVER_FIRST.as_bytes())
            .unwrap();
        assert_eq!(String::from_utf8(client_final).unwrap(), CLIENT_FINAL);
        assert_eq!(signature.verify(SERVER_FINAL.as_bytes()), Ok(()));
    }

    #[test]
    fn a_server_signature_that_is_not_the_passwords_is_refused() {
        let client = ScramClient::with_nonce(USER, CLIENT_NONCE);
        let (_, signature) = client
            .client_final(PASSWORD, SERVER_FIRST.as_bytes())
            .unwrap();
        // One character of the RFC's signature changed.
        let forged = "v=6rriTRBi23WpRR/wtup+mMhUZUn/dB5nLTJRsjl95G5=";
        assert!(signature.verify(forged.as_bytes()).is_err());
        // The signature for another password.
        let (_, other) = client
            .client_final("pencils", SERVER_FIRST.as_bytes())
            .unwrap();
        assert!(other.verify(SERVER_FINAL.as_bytes()).is_err());
        for not_one in ["", "v=", "v=!!!", "x=abc", "e=other-error"] {
            assert!(signature.verify(not_one.as_bytes()).is_err(), "{not_one}");
        }
    }

    #[test]
    fn kept_keys_answer_the_same_salt_and_no_other() {
        let client = ScramClient::with_nonce(USER, CLIENT_NONCE);
        let (_, _, keys) = client
            .client_final_keeping(Secret::Password(PASSWORD), SERVER_FIRST.as_bytes())
            .unwrap();
        // The same proof as the password's, and the same signature expected.
        let (client_final, signature, _) = client
            .client_final_keeping(Secret::Keys(&keys), SERVER_FIRST.as_bytes())
            .unwrap();
        assert_eq!(String::from_utf8(client_final).unwrap(), CLIENT_FINAL);
        assert_eq!(signature.verify(SERVER_FINAL.as_bytes()), Ok(()));
        // Another salt, or another count: the user's record has changed.
        for challenge in [
            "r=rOprNGfwEbeRWgbNEkqO%hv,s=QSXCR+Q6sek8bf92,i=4096",
            "r=rOprNGfwEbeRWgbNEkqO%hv,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4097",
        ] {
            let refused = client
                .client_final_keeping(Secret::Keys(&keys), challenge.as_bytes())
                .unwrap_err();
            assert!(refused.0.contains("password is needed again"), "{refused}");
        }
        assert_eq!(format!("{keys:?}"), "SaltedKeys(..)");
    }

    #[test]
    fn a_wrong_password_gives_another_proof() {
        let client = ScramClient::with_nonce(USER, CLIENT_NONCE);
        let (client_final, _) = client
            .client_final("pencils", SERVER_FIRST.as_bytes())
            .unwrap();
        assert_ne!(String::from_utf8(client_final).unwrap(), CLIENT_FINAL);
    }

    #[test]
    fn a_challenge_that_is_not_an_answer_to_this_conversation_is_refused() {
        let client = ScramClient::with_nonce(USER, CLIENT_NONCE);
        for (challenge, why) in [
            // Another client's nonce.
            (
                "r=XXXXNGfwEbeRWgbNEkqO%hvYDpW,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096",
                "nonce",
            ),
            // Ours, with nothing of the server's added.
            (
                "r=rOprNGfwEbeRWgbNEkqO,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096",
                "nonce",
            ),
            ("s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096", "nonce"),
            ("r=rOprNGfwEbeRWgbNEkqO%hv,i=4096", "salt"),
            ("r=rOprNGfwEbeRWgbNEkqO%hv,s=,i=4096", "salt"),
            ("r=rOprNGfwEbeRWgbNEkqO%hv,s=!!,i=4096", "salt"),
            (
                "r=rOprNGfwEbeRWgbNEkqO%hv,s=W22ZaJ0SNY7soEsUEjb6gQ==",
                "iteration",
            ),
            (
                "r=rOprNGfwEbeRWgbNEkqO%hv,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=0",
                "iteration",
            ),
            (
                "r=rOprNGfwEbeRWgbNEkqO%hv,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=many",
                "iteration",
            ),
            (
                "r=rOprNGfwEbeRWgbNEkqO%hv,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4000000000",
                "iteration",
            ),
        ] {
            let refused = client.client_final(PASSWORD, challenge.as_bytes());
            let message = refused.expect_err(challenge).0;
            assert!(message.contains(why), "{challenge}: {message}");
        }
        assert!(client.client_final(PASSWORD, &[0xff, 0xfe]).is_err());
    }

    #[test]
    fn a_user_name_is_escaped_and_a_nonce_is_new_each_time() {
        let client = ScramClient::with_nonce("a=b,c", "nonce");
        assert_eq!(client.client_first(), b"n,,n=a=3Db=2Cc,r=nonce");
        let (a, b) = (
            ScramClient::new("u").unwrap(),
            ScramClient::new("u").unwrap(),
        );
        assert_ne!(a.nonce, b.nonce);
        // 24 bytes, base64.
        assert_eq!(a.nonce.len(), 32);
    }

    #[test]
    fn errors_do_not_carry_the_password() {
        let client = ScramClient::with_nonce(USER, CLIENT_NONCE);
        // U+0007 is prohibited by SASLprep.
        let refused = client
            .client_final("pen\u{7}cil-s3cret", SERVER_FIRST.as_bytes())
            .unwrap_err();
        assert!(!refused.0.contains("s3cret"), "{refused}");
    }
}
