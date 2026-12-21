//! Logging in, and the sessions of those who have.
//!
//! On a server with access control (`--auth`) the token only opens the
//! port. Behind it the console asks for a database user, and the server
//! checks the password itself: [`log_in`] runs the server's SCRAM-SHA-256
//! conversation on a new [`Connection`], as a driver would, and that
//! connection, now the user's, is kept as the browser's session. Every
//! page of the session runs its commands on it, so the server's access
//! control decides what each shows.
//!
//! Sessions are in memory only: they end when the operator logs out, when
//! they have been idle for [`IDLE`], when [`CAP`] newer ones have pushed
//! them out, and with the server. The password is used for the one
//! conversation and never kept.

use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bson::spec::BinarySubtype;
use bson::{doc, Binary, Bson, Document};
use subtle::ConstantTimeEq as _;

use crate::backend::{BackendError, Connection, Credential};
use crate::gate;
use crate::scram::{ScramClient, Secret, MECHANISM};

/// The session cookie.
pub const COOKIE_NAME: &str = "secantus-admin-session";

/// A session not used for this long is over.
pub const IDLE: Duration = Duration::from_secs(30 * 60);

/// The most sessions alive at once. One more ends the one used least
/// recently: a login is never refused for want of room, and the map
/// cannot grow without bound.
pub const CAP: usize = 64;

/// mongod's `AuthenticationFailed`.
const AUTHENTICATION_FAILED: i32 = 18;

/// What mongod says for a wrong password and for a user that does not
/// exist alike (measured 8.2.11).
pub const AUTHENTICATION_FAILED_MESSAGE: &str = "Authentication failed.";

/// Who a session is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Login {
    pub user: String,
    /// The authentication database.
    pub db: String,
}

/// Why a login did not happen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoginError {
    /// The server refused the credentials. `shown` is what the form says:
    /// the server's own words when they are its one answer for a bad
    /// password and an unknown user alike, and those same words in place
    /// of any refusal that would tell the two apart. `detail` is for the
    /// log.
    Refused { shown: String, detail: String },
    /// The conversation could not be had or did not hold together: a
    /// fault, not an answer about the credentials.
    Failed(String),
}

fn binary(bytes: Vec<u8>) -> Bson {
    Bson::Binary(Binary {
        subtype: BinarySubtype::Generic,
        bytes,
    })
}

fn is_ok(reply: &Document) -> bool {
    matches!(reply.get("ok"), Some(Bson::Double(n)) if *n == 1.0)
        || matches!(reply.get("ok"), Some(Bson::Int32(1) | Bson::Int64(1)))
}

/// How a conversation's commands are run: [`Connection::run_command`], or a
/// socket's exchange before there is a connection to speak of.
pub type Run<'a> = dyn FnMut(&str, &Document) -> Result<Document, BackendError> + 'a;

/// One step of the conversation: the server's payload, its conversation id
/// and whether it calls the conversation done.
fn step(
    run: &mut Run<'_>,
    db: &str,
    command: Document,
) -> Result<(Vec<u8>, i32, bool), LoginError> {
    let name = command.keys().next().cloned().unwrap_or_default();
    let reply = run(db, &command)
        .map_err(|e| LoginError::Failed(format!("{name} could not be run: {e}")))?;
    if !is_ok(&reply) {
        let message = reply.get_str("errmsg").unwrap_or("no errmsg").to_string();
        let code = reply.get_i32("code").ok();
        let shown = if code == Some(AUTHENTICATION_FAILED) {
            message.clone()
        } else {
            AUTHENTICATION_FAILED_MESSAGE.to_string()
        };
        return Err(LoginError::Refused {
            shown,
            detail: format!("{name}: {message} (code {code:?})"),
        });
    }
    let payload = match reply.get("payload") {
        Some(Bson::Binary(payload)) => payload.bytes.clone(),
        other => {
            return Err(LoginError::Failed(format!(
                "{name} answered with no binary payload ({other:?})"
            )))
        }
    };
    let conversation = reply
        .get_i32("conversationId")
        .map_err(|_| LoginError::Failed(format!("{name} answered with no conversationId")))?;
    Ok((
        payload,
        conversation,
        reply.get_bool("done").unwrap_or(false),
    ))
}

/// Authenticate `conn` as `user` of the database `db` with the server's own
/// SCRAM-SHA-256: `saslStart`, `saslContinue`, and the check of the
/// server's signature. On `Ok` the connection is the user's. `password` is
/// read, never kept and never logged.
///
/// The connection is then told who it is ([`Connection::logged_in`]), with
/// the keys the conversation derived from the password: a connection that
/// is a socket needs them to open [`Connection::another`] as the same user.
pub fn log_in(
    conn: &dyn Connection,
    user: &str,
    password: &str,
    db: &str,
) -> Result<(), LoginError> {
    let keys = converse(
        &mut |db, command| conn.run_command(db, command),
        user,
        Secret::Password(password),
        db,
    )?;
    conn.logged_in(Credential {
        user: user.to_string(),
        db: db.to_string(),
        keys,
    });
    Ok(())
}

/// [`log_in`] with the keys an earlier login kept in place of the password:
/// how a second connection of a user who logged in is authenticated. A
/// server whose record of the user has changed since refuses it.
pub fn log_in_again(run: &mut Run<'_>, credential: &Credential) -> Result<(), LoginError> {
    converse(
        run,
        &credential.user,
        Secret::Keys(&credential.keys),
        &credential.db,
    )
    .map(|_| ())
}

fn converse(
    run: &mut Run<'_>,
    user: &str,
    secret: Secret<'_>,
    db: &str,
) -> Result<crate::scram::SaltedKeys, LoginError> {
    let client = ScramClient::new(user).map_err(|e| LoginError::Failed(e.to_string()))?;
    let (server_first, conversation, _) = step(
        run,
        db,
        doc! {
            "saslStart": 1,
            "mechanism": MECHANISM,
            "payload": binary(client.client_first()),
            // The server's signature in the second reply, not a third.
            "options": {"skipEmptyExchange": true},
        },
    )?;
    let (client_final, signature, keys) = client
        .client_final_keeping(secret, &server_first)
        .map_err(|e| LoginError::Failed(e.to_string()))?;
    let (server_final, _, mut done) = step(
        run,
        db,
        doc! {
            "saslContinue": 1,
            "conversationId": conversation,
            "payload": binary(client_final),
        },
    )?;
    // The server proved the client; now it proves itself.
    signature
        .verify(&server_final)
        .map_err(|e| LoginError::Failed(e.to_string()))?;
    if !done {
        // A server that does not skip the empty exchange closes with it.
        (_, _, done) = step(
            run,
            db,
            doc! {
                "saslContinue": 1,
                "conversationId": conversation,
                "payload": binary(Vec::new()),
            },
        )?;
    }
    if !done {
        return Err(LoginError::Failed(
            "the server did not finish the SCRAM conversation".to_string(),
        ));
    }
    Ok(keys)
}

struct Session {
    conn: Arc<dyn Connection>,
    login: Login,
    last_used: Instant,
}

/// The live sessions, by the id their cookie carries.
pub struct Sessions {
    live: Mutex<HashMap<String, Session>>,
    idle: Duration,
    cap: usize,
}

impl Sessions {
    pub fn new(idle: Duration, cap: usize) -> Sessions {
        Sessions {
            live: Mutex::new(HashMap::new()),
            idle,
            cap: cap.max(1),
        }
    }

    fn live(&self) -> std::sync::MutexGuard<'_, HashMap<String, Session>> {
        // Nothing is half-done under this lock: a panic elsewhere while it
        // was held leaves the map whole.
        self.live.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A new session for `login` on `conn`, which has authenticated: its
    /// id, 256 bits from the operating system. Makes room first (see
    /// [`CAP`]).
    pub fn create(
        &self,
        conn: Arc<dyn Connection>,
        login: Login,
        now: Instant,
    ) -> io::Result<String> {
        let id = gate::generate_token()?;
        let mut live = self.live();
        live.retain(|_, s| now.saturating_duration_since(s.last_used) < self.idle);
        while live.len() >= self.cap {
            let Some(oldest) = live
                .iter()
                .min_by_key(|(_, s)| s.last_used)
                .map(|(id, _)| id.clone())
            else {
                break;
            };
            if let Some(ended) = live.remove(&oldest) {
                log::warn!(
                    "admin console: the session of {}@{} was ended to make room for a new one \
                     ({} at once is the most)",
                    ended.login.user,
                    ended.login.db,
                    self.cap
                );
            }
        }
        live.insert(
            id.clone(),
            Session {
                conn,
                login,
                last_used: now,
            },
        );
        Ok(id)
    }

    /// The session `id` names, if it is alive at `now`; using it keeps it
    /// alive. An idle one is ended here.
    pub fn find(&self, id: &str, now: Instant) -> Option<(Arc<dyn Connection>, Login)> {
        let mut live = self.live();
        // Compared in constant time with every live id (there are at most
        // `cap`), so a reply's timing says nothing about one.
        let mut found: Option<String> = None;
        for known in live.keys() {
            if bool::from(known.as_bytes().ct_eq(id.as_bytes())) {
                found = Some(known.clone());
            }
        }
        let key = found?;
        let session = live.get_mut(&key)?;
        if now.saturating_duration_since(session.last_used) >= self.idle {
            live.remove(&key);
            return None;
        }
        session.last_used = now;
        Some((session.conn.clone(), session.login.clone()))
    }

    /// Whether the session `id` names is alive at `now`, without using it:
    /// asking does not keep it alive. For a live feed, which goes on only
    /// as long as its session does and must not itself be what keeps the
    /// session from ever being idle.
    pub fn alive(&self, id: &str, now: Instant) -> bool {
        let live = self.live();
        let mut found = false;
        for (known, session) in live.iter() {
            if bool::from(known.as_bytes().ct_eq(id.as_bytes())) {
                found = now.saturating_duration_since(session.last_used) < self.idle;
            }
        }
        found
    }

    /// End the session `id` names. Whether there was one.
    pub fn end(&self, id: &str) -> bool {
        self.live().remove(id).is_some()
    }

    /// How many sessions are held (idle ones not yet looked at included).
    pub fn len(&self) -> usize {
        self.live().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Failed logins from one address before the next is made to wait.
const FREE_FAILURES: u32 = 3;
/// The first wait, doubled by each failure after it.
const FIRST_WAIT: Duration = Duration::from_secs(1);
/// The longest wait.
const LONGEST_WAIT: Duration = Duration::from_secs(30);
/// An address with no failure for this long starts again from none.
const FORGET_AFTER: Duration = Duration::from_secs(15 * 60);
/// The most addresses remembered.
const MOST_ADDRESSES: usize = 4096;

/// Slows down guessing: after [`FREE_FAILURES`] failed logins from one
/// address, the next from it is refused, unexamined, until a wait has
/// passed: 1 s, then 2 s, 4 s and so on up to 30 s. A success from the
/// address clears its count. Refusing, where a sleep would do, keeps the
/// console's few request threads free.
pub struct LoginLimiter {
    failures: Mutex<HashMap<String, (u32, Instant)>>,
}

impl Default for LoginLimiter {
    fn default() -> Self {
        LoginLimiter::new()
    }
}

impl LoginLimiter {
    pub fn new() -> LoginLimiter {
        LoginLimiter {
            failures: Mutex::new(HashMap::new()),
        }
    }

    fn failures(&self) -> std::sync::MutexGuard<'_, HashMap<String, (u32, Instant)>> {
        self.failures.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The wait `count` failures earn.
    fn wait_after(count: u32) -> Duration {
        if count < FREE_FAILURES {
            return Duration::ZERO;
        }
        let doublings = (count - FREE_FAILURES).min(16);
        FIRST_WAIT
            .saturating_mul(1u32 << doublings)
            .min(LONGEST_WAIT)
    }

    /// How long `address` must still wait before a login of its is looked
    /// at; `None` when it need not.
    pub fn must_wait(&self, address: &str, now: Instant) -> Option<Duration> {
        let failures = self.failures();
        let (count, last) = *failures.get(address)?;
        let since = now.saturating_duration_since(last);
        if since >= FORGET_AFTER {
            return None;
        }
        LoginLimiter::wait_after(count)
            .checked_sub(since)
            .filter(|left| !left.is_zero())
    }

    /// Count a failed login from `address`.
    pub fn failed(&self, address: &str, now: Instant) {
        let mut failures = self.failures();
        failures.retain(|_, (_, last)| now.saturating_duration_since(*last) < FORGET_AFTER);
        if failures.len() >= MOST_ADDRESSES && !failures.contains_key(address) {
            // Full of addresses that failed lately: forget the one that
            // failed longest ago.
            let oldest = failures
                .iter()
                .min_by_key(|(_, (_, last))| *last)
                .map(|(address, _)| address.clone());
            if let Some(oldest) = oldest {
                failures.remove(&oldest);
            }
        }
        let entry = failures.entry(address.to_string()).or_insert((0, now));
        entry.0 = entry.0.saturating_add(1);
        entry.1 = now;
    }

    /// A login from `address` succeeded: its failures are forgotten.
    pub fn succeeded(&self, address: &str) {
        self.failures().remove(address);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::BackendError;

    struct Nothing;
    impl Connection for Nothing {
        fn run_command(&self, _db: &str, _command: &Document) -> Result<Document, BackendError> {
            Ok(doc! {"ok": 1.0})
        }

        fn another(&self) -> Arc<dyn Connection> {
            Arc::new(Nothing)
        }
    }

    fn login(user: &str) -> Login {
        Login {
            user: user.to_string(),
            db: "admin".to_string(),
        }
    }

    const MINUTE: Duration = Duration::from_secs(60);

    #[test]
    fn a_session_is_found_by_its_id_and_by_nothing_else() {
        let sessions = Sessions::new(IDLE, CAP);
        let now = Instant::now();
        let id = sessions
            .create(Arc::new(Nothing), login("ann"), now)
            .unwrap();
        // 256 bits from the OS, as the token is.
        assert_eq!(id.len(), 43);
        let other = sessions
            .create(Arc::new(Nothing), login("bob"), now)
            .unwrap();
        assert_ne!(id, other);
        assert_eq!(sessions.find(&id, now).unwrap().1, login("ann"));
        assert_eq!(sessions.find(&other, now).unwrap().1, login("bob"));
        for wrong in ["", "x", &id[..42], &format!("{id}x"), &id.to_lowercase()] {
            assert!(sessions.find(wrong, now).is_none(), "{wrong}");
        }
        assert!(sessions.end(&id));
        assert!(!sessions.end(&id));
        assert!(sessions.find(&id, now).is_none());
        assert_eq!(sessions.len(), 1);
    }

    #[test]
    fn a_session_ends_after_thirty_idle_minutes_and_use_keeps_it() {
        assert_eq!(IDLE, 30 * MINUTE);
        let sessions = Sessions::new(IDLE, CAP);
        let start = Instant::now();
        let id = sessions
            .create(Arc::new(Nothing), login("ann"), start)
            .unwrap();
        // Used every 20 minutes, it lives.
        for n in 1..=5 {
            assert!(sessions.find(&id, start + 20 * MINUTE * n).is_some(), "{n}");
        }
        let last = start + 100 * MINUTE;
        assert!(sessions.find(&id, last + 29 * MINUTE).is_some());
        // Left for 30, it is over, and stays over.
        let last = last + 29 * MINUTE;
        assert!(sessions.find(&id, last + 30 * MINUTE).is_none());
        assert!(sessions.find(&id, last).is_none());
        assert!(sessions.is_empty());
    }

    #[test]
    fn the_number_of_sessions_is_capped_and_the_least_used_goes_first() {
        let sessions = Sessions::new(IDLE, 3);
        let start = Instant::now();
        let second = Duration::from_secs(1);
        let a = sessions
            .create(Arc::new(Nothing), login("a"), start)
            .unwrap();
        let b = sessions
            .create(Arc::new(Nothing), login("b"), start + second)
            .unwrap();
        let c = sessions
            .create(Arc::new(Nothing), login("c"), start + 2 * second)
            .unwrap();
        // `a` is used; `b` is now the one used longest ago.
        assert!(sessions.find(&a, start + 3 * second).is_some());
        let d = sessions
            .create(Arc::new(Nothing), login("d"), start + 4 * second)
            .unwrap();
        assert_eq!(sessions.len(), 3);
        let now = start + 5 * second;
        assert!(sessions.find(&b, now).is_none());
        for kept in [&a, &c, &d] {
            assert!(sessions.find(kept, now).is_some());
        }
        // Many logins never hold more than the cap.
        for n in 0..50 {
            sessions
                .create(Arc::new(Nothing), login("x"), now + second * n)
                .unwrap();
            assert!(sessions.len() <= 3);
        }
        // Idle ones are dropped before a live one is pushed out.
        let later = now + IDLE + MINUTE;
        let e = sessions
            .create(Arc::new(Nothing), login("e"), later)
            .unwrap();
        assert_eq!(sessions.len(), 1);
        assert!(sessions.find(&e, later).is_some());
    }

    #[test]
    fn repeated_failures_from_an_address_earn_a_growing_bounded_wait() {
        let limiter = LoginLimiter::new();
        let start = Instant::now();
        assert_eq!(limiter.must_wait("1.2.3.4", start), None);
        // The first failures cost nothing: a mistyped password is not an attack.
        for _ in 0..FREE_FAILURES - 1 {
            limiter.failed("1.2.3.4", start);
            assert_eq!(limiter.must_wait("1.2.3.4", start), None);
        }
        let mut now = start;
        let mut waits = Vec::new();
        for _ in 0..8 {
            limiter.failed("1.2.3.4", now);
            let wait = limiter.must_wait("1.2.3.4", now).expect("a wait");
            // Part-way through it, what is left; at its end, nothing.
            assert_eq!(
                limiter.must_wait("1.2.3.4", now + wait / 2),
                Some(wait - wait / 2)
            );
            now += wait;
            assert_eq!(limiter.must_wait("1.2.3.4", now), None);
            waits.push(wait.as_secs());
        }
        assert_eq!(waits, [1, 2, 4, 8, 16, 30, 30, 30]);
        // Another address is not made to wait for this one.
        assert_eq!(limiter.must_wait("5.6.7.8", now), None);
        // A success clears the count.
        limiter.failed("1.2.3.4", now);
        assert!(limiter.must_wait("1.2.3.4", now).is_some());
        limiter.succeeded("1.2.3.4");
        assert_eq!(limiter.must_wait("1.2.3.4", now), None);
        limiter.failed("1.2.3.4", now);
        assert_eq!(limiter.must_wait("1.2.3.4", now), None);
    }

    #[test]
    fn failures_are_forgotten_after_a_quiet_quarter_of_an_hour() {
        let limiter = LoginLimiter::new();
        let start = Instant::now();
        for _ in 0..10 {
            limiter.failed("1.2.3.4", start);
        }
        assert_eq!(limiter.must_wait("1.2.3.4", start), Some(LONGEST_WAIT));
        let later = start + FORGET_AFTER;
        assert_eq!(limiter.must_wait("1.2.3.4", later), None);
        // And the next failure is a first one.
        limiter.failed("1.2.3.4", later);
        assert_eq!(limiter.must_wait("1.2.3.4", later), None);
        assert_eq!(limiter.failures().get("1.2.3.4").map(|f| f.0), Some(1));
    }

    #[test]
    fn the_addresses_remembered_are_bounded() {
        let limiter = LoginLimiter::new();
        let start = Instant::now();
        for n in 0..MOST_ADDRESSES + 100 {
            limiter.failed(
                &format!("address-{n}"),
                start + Duration::from_millis(n as u64),
            );
        }
        assert_eq!(limiter.failures().len(), MOST_ADDRESSES);
        // The newest are the ones kept.
        assert!(limiter
            .failures()
            .contains_key(&format!("address-{}", MOST_ADDRESSES + 99)));
        assert!(!limiter.failures().contains_key("address-0"));
    }
}
