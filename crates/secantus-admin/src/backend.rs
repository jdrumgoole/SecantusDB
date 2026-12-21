//! What the console needs from the server it administers.

use std::sync::Arc;

use bson::Document;

/// What the server is, for the page header, `/healthz` and the Server page:
/// the things a page shows that are not the reply to a command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerInfo {
    /// The server's own version (`secantusd-mdb --version`).
    pub version: String,
    /// `host:port` of the wire-protocol listener.
    pub address: String,
    /// The store's directory, when the server would say (`getCmdLineOpts`,
    /// which a server with access control does not answer before a login).
    pub storage_path: Option<String>,
    /// The replica set the server names itself a member of, if any.
    pub replica_set: Option<String>,
    /// Whether clients must authenticate (`--auth`). When they must, so
    /// must the console's operator: see [`Connection`].
    pub auth_enabled: bool,
    /// Whether the wire-protocol listener speaks TLS.
    pub tls_enabled: bool,
}

/// What the console's own connections say they are, in the client
/// metadata a driver sends with its first `hello` (`application.name`):
/// the `appName` of their rows in `currentOp`, in the profiler and in the
/// log. The backend sets it on every [`Connection`] it opens. It is what a
/// client says of itself, as any `appName` is: a label for whoever reads
/// those rows, and nothing the server or the console decides by.
pub const APP_NAME: &str = "SecantusDB admin console";

/// The backend could not run a command at all (as opposed to the server
/// answering it with `ok: 0`, which is a reply like any other).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackendError(pub String);

/// How a [`BackendError`] begins when the command was sent whole and the
/// server closed the connection before any byte of a reply. That is how a
/// server answers a `shutdown` it accepts (mongod too: a driver reports a
/// network error), so the query page reads it as one and not as a fault.
pub const UNANSWERED: &str = "the server closed the connection without a reply";

impl BackendError {
    /// Whether the command was sent and the server closed the connection
    /// in place of replying (see [`UNANSWERED`]).
    pub fn unanswered(&self) -> bool {
        self.0.starts_with(UNANSWERED)
    }
}

impl std::fmt::Display for BackendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for BackendError {}

/// The server the console administers.
///
/// The console holds no storage and no server state. `wire::WireBackend`
/// implements this as a client of the server over its wire protocol; the
/// tests implement it with fakes.
pub trait Backend: Send + Sync + 'static {
    /// A new client of the server, with the state a wire connection has
    /// and nothing more: no one is authenticated on it. The console has no
    /// privileges of its own; what a connection may do is what the server's
    /// access control allows the user who logged in on it (`saslStart` /
    /// `saslContinue`, run on it like any other command), or, on a server
    /// without access control, what it allows any client.
    fn connect(&self) -> Arc<dyn Connection>;

    /// What the server is.
    fn server_info(&self) -> ServerInfo;

    /// Whether the connection the server numbers `connection_id` (the
    /// `connectionId` of a `currentOp` row) is one this console has open:
    /// the operations page marks those, so an operator about to kill one
    /// sees that it is the console's own. What a client calls itself
    /// (`appName`) does not decide it: any client may say it is the
    /// console.
    fn is_own_connection(&self, connection_id: i64) -> bool;

    /// Keep an entry of the query page's history for `owner` (a user, as
    /// `name@database`; empty on a server without access control), and
    /// drop the oldest of that owner's beyond [`crate::history::KEPT`].
    ///
    /// This is the one thing the console keeps in the server's store, and
    /// the one thing it does there that is not a command of whoever is
    /// logged in: the server writes the entry itself, to the one namespace
    /// it keeps the history in, whatever that user may write. It is the
    /// console's bookkeeping, not the user's action, and it can write
    /// nothing else and nowhere else. The entry holds no credential and no
    /// token: [`crate::history`] has blanked them before this is called.
    fn history_record(&self, owner: &str, kind: &str, payload: &str) -> Result<(), BackendError>;

    /// The newest `limit` entries of `owner`'s history, newest first, and
    /// no one else's.
    fn history_recent(&self, owner: &str, limit: usize) -> Result<Vec<HistoryEntry>, BackendError>;
}

/// One remembered submission of the query page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryEntry {
    /// What names it in `/query/history/{id}`.
    pub id: String,
    /// `find`, `aggregate` or `runCommand`.
    pub kind: String,
    /// The form's fields, a JSON object.
    pub payload: String,
    /// When it was run, in milliseconds since 1970.
    pub at_millis: i64,
}

/// One client of the server: what a driver's connection is, without the
/// socket. The console keeps one for each logged-in browser session, and
/// one that never logs in for `/healthz` and for a server without access
/// control.
pub trait Connection: Send + Sync + 'static {
    /// Run `command` against the database `db` and return the server's
    /// reply, complete: a cursor reply carries its `firstBatch` /
    /// `nextBatch` documents, as a driver receives them. A command the
    /// server refuses (not authorized, among the reasons) is `Ok` with
    /// `ok: 0` and the server's `errmsg` / `code` / `codeName`; `Err` is
    /// for a reply that could not be had.
    ///
    /// Commands of one connection take turns, as a socket's do; two
    /// connections do not wait for each other.
    fn run_command(&self, db: &str, command: &Document) -> Result<Document, BackendError>;

    /// A second connection of the same client: whoever is authenticated on
    /// this one is authenticated on that one, as the same user with the
    /// same roles, and no one else is; it shares nothing else with this
    /// one, and does not take this one's turns. For a live feed, whose
    /// waiting (a `getMore` that waits for the next change) must not hold
    /// up the pages of the session it belongs to.
    ///
    /// This is no way to more than the first connection may do: the server
    /// checks every command of the second against the same user. It lasts
    /// as long as it is held, so whoever takes one for a session lets it go
    /// when the session ends.
    fn another(&self) -> Arc<dyn Connection>;

    /// Told once a login on this connection has succeeded
    /// ([`crate::session::log_in`]): who it now is, and the keys that login
    /// derived from the password. A connection that is a socket keeps them,
    /// in memory, to authenticate [`Connection::another`] and itself again
    /// after its socket is lost; one that shares the server's own record of
    /// who authenticated has no use for them, which is the default.
    fn logged_in(&self, _credential: Credential) {}
}

/// Who logged in on a connection, and the keys to do it again as them
/// without the password ([`crate::scram::SaltedKeys`]).
#[derive(Debug, Clone)]
pub struct Credential {
    /// The user's name.
    pub user: String,
    /// The database the user is defined in.
    pub db: String,
    /// The password, salted and stretched, for the salt the server gave.
    pub keys: crate::scram::SaltedKeys,
}
