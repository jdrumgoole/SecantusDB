//! Shared real-WiredTiger test scaffolding for the command-layer integration
//! tests. Every command test now drives `dispatch` over a real `WtStorage`
//! (via `StorageAdapter`) — there is no in-memory `FakeStorage` any more.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use bson::{Bson, Document};
use secantus_commands::{dispatch, CommandContext, CursorRegistry, Storage as CmdStorage};
use secantus_storage::Storage as WtStorage;
use secantus_storage_adapter::StorageAdapter;

/// Dispatch a command and, when the handler produced a raw-BSON cursor batch via
/// `ctx.pending_batch` (a no-projection `find`'s `firstBatch` or a non-tailable
/// `getMore`'s `nextBatch`), merge that batch back into the reply's
/// `cursor.<field>` — so command-layer tests can read it inline as before. The
/// real server splices those pre-encoded blobs straight onto the wire instead
/// (`secantus_wire::encode_cursor_reply`); this just reconstructs the document
/// form for in-process assertions. A non-cursor reply passes through unchanged.
#[allow(dead_code)]
pub fn dispatch_full(cmd: &Document, c: &mut CommandContext) -> Document {
    let mut reply = dispatch(cmd, c);
    if let Some(pb) = c.pending_batch.take() {
        let arr: Vec<Bson> = pb
            .batch
            .iter()
            .map(|b| Bson::Document(secantus_commands::bsondoc::from_bytes(b).unwrap()))
            .collect();
        if let Ok(cursor) = reply.get_document_mut("cursor") {
            let mut rebuilt = Document::new();
            rebuilt.insert(pb.batch_field, arr);
            for (k, v) in cursor.iter() {
                rebuilt.insert(k, v.clone());
            }
            *cursor = rebuilt;
        }
    }
    reply
}

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn temp_home() -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("secantus-cmdwt-{}-{}", std::process::id(), n));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Run `body` with a `CommandContext` (db `t`) backed by a fresh real-WT store.
/// The WT connection is closed and the temp dir removed afterwards.
pub fn with_wt(body: impl FnOnce(&mut CommandContext)) {
    let dir = temp_home();
    let wt = Arc::new(WtStorage::open(dir.to_str().unwrap()).unwrap());
    let adapter: Arc<dyn CmdStorage> = Arc::new(StorageAdapter::new(wt));
    let mut ctx = CommandContext::new(1)
        .with_storage(adapter)
        .with_cursors(Arc::new(CursorRegistry::new()));
    ctx.db_name = "t".into();
    body(&mut ctx);
    drop(ctx); // release the Arc<WtStorage> so the WT connection closes
    let _ = std::fs::remove_dir_all(&dir);
}

/// Give `c` the transaction registry the server builds: commit and rollback
/// go to storage.
#[allow(dead_code)]
pub fn with_transactions(c: &mut CommandContext) {
    use secantus_commands::transactions::{
        Transaction, TransactionRegistry, DEFAULT_LIFETIME_SECONDS,
    };
    // mongod runs a transaction only as a replica set member or mongos: a
    // standalone refuses every `txnNumber` (RM-10003).
    c.replica_set_name.get_or_insert_with(|| "rs0".to_string());
    let commit = c.storage.clone().unwrap();
    let rollback = c.storage.clone().unwrap();
    c.transactions = Some(Arc::new(TransactionRegistry::new(
        Box::new(move |txn: &mut Transaction| match txn.handle.as_mut() {
            Some(h) => commit.commit_user_transaction(h.as_mut()),
            None => Ok(()),
        }),
        Box::new(move |txn: &mut Transaction| {
            if let Some(h) = txn.handle.as_mut() {
                let _ = rollback.rollback_user_transaction(h.as_mut());
            }
        }),
        DEFAULT_LIFETIME_SECONDS,
        Box::new(|| 0.0),
    )));
}

/// Dispatch `cmd` against the `admin` database, where a transaction is
/// committed and aborted.
#[allow(dead_code)]
pub fn dispatch_admin(cmd: &Document, c: &mut CommandContext) -> Document {
    let db = std::mem::replace(&mut c.db_name, "admin".into());
    let reply = dispatch(cmd, c);
    c.db_name = db;
    reply
}
