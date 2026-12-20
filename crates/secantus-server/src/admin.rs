//! The admin console's view of this server (`tasks/plan-rust-admin-ui.md`).
//!
//! `secantus-admin` serves the console's pages and knows nothing of this
//! server but its [`Backend`] trait. This is that trait over the server's
//! own command dispatch: the console is a client, in-process, and a
//! command of its runs the way a wire connection's does (`run_dispatch`:
//! the same context, the same dispatch, the same access control, the same
//! slow-operation log and statistics).
//!
//! **The console has no privileges of its own.** Each [`Connection`] it
//! opens owns what a socket's connection owns, a [`ConnectionAuth`] with
//! no one authenticated on it, and its commands take the server's
//! `require_auth` as every client's do. Under `--auth` the console's
//! operator logs in, which is `saslStart` / `saslContinue` run on that
//! connection like any other command, and from then on the connection is
//! that user's, with that user's roles. Nothing here turns access control
//! off, and the localhost exception does not apply: a console connection
//! has no peer address, so it is not a loopback one.
//!
//! One command at a time on a connection, as on a socket; two connections
//! (two operators' sessions) do not wait for each other.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use bson::Document;
use secantus_admin::{Backend, BackendError, Connection, ServerInfo};
use secantus_commands::ConnectionAuth;

use crate::{cursor_or_plain_body, make_context, run_dispatch_in, Shared, VERSION};

pub(crate) struct InProcessBackend {
    shared: Arc<Shared>,
}

impl InProcessBackend {
    pub(crate) fn new(shared: Arc<Shared>) -> InProcessBackend {
        InProcessBackend { shared }
    }
}

/// One console client: a connection without a socket.
struct InProcessConnection {
    shared: Arc<Shared>,
    /// Its id among the server's connections, as an accepted socket has
    /// one: what `currentOp` and the log call it.
    conn_id: i64,
    /// The connection's state: who has authenticated on it, and the SCRAM
    /// conversation in progress while someone is. Kept across commands, as
    /// a socket's is.
    auth: Arc<Mutex<ConnectionAuth>>,
    /// Held while a command runs.
    turn: Mutex<()>,
}

impl Connection for InProcessConnection {
    fn run_command(&self, db: &str, command: &Document) -> Result<Document, BackendError> {
        // A command that panicked was answered as an error by
        // `run_dispatch_in`; the turn it held is no one's to keep.
        let _turn = self.turn.lock().unwrap_or_else(|e| e.into_inner());
        let mut request = command.clone();
        request.insert("$db", db);
        let ctx = make_context(self.conn_id, &self.shared, &self.auth, &None);
        let (reply, _close, batch) =
            run_dispatch_in(ctx, &request, None, self.conn_id, &self.shared);
        // A cursor's batch is handed over apart from its reply, encoded, for
        // the wire to splice in. Spliced the same way here, the reply is
        // the one a driver would have decoded.
        let bytes = cursor_or_plain_body(&reply, batch.as_ref())
            .map_err(|e| BackendError(format!("the reply could not be encoded: {e}")))?;
        secantus_commands::bsondoc::from_bytes(&bytes)
            .map_err(|e| BackendError(format!("the reply could not be decoded: {e}")))
    }
}

impl Backend for InProcessBackend {
    fn connect(&self) -> Arc<dyn Connection> {
        Arc::new(InProcessConnection {
            shared: self.shared.clone(),
            conn_id: self.shared.next_conn_id.fetch_add(1, Ordering::SeqCst),
            auth: Arc::new(Mutex::new(ConnectionAuth::new())),
            turn: Mutex::new(()),
        })
    }

    fn server_info(&self) -> ServerInfo {
        let config = &self.shared.config;
        ServerInfo {
            version: VERSION.to_string(),
            address: self.shared.address.to_string(),
            storage_path: config.db_path.clone(),
            replica_set: config.replica_set_name.clone(),
            auth_enabled: config.require_auth,
            tls_enabled: self.shared.tls.is_some(),
        }
    }
}
