//! mongod's op observer, over one collection: what each statement wrote to
//! it, reported once the statement's transaction has committed.
//!
//! mongod's observers register their work to run when a write's unit of work
//! commits, so a write that rolls back is never seen. A write here notes
//! itself while its statement runs ([`Storage::observe`]) and
//! `with_statement_txn` reports the notes after the commit, on the same
//! thread and still under the collection's lock: one collection's writes are
//! reported in the order they committed. It does not depend on the oplog,
//! which a standalone does not write.
//!
//! The MongoDB server observes `config.clusterParameters`, which no user
//! transaction may write (263), so a user transaction's writes are not
//! noted. The PostgreSQL server sets no observer.

use std::cell::RefCell;
use std::sync::OnceLock;

use crate::{Storage, StorageError, ACTIVE_TXN_SESSION};

/// One committed write to the observed collection. A rename is none, in
/// either direction (measured on mongod 8.2.11, 2026-12-01: the cluster
/// parameters stay as they were), but a rename's replaced target is a
/// [`Self::Drop`].
#[derive(Clone, Debug, PartialEq)]
pub enum ObservedOp {
    /// A document was inserted or updated: its bytes now.
    Put(Vec<u8>),
    /// A document was deleted: the bytes it had.
    Delete(Vec<u8>),
    /// The collection was dropped.
    Drop,
}

/// What each committed write is reported to. It runs under the collection's
/// lock, so it must not read or write the store.
pub type OpObserverFn = Box<dyn Fn(&ObservedOp) + Send + Sync>;

/// What checks a document a statement put in the observed collection, before
/// the statement commits: `Err((code, errmsg))` refuses the write, as
/// mongod's op observer does for `config.clusterParameters` (RM-1077). It
/// runs under the collection's lock, so it must not read or write the store.
pub type OpCheckFn = Box<dyn Fn(&[u8]) -> Result<(), (i32, String)> + Send + Sync>;

pub(crate) struct OpObserver {
    db: String,
    coll: String,
    report: OpObserverFn,
    check: OnceLock<OpCheckFn>,
}

thread_local! {
    /// What the statement transaction running on this thread wrote.
    static NOTED: RefCell<Vec<ObservedOp>> = const { RefCell::new(Vec::new()) };
}

/// One statement's notes: the enclosing statement's are kept aside and put
/// back when it ends, however it ends.
pub(crate) struct NotedScope(Vec<ObservedOp>);

impl NotedScope {
    pub(crate) fn new() -> Self {
        NotedScope(NOTED.with(|n| std::mem::take(&mut *n.borrow_mut())))
    }
}

impl Drop for NotedScope {
    fn drop(&mut self) {
        NOTED.with(|n| *n.borrow_mut() = std::mem::take(&mut self.0));
    }
}

impl Storage {
    /// Report every committed write to `db.coll` to `report`, for as long as
    /// the store is open. `false` when it already has an observer: a store
    /// has one.
    pub fn set_op_observer(&self, db: &str, coll: &str, report: OpObserverFn) -> bool {
        self.op_observer
            .set(OpObserver {
                db: db.to_string(),
                coll: coll.to_string(),
                report,
                check: OnceLock::new(),
            })
            .is_ok()
    }

    /// Check every document a statement puts in the observed collection
    /// with `check` before it commits. `false` when there is no observer,
    /// or it already has a check.
    pub fn set_op_check(&self, check: OpCheckFn) -> bool {
        self.op_observer
            .get()
            .is_some_and(|o| o.check.set(check).is_ok())
    }

    /// The running statement is about to commit: refuse it when a document
    /// it put fails the observer's check. mongod's observer checks it as the
    /// write is made, an execution-time error of the statement.
    pub(crate) fn check_observed(&self) -> Result<(), StorageError> {
        let Some(check) = self.op_observer.get().and_then(|o| o.check.get()) else {
            return Ok(());
        };
        NOTED.with(|n| {
            for op in n.borrow().iter() {
                if let ObservedOp::Put(doc) = op {
                    check(doc).map_err(|(code, errmsg)| StorageError::QueryError {
                        code,
                        errmsg,
                        exec: true,
                    })?;
                }
            }
            Ok(())
        })
    }

    /// Note a write the running statement makes to `db.coll`.
    pub(crate) fn observe(&self, db: &str, coll: &str, op: impl FnOnce() -> ObservedOp) {
        let Some(observer) = self.op_observer.get() else {
            return;
        };
        if observer.coll != coll
            || observer.db != db
            || !ACTIVE_TXN_SESSION.with(|c| c.get()).is_null()
        {
            return;
        }
        NOTED.with(|n| n.borrow_mut().push(op()));
    }

    /// The running statement committed: report what it wrote.
    pub(crate) fn report_observed(&self) {
        let Some(observer) = self.op_observer.get() else {
            return;
        };
        for op in NOTED.with(|n| std::mem::take(&mut *n.borrow_mut())) {
            (observer.report)(&op);
        }
    }
}
