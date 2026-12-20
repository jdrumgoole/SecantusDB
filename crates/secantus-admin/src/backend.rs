//! What the console needs from the server it runs in.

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
    /// The store's directory, when the embedder said.
    pub storage_path: Option<String>,
    /// The replica set the server names itself a member of, if any.
    pub replica_set: Option<String>,
    /// Whether clients must authenticate (`--auth`). When they must, so
    /// must the console's operator: see [`Connection`].
    pub auth_enabled: bool,
    /// Whether the wire-protocol listener speaks TLS.
    pub tls_enabled: bool,
}

/// The backend could not run a command at all (as opposed to the server
/// answering it with `ok: 0`, which is a reply like any other).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackendError(pub String);

impl std::fmt::Display for BackendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for BackendError {}

/// The server the console administers.
///
/// The console holds no storage and no server state. `secantus-server`
/// implements this over `secantus_commands::dispatch`, in-process.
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
}
