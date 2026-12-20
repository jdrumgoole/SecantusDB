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
//! (two operators' sessions) do not wait for each other. A live feed of the
//! console (its change stream viewer, whose `getMore` waits for the next
//! change) runs on a second connection of the same user
//! ([`Connection::another`]), so that its waiting does not take the turns
//! of the session's pages: the same users are authenticated on it, by the
//! server's own record of who authenticated on the first, and it is
//! dropped with the feed.
//!
//! **The query history is the one exception**, and a narrow one. The
//! console's query page remembers what was run, and the plan keeps that in
//! the server's own store. It is kept in [`HISTORY_DB`]`.`[`HISTORY_COLL`]:
//! `local` is the database mongod keeps a node's own bookkeeping in, and
//! what is written there is not replicated, so an entry makes no oplog
//! entry and no change stream sees one. The entries are written and read
//! by the two methods below, straight to the storage, and not as a command
//! of the logged-in user: a user who may only read must still have a
//! history, and `local` is a database few users may write. Those two
//! methods are all there is to it. They take no namespace, no filter and
//! no document from the console, only an owner's name, a kind and a
//! string, so nothing a page does can make them touch anything else.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use bson::oid::ObjectId;
use bson::{doc, Bson, Document};
use secantus_admin::{Backend, BackendError, Connection, HistoryEntry, ServerInfo, APP_NAME};
use secantus_commands::ConnectionAuth;

use crate::{cursor_or_plain_body, make_context, run_dispatch_in, Shared, VERSION};

/// Where the query history is kept: with the node's own bookkeeping, which
/// is not replicated.
pub(crate) const HISTORY_DB: &str = "local";
pub(crate) const HISTORY_COLL: &str = "secantus.adminQueryHistory";

pub(crate) struct InProcessBackend {
    shared: Arc<Shared>,
    /// Held while an entry is added and the oldest dropped, so two
    /// requests of one user do not each count the other's as kept.
    history: Mutex<()>,
}

impl InProcessBackend {
    pub(crate) fn new(shared: Arc<Shared>) -> InProcessBackend {
        InProcessBackend {
            shared,
            history: Mutex::new(()),
        }
    }

    /// `owner`'s entries, newest first: all of them.
    fn history_of(&self, owner: &str) -> Result<Vec<Document>, BackendError> {
        let storage = &self.shared.storage;
        let failed = |what: &str, e: &dyn std::fmt::Debug| {
            BackendError(format!("{what} {HISTORY_DB}.{HISTORY_COLL}: {e:?}"))
        };
        if !storage
            .collection_exists(HISTORY_DB, HISTORY_COLL)
            .map_err(|e| failed("looking for", &e))?
        {
            return Ok(Vec::new());
        }
        let found = storage
            .find(
                HISTORY_DB,
                HISTORY_COLL,
                &doc! {"owner": owner},
                Some(&doc! {"at": -1, "_id": -1}),
                None,
            )
            .map_err(|e| failed("reading", &e))?;
        found
            .iter()
            .map(|bytes| {
                secantus_commands::bsondoc::from_bytes(bytes).map_err(|e| failed("decoding", &e))
            })
            .collect()
    }
}

/// The state of a console connection as it is opened: no one authenticated,
/// and the client metadata a driver would have sent with its first `hello`,
/// naming the console. That is what `currentOp`, the profiler and the log
/// call the connection (`appName`), as they call any client by the name it
/// gave: an operator reading those sees which operations are the console's
/// own. It grants nothing and is checked by nothing.
fn console_client() -> ConnectionAuth {
    let mut auth = ConnectionAuth::new();
    auth.client_metadata = Some(doc! {
        "application": {"name": APP_NAME},
        "driver": {"name": "secantus-admin", "version": VERSION},
    });
    auth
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
    /// Lists it among the server's open connections (`$currentOp`'s
    /// `idleConnections`) until it is dropped.
    _listed: secantus_commands::ops::OpenConnection,
}

impl InProcessConnection {
    fn open(shared: &Arc<Shared>, auth: ConnectionAuth) -> Arc<Self> {
        let conn_id = shared.next_conn_id.fetch_add(1, Ordering::SeqCst);
        let auth = Arc::new(Mutex::new(auth));
        Arc::new(InProcessConnection {
            shared: shared.clone(),
            conn_id,
            _listed: shared.ops.connection_opened(conn_id, auth.clone()),
            auth,
            turn: Mutex::new(()),
        })
    }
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

    fn another(&self) -> Arc<dyn Connection> {
        // A new connection, with an id of its own, on which the same users
        // are authenticated and nothing else is carried over: no SASL
        // conversation, no cached privileges (the server works them out for
        // these users, as it did for the first), no peer address. Every
        // command on it is checked against those users as on the first.
        let mut auth = console_client();
        {
            let mine = self.auth.lock().unwrap_or_else(|e| e.into_inner());
            auth.authenticated = mine.authenticated.clone();
            // And the records they logged in against: a user dropped and
            // made again is not logged in on this connection either.
            auth.user_ids = mine.user_ids.clone();
        }
        InProcessConnection::open(&self.shared, auth)
    }
}

impl Backend for InProcessBackend {
    fn connect(&self) -> Arc<dyn Connection> {
        InProcessConnection::open(&self.shared, console_client())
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

    fn history_record(&self, owner: &str, kind: &str, payload: &str) -> Result<(), BackendError> {
        let _one = self.history.lock().unwrap_or_else(|e| e.into_inner());
        let storage = &self.shared.storage;
        let failed = |what: &str, e: &dyn std::fmt::Debug| {
            BackendError(format!("{what} {HISTORY_DB}.{HISTORY_COLL}: {e:?}"))
        };
        // Not replicated: no oplog entry, as for anything in `local`.
        let _unreplicated = storage.unreplicated();
        if !storage
            .collection_exists(HISTORY_DB, HISTORY_COLL)
            .map_err(|e| failed("looking for", &e))?
        {
            storage
                .create_collection(HISTORY_DB, HISTORY_COLL)
                .map_err(|e| failed("creating", &e))?;
        }
        let entry = doc! {
            "_id": ObjectId::new(),
            "owner": owner,
            "kind": kind,
            "payload": payload,
            "at": bson::DateTime::now(),
        };
        let mut bytes = Vec::new();
        secantus_commands::bsondoc::write(&entry, &mut bytes)
            .map_err(|e| failed("encoding an entry for", &e))?;
        let (_, errors) = storage
            .insert(HISTORY_DB, HISTORY_COLL, vec![bytes], true)
            .map_err(|e| failed("writing to", &e))?;
        if let Some(error) = errors.first() {
            return Err(failed("writing to", error));
        }
        // The oldest beyond what is kept go.
        let stale: Vec<Bson> = self
            .history_of(owner)?
            .iter()
            .skip(secantus_admin::history::KEPT)
            .filter_map(|entry| entry.get("_id").cloned())
            .collect();
        if !stale.is_empty() {
            storage
                .delete_matching(
                    HISTORY_DB,
                    HISTORY_COLL,
                    &doc! {"owner": owner, "_id": {"$in": stale}},
                    0,
                )
                .map_err(|e| failed("trimming", &e))?;
        }
        Ok(())
    }

    fn history_recent(&self, owner: &str, limit: usize) -> Result<Vec<HistoryEntry>, BackendError> {
        Ok(self
            .history_of(owner)?
            .iter()
            .take(limit)
            .filter_map(|entry| {
                Some(HistoryEntry {
                    id: entry.get_object_id("_id").ok()?.to_hex(),
                    kind: entry.get_str("kind").ok()?.to_string(),
                    payload: entry.get_str("payload").ok()?.to_string(),
                    at_millis: entry.get_datetime("at").ok()?.timestamp_millis(),
                })
            })
            .collect())
    }
}
