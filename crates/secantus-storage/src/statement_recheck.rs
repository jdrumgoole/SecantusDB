//! What a READ COMMITTED statement reads once it has waited for a row.
//!
//! On PostgreSQL such a statement keeps the snapshot it started with. When
//! the transaction it waited for has committed, it looks at the newest
//! version of that one row: if the row still satisfies the statement, the
//! statement acts on that version, else it leaves the row alone
//! (`EvalPlanQual`). Rows committed since it started stay unseen, and so do
//! new versions of the rows it does not act on.
//!
//! A WiredTiger transaction cannot write a row changed since its snapshot,
//! so the statement is run again in a newer transaction
//! ([`Storage::continue_statement`],
//! [`Storage::rebase_user_transaction_to`]). A [`StatementView`] gives that
//! run what the first one saw: the rows other transactions changed between
//! the two snapshots, as they were at the first, laid over its reads. A
//! write that chooses such a row ends the run ([`writable`]), and the next
//! one reads that row, and no other, as it is now. Whether the statement
//! still wants it is then decided by the statement itself.
//!
//! Which rows those are comes from a log of the rows each commit wrote
//! ([`log_commits`]), so that a wait costs the rows changed meanwhile and not
//! a read of the tables.

use super::*;
use std::collections::VecDeque;

/// A row's place: `(db, collection, `_id` key)`.
type RowKey = (String, String, Vec<u8>);

/// A row whose `_id` a transaction changed, by deleting it and inserting it
/// under the new one ([`note_row_moved`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MovedRow {
    db: String,
    coll: String,
    from: Vec<u8>,
    to: Vec<u8>,
}

/// What a statement saw when it started of the rows changed since.
#[derive(Default)]
pub struct StatementView {
    rows: HashMap<(String, String), Arc<TableOverlay>>,
    /// The rows it reads in their newest version.
    checked: HashSet<RowKey>,
    moved: Vec<MovedRow>,
    laid: LaidView,
}

/// A [`StatementView`] as reads have it laid over them.
#[derive(Debug, Default, Clone)]
pub(crate) struct LaidView {
    /// The rows, but for the ones checked.
    rows: HashMap<(String, String), Arc<TableOverlay>>,
    /// All of them ([`as_begun`]).
    begun: HashMap<(String, String), Arc<TableOverlay>>,
}

impl LaidView {
    pub(crate) fn clear(&mut self) {
        *self = Self::default();
    }
}

/// Which collections' rows are logged ([`log_commits`]).
pub type LoggedCollection = fn(&str, &str) -> bool;

static LOGGED: std::sync::OnceLock<LoggedCollection> = std::sync::OnceLock::new();

/// Log the rows each user transaction's commit wrote in the collections
/// `logged` accepts. The PostgreSQL server turns it on; statements of the
/// MongoDB server are not run again this way.
pub fn log_commits(logged: LoggedCollection) {
    let _ = LOGGED.set(logged);
}

/// More rows of one collection than this are not listed: a statement that
/// needs them compares the whole collection.
const MAX_LISTED: usize = 50_000;
/// The rows the log keeps, all commits together.
const MAX_LOGGED: usize = 500_000;

/// What one commit wrote.
struct Commit {
    store: usize,
    /// [`COMMITS_DONE`] just after it, `u64::MAX` while it is under way.
    done: AtomicU64,
    size: usize,
    /// Per collection the RecordIds, `None` for more than [`MAX_LISTED`].
    rows: HashMap<(String, String), Option<Vec<i64>>>,
    moved: Vec<MovedRow>,
}

#[derive(Default)]
struct CommitLog {
    commits: VecDeque<Arc<Commit>>,
    size: usize,
    /// Per store and collection, the last commit dropped from `commits`.
    dropped: HashMap<(usize, String, String), u64>,
}

static LOG: std::sync::LazyLock<Mutex<CommitLog>> = std::sync::LazyLock::new(Default::default);

/// A commit under way, in the log from before it can be seen.
pub(crate) struct Logging(Option<Arc<Commit>>);

impl Logging {
    pub(crate) fn begin(held: &Held) -> Self {
        let Some(logged) = LOGGED.get() else {
            return Self(None);
        };
        let mut rows: HashMap<(String, String), Option<Vec<i64>>> = HashMap::new();
        for (db, coll) in &held.collections {
            if logged(db, coll) {
                rows.insert((db.clone(), coll.clone()), Some(Vec::new()));
            }
        }
        if rows.is_empty() {
            return Self(None);
        }
        let mut last: Option<(&str, &str, &mut Option<Vec<i64>>)> = None;
        // One collection is the usual case: no lookup per row.
        if rows.len() == 1 {
            let ((db, coll), list) = rows.iter_mut().next().expect("one");
            last = Some((db.as_str(), coll.as_str(), list));
        }
        if let Some((db, coll, list)) = last {
            for (d, c, rid) in &held.rows {
                if c == coll && d == db {
                    push_row(list, *rid);
                }
            }
        } else {
            for (d, c, rid) in &held.rows {
                if let Some(list) = rows.get_mut(&(d.clone(), c.clone())) {
                    push_row(list, *rid);
                }
            }
        }
        let commit = Arc::new(Commit {
            store: held.store,
            done: AtomicU64::new(u64::MAX),
            size: 1 + rows.values().flatten().map(Vec::len).sum::<usize>(),
            rows,
            moved: held.moved.clone(),
        });
        let mut log = LOG.lock().unwrap_or_else(|e| e.into_inner());
        log.size += commit.size;
        log.commits.push_back(Arc::clone(&commit));
        while log.size > MAX_LOGGED && log.commits.len() > 1 {
            let Some(old) = log.commits.pop_front() else {
                break;
            };
            log.size -= old.size;
            // One still under way counts as later than every snapshot.
            let done = old.done.load(Ordering::SeqCst);
            for (db, coll) in old.rows.keys() {
                let at = log
                    .dropped
                    .entry((old.store, db.clone(), coll.clone()))
                    .or_default();
                *at = done.max(*at);
            }
        }
        Self(Some(commit))
    }
}

fn push_row(list: &mut Option<Vec<i64>>, rid: i64) {
    match list {
        Some(l) if l.len() < MAX_LISTED => l.push(rid),
        _ => *list = None,
    }
}

impl Drop for Logging {
    fn drop(&mut self) {
        if let Some(commit) = &self.0 {
            // Failed or not: a row it did not change is found to be the same.
            commit
                .done
                .store(COMMITS_DONE.load(Ordering::SeqCst), Ordering::SeqCst);
        }
    }
}

/// The rows commits have written since `epoch` in `store`; `None` for a
/// collection to compare whole.
type Changed = HashMap<(String, String), Option<HashSet<i64>>>;

fn changed_since(store: usize, epoch: u64) -> (Changed, Vec<MovedRow>) {
    let log = LOG.lock().unwrap_or_else(|e| e.into_inner());
    let mut out: Changed = HashMap::new();
    let mut moved = Vec::new();
    for ((s, db, coll), done) in &log.dropped {
        if *s == store && *done > epoch {
            out.insert((db.clone(), coll.clone()), None);
        }
    }
    for c in &log.commits {
        if c.store != store || c.done.load(Ordering::SeqCst) <= epoch {
            continue;
        }
        for (key, rows) in &c.rows {
            let e = out
                .entry(key.clone())
                .or_insert_with(|| Some(HashSet::new()));
            match (e.as_mut(), rows) {
                (Some(all), Some(rows)) => all.extend(rows),
                _ => *e = None,
            }
        }
        moved.extend(c.moved.iter().cloned());
    }
    (out, moved)
}

thread_local! {
    /// The rows a write chose in a version that is no longer the newest,
    /// since the last [`take_rechecks`].
    static RECHECKS: RefCell<Vec<RowKey>> = const { RefCell::new(Vec::new()) };
    /// Other rows the statement is to read in their newest version when it is
    /// run again ([`Storage::recheck_too`]).
    static ALONG: RefCell<Vec<RowKey>> = const { RefCell::new(Vec::new()) };
    static BEGUN: Cell<bool> = const { Cell::new(false) };
    static LATEST: Cell<bool> = const { Cell::new(false) };
}

/// Has a write just been refused because it chose rows the statement has to
/// look at again? There is then nobody to wait for.
pub fn rechecks_pending() -> bool {
    RECHECKS.with(|r| !r.borrow().is_empty())
}

/// Forget them: the statement is not run again.
pub fn forget_rechecks() {
    RECHECKS.with(|r| r.borrow_mut().clear());
    ALONG.with(|r| r.borrow_mut().clear());
}

/// Run `f` reading every row in its newest version, as PostgreSQL's
/// constraint checks do whatever the statement's snapshot is.
pub fn reading_latest<T>(f: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            LATEST.with(|l| l.set(self.0));
        }
    }
    let _restore = Restore(LATEST.with(|l| l.replace(true)));
    f()
}

/// While it stands, the running statement reads the rows it is checking again
/// as set by [`as_begun`] or [`as_checked`].
pub struct Reading(bool);

impl Drop for Reading {
    fn drop(&mut self) {
        BEGUN.with(|b| b.set(self.0));
    }
}

/// Read every row as the statement began with it. What a write's expressions
/// read beside the row they are for: only that row is looked at again.
pub fn as_begun() -> Reading {
    Reading(BEGUN.with(|b| b.replace(true)))
}

/// Read the rows checked in their newest version, as a subquery that locks
/// its rows does whatever it is part of.
pub fn as_checked() -> Reading {
    Reading(BEGUN.with(|b| b.replace(false)))
}

/// The running statement's view of `(db, coll)`.
pub(crate) fn overlay(db: &str, coll: &str) -> Option<Arc<TableOverlay>> {
    if LATEST.with(Cell::get) {
        return None;
    }
    let held = active_held_rows()?;
    let h = held.lock().unwrap_or_else(|e| e.into_inner());
    let laid = if BEGUN.with(Cell::get) {
        &h.statement_view.begun
    } else {
        &h.statement_view.rows
    };
    if laid.is_empty() {
        return None;
    }
    laid.get(&(db.to_string(), coll.to_string())).cloned()
}

fn refuse(db: &str, coll: &str, keys: Vec<Vec<u8>>) -> StorageError {
    LAST_ROW.with(|l| l.borrow_mut().take());
    RECHECKS.with(|r| {
        r.borrow_mut().extend(
            keys.into_iter()
                .map(|k| (db.to_string(), coll.to_string(), k)),
        )
    });
    StorageError::WriteConflict
}

/// Those of `rows`, the candidates of a write under `filter`, that the
/// running statement sees. One it sees in an older version is to be looked at
/// again first: a conflict.
pub(crate) fn writable(
    db: &str,
    coll: &str,
    filter: &Document,
    mut rows: Vec<ScannedDoc>,
) -> Result<Vec<ScannedDoc>> {
    let Some(seen) = overlay(db, coll) else {
        return Ok(rows);
    };
    let mut again = Vec::new();
    for (key, (_, blob)) in seen.rows_for(filter) {
        let raw =
            bson::RawDocument::from_bytes(blob).map_err(|_| StorageError::QueryUnsupported)?;
        if secantus_core::query::matches_raw(raw, filter, &Vars::new(), None)
            .map_err(query_fault)?
        {
            again.push(key.clone());
        }
    }
    if !again.is_empty() {
        return Err(refuse(db, coll, again));
    }
    let mut keep = Vec::with_capacity(rows.len());
    for (_, blob) in &rows {
        keep.push(!seen.rows.contains_key(&id_key_of_blob(blob)?));
    }
    let mut keep = keep.into_iter();
    rows.retain(|_| keep.next().unwrap_or(true));
    Ok(rows)
}

impl UserTransactionHandle {
    /// Lay the innermost statement's view over the transaction's reads.
    pub(crate) fn show_statement_view(&self) {
        let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        held.statement_view = self
            .statement_views
            .last()
            .map(|v| v.laid.clone())
            .unwrap_or_default();
    }

    /// Is a statement that has waited, or one run inside another, running in it?
    pub fn has_statement_view(&self) -> bool {
        !self.statement_views.is_empty()
    }

    /// The statement that waited has ended: the next one sees what its own
    /// snapshot does.
    pub fn end_statement_views(&mut self) {
        if !self.statement_views.is_empty() {
            self.statement_views.clear();
            let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
            held.statement_view.clear();
        }
    }

    /// The innermost running statement is to be run again: from here on what
    /// it has seen is kept for it. `missed` is the row it waited for.
    pub fn keep_statement_view(&mut self, missed: Option<&WrittenRow>) {
        if self.statement_views.is_empty() {
            self.statement_views.push(StatementView::default());
        }
        self.missed = missed
            .filter(|(_, coll, _)| !coll.ends_with(ID_KEY_ROW_SUFFIX))
            .cloned();
    }
}

/// A statement run inside another that has waited: it takes a snapshot of its
/// own ([`Storage::enter_inner_statement`]).
pub struct InnerStatement {
    entered: bool,
    latest: bool,
    _reading: Reading,
}

impl Drop for InnerStatement {
    fn drop(&mut self) {
        LATEST.with(|l| l.set(self.latest));
        if !self.entered {
            return;
        }
        if let Some(hp) = Storage::active_handle() {
            // SAFETY: see `active_handle`.
            let handle = unsafe { &mut *hp };
            handle.statement_views.pop();
            handle.show_statement_view();
        }
    }
}

/// See [`Storage::row_since_snapshot`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowSince {
    Same,
    /// The document it holds now.
    Changed(Vec<u8>),
    Gone,
}

/// The documents of `(db, coll)` as one session sees them, by RecordId;
/// none when it sees no such table.
struct RowsOf<'a> {
    db: &'a str,
    coll: &'a str,
    cur: Option<DocCursor>,
}

impl<'a> RowsOf<'a> {
    fn open(session: &Session, db: &'a str, coll: &'a str) -> Result<Self> {
        let cur = match open_doc_cursor(session, db, coll, None) {
            Ok(c) => Some(c),
            Err(e) if e.is_missing_table() => None,
            Err(e) => return Err(e.into()),
        };
        Ok(Self { db, coll, cur })
    }

    fn at(&self, rid: i64) -> Result<Option<Vec<u8>>> {
        let Some(cur) = &self.cur else {
            return Ok(None);
        };
        cur.reset()?;
        cur.set_key_ssq(self.db, self.coll, &RecordId::Long(rid));
        match cur.search() {
            Ok(()) => Ok(Some(cur.get_value_u()?)),
            Err(e) if e.is_not_found() => Ok(None),
            Err(e) => Err(e.into()),
        }
    }
}

fn row_at(session: &Session, db: &str, coll: &str, rid: i64) -> Result<Option<Vec<u8>>> {
    RowsOf::open(session, db, coll)?.at(rid)
}

/// The keys of the only rows `filter` can match, when it names them.
fn keys_named(filter: &Document) -> Option<Vec<Vec<u8>>> {
    let keys = |ids: &[Bson]| -> Option<Vec<Vec<u8>>> {
        ids.iter()
            .map(|id| match id {
                Bson::RegularExpression(_) => None,
                id => id_key(id).ok(),
            })
            .collect()
    };
    match filter.get("_id") {
        Some(Bson::Document(ops)) => {
            if let Some(id) = ops.get("$eq") {
                return keys(std::slice::from_ref(id));
            }
            if let Ok(ids) = ops.get_array("$in") {
                return keys(ids);
            }
        }
        Some(Bson::RegularExpression(_)) | None => {}
        Some(id) => return keys(std::slice::from_ref(id)),
    }
    filter
        .get_array("$and")
        .ok()?
        .iter()
        .find_map(|f| f.as_document().and_then(keys_named))
}

impl TableOverlay {
    /// The rows it has, by key, that `filter` can match.
    pub(crate) fn rows_for(&self, filter: &Document) -> Vec<(&Vec<u8>, &ScannedDoc)> {
        match keys_named(filter) {
            Some(mut keys) => {
                keys.sort_unstable();
                keys.dedup();
                keys.iter()
                    .filter_map(|k| self.rows.get_key_value(k))
                    .filter_map(|(k, r)| Some((k, r.as_ref()?)))
                    .collect()
            }
            None => self
                .rows
                .iter()
                .filter_map(|(k, r)| Some((k, r.as_ref()?)))
                .collect(),
        }
    }
}

fn closed() -> StorageError {
    StorageError::Internal("transaction already closed".into())
}

impl StatementView {
    fn overlay_of(&mut self, db: &str, coll: &str) -> &mut TableOverlay {
        let overlay = self
            .rows
            .entry((db.to_string(), coll.to_string()))
            .or_insert_with(|| {
                Arc::new(TableOverlay {
                    rows: BTreeMap::new(),
                    indexed: true,
                })
            });
        Arc::make_mut(overlay)
    }

    /// Lay `rows` over the reads made in `session`, but for the rows checked.
    fn lay(&mut self, session: &Session) -> Result<()> {
        let mut out = self.rows.clone();
        for (db, coll, key) in &self.checked {
            let at = (db.clone(), coll.clone());
            let Some(Some(Some((was, _)))) = self.rows.get(&at).map(|o| o.rows.get(key)) else {
                continue;
            };
            let mut live = match was {
                RecordId::Long(rid) => row_at(session, db, coll, *rid)?.is_some(),
                RecordId::Bytes(_) => true,
            };
            // Else its newest version is under the key it was last moved to.
            let mut now = key;
            if !live {
                for m in &self.moved {
                    if m.db == *db && m.coll == *coll && m.from == *now {
                        (now, live) = (&m.to, true);
                    }
                }
            }
            if let Some(overlay) = out.get_mut(&at) {
                let overlay = Arc::make_mut(overlay);
                // Another row can have the key of one that is gone.
                overlay.rows.insert(key.clone(), None);
                if live {
                    overlay.rows.remove(now);
                }
            }
        }
        self.laid = LaidView {
            rows: out,
            begun: self.rows.clone(),
        };
        Ok(())
    }
}

impl Storage {
    /// `new`, which has begun, is about to replace `old`: keep for each
    /// running statement that waited what `old`'s snapshot sees of the rows
    /// changed between the two. `own` are the rows `old` holds: nobody else
    /// changed them.
    pub(crate) fn carry_statement_views(
        &self,
        old: &mut UserTransactionHandle,
        new: &mut UserTransactionHandle,
        own: &HashSet<WrittenRow>,
    ) -> Result<()> {
        let mut rechecks = RECHECKS.with(|r| std::mem::take(&mut *r.borrow_mut()));
        rechecks.append(&mut ALONG.with(|r| std::mem::take(&mut *r.borrow_mut())));
        let missed = old.missed.take();
        let mut views = std::mem::take(&mut old.statement_views);
        if views.is_empty() {
            return Ok(());
        }
        // Nothing reads them until they are laid again: they are changed
        // without a copy.
        old.held
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .statement_view
            .clear();
        for view in &mut views {
            view.laid.clear();
        }
        let was = old.session.as_ref().ok_or_else(closed)?;
        let now = new.session.as_ref().ok_or_else(closed)?;
        let store = self as *const Self as usize;
        // A transaction with no snapshot yet has seen nothing.
        let (changed, moved) = match old.epoch {
            Some(epoch) => changed_since(store, epoch),
            None => Default::default(),
        };
        // `(key, row then, row now)` of each row that differs.
        let mut gone: Vec<(RowKey, ScannedDoc)> = Vec::new();
        let mut fresh: Vec<RowKey> = Vec::new();
        let mut differs =
            |db: &str, coll: &str, rid: i64, a: Option<Vec<u8>>, b: Option<Vec<u8>>| {
                if a == b {
                    return Ok::<_, StorageError>(());
                }
                let key = |blob: &[u8]| -> Result<RowKey> {
                    Ok((db.to_string(), coll.to_string(), id_key_of_blob(blob)?))
                };
                if let Some(b) = &b {
                    fresh.push(key(b)?);
                }
                if let Some(a) = a {
                    gone.push((key(&a)?, (RecordId::Long(rid), a)));
                }
                Ok(())
            };
        for ((db, coll), rows) in changed {
            match rows {
                Some(rows) => {
                    let mut rows: Vec<i64> = rows.into_iter().collect();
                    rows.sort_unstable();
                    let then = RowsOf::open(was, &db, &coll)?;
                    let since = RowsOf::open(now, &db, &coll)?;
                    for rid in rows {
                        // A row this transaction holds is as it left it.
                        if own.contains(&(db.clone(), coll.clone(), rid)) {
                            continue;
                        }
                        let a = then.at(rid)?;
                        let b = since.at(rid)?;
                        differs(&db, &coll, rid, a, b)?;
                    }
                }
                None => {
                    let read = |session: &Session| -> Result<BTreeMap<i64, Vec<u8>>> {
                        let mut out = BTreeMap::new();
                        self.visit_docs(session, &db, &coll, |rid, blob| {
                            if let RecordId::Long(rid) = rid {
                                if !own.contains(&(db.clone(), coll.clone(), *rid)) {
                                    out.insert(*rid, blob.to_vec());
                                }
                            }
                            Ok(())
                        })?;
                        Ok(out)
                    };
                    let (mut a, b) = (read(was)?, read(now)?);
                    for (rid, blob) in b {
                        let before = a.remove(&rid);
                        differs(&db, &coll, rid, before, Some(blob))?;
                    }
                    for (rid, blob) in a {
                        differs(&db, &coll, rid, Some(blob), None)?;
                    }
                }
            }
        }
        for view in &mut views {
            // The older version of a row seen twice is the one it started
            // with; and an `_id` seen is one row's, whichever has it now.
            for ((db, coll, key), row) in &gone {
                view.overlay_of(db, coll)
                    .rows
                    .entry(key.clone())
                    .or_insert_with(|| Some(row.clone()));
            }
            for (db, coll, key) in &fresh {
                view.overlay_of(db, coll)
                    .rows
                    .entry(key.clone())
                    .or_insert(None);
            }
            view.moved.extend(moved.iter().cloned());
        }
        if let Some(view) = views.last_mut() {
            view.checked.extend(rechecks);
            if let Some((db, coll, rid)) = missed {
                // Known by the version the statement chose, or by the newer
                // one it read already.
                if let Some(blob) = row_at(was, &db, &coll, rid)? {
                    view.checked.insert((db, coll, id_key_of_blob(&blob)?));
                }
            }
        }
        for view in &mut views {
            view.lay(now)?;
        }
        new.statement_views = views;
        new.show_statement_view();
        Ok(())
    }

    /// Replace `old`, a READ COMMITTED transaction whose statement is run
    /// again, by `new`, just opened: nothing `old` wrote is kept, and the
    /// statement reads as it began to ([`UserTransactionHandle::keep_statement_view`]).
    pub fn continue_statement(
        &self,
        old: &mut UserTransactionHandle,
        mut new: UserTransactionHandle,
    ) -> Result<()> {
        if old.session.is_none() {
            // It failed as it committed: it starts again.
            *old = new;
            return Ok(());
        }
        self.pin_snapshot(&mut new)?;
        let own = {
            let held = old.held.lock().unwrap_or_else(|e| e.into_inner());
            held.rows.clone()
        };
        if let Err(e) = self.carry_statement_views(old, &mut new, &own) {
            self.rollback_user_transaction(&mut new)?;
            return Err(e);
        }
        // The savepoints stay. All they have recorded is of the attempt.
        let mut undo = {
            let mut held = old.held.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut held.undo)
        };
        undo.forget_records();
        self.rollback_user_transaction(old)?;
        new.held.lock().unwrap_or_else(|e| e.into_inner()).undo = undo;
        *old = new;
        Ok(())
    }

    /// A statement starts inside the one running on this thread (user code it
    /// calls): it takes a snapshot of its own.
    pub fn enter_inner_statement(&self) -> InnerStatement {
        let mut inner = InnerStatement {
            entered: false,
            latest: LATEST.with(|l| l.replace(false)),
            _reading: as_checked(),
        };
        if let Some(hp) = Self::active_handle() {
            // SAFETY: see `active_handle`.
            let handle = unsafe { &mut *hp };
            // The outer statement keeps its own, should this one have to wait.
            if handle.statement_views.is_empty() {
                handle.statement_views.push(StatementView::default());
            }
            handle.statement_views.push(StatementView::default());
            handle.show_statement_view();
            inner.entered = true;
        }
        inner
    }

    /// The transaction whose statement runs on this thread, for `f`.
    pub fn with_active_handle<T>(
        &self,
        f: impl FnOnce(&mut UserTransactionHandle) -> T,
    ) -> Option<T> {
        // SAFETY: see `active_handle`.
        Self::active_handle().map(|hp| f(unsafe { &mut *hp }))
    }

    /// Has a transaction parked by `PREPARE TRANSACTION` changed `row`
    /// ([`Held::changes`])?
    pub fn prepared_changes(&self, row: &WrittenRow) -> bool {
        self.prepared_xacts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .any(|h| {
                h.held
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .changes(row)
            })
    }

    /// Is every row of `(db, coll)` as the running transaction sees it, as
    /// far as commits and prepared transactions go?
    pub fn unchanged_since_snapshot(&self, db: &str, coll: &str) -> Result<bool> {
        Ok(self
            .prepared_xacts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
            && !Self::behind_commits(&*self.op_session()?, db, coll))
    }

    /// What others have made of `row` since the running transaction's snapshot,
    /// in which it is there; a row the transaction holds itself is as it was.
    pub fn row_since_snapshot(&self, row: &WrittenRow) -> Result<RowSince> {
        let (db, coll, rid) = row;
        let session = self.op_session()?;
        let own = active_held_rows().is_some_and(|h| {
            h.lock()
                .unwrap_or_else(|e| e.into_inner())
                .rows
                .contains(row)
        });
        if own || !Self::behind_commits(&session, db, coll) {
            return Ok(RowSince::Same);
        }
        let seen = row_at(&session, db, coll, *rid)?;
        let now = row_at(&*self.pooled_session()?, db, coll, *rid)?;
        Ok(match now {
            None => RowSince::Gone,
            now if now == seen => RowSince::Same,
            Some(now) => RowSince::Changed(now),
        })
    }

    /// A write of the row `id` that does not look for it (a shared lock): a
    /// conflict when the running statement sees it in an older version.
    pub fn check_seen_newest(&self, db: &str, coll: &str, id: &Bson) -> Result<()> {
        let Some(seen) = overlay(db, coll) else {
            return Ok(());
        };
        let key = id_key(id)?;
        match seen.rows.get(&key) {
            Some(Some(_)) => Err(refuse(db, coll, vec![key])),
            _ => Ok(()),
        }
    }

    /// A write under `filter` is about to choose its rows: a conflict when the
    /// running statement sees one of them in an older version.
    pub fn check_chosen_newest(&self, db: &str, coll: &str, filter: &Document) -> Result<()> {
        writable(db, coll, filter, Vec::new()).map(|_| ())
    }

    /// The running statement has met a conflict; when it is run again it reads
    /// the row `id` as it is then.
    pub fn recheck_too(&self, db: &str, coll: &str, id: &Bson) -> Result<()> {
        let row = (db.to_string(), coll.to_string(), id_key(id)?);
        ALONG.with(|r| r.borrow_mut().push(row));
        Ok(())
    }

    /// The running transaction changes the `_id` of a row by writing it anew:
    /// a statement waiting for the row finds it under the new one, as
    /// PostgreSQL's does by the old version's `t_ctid`.
    pub fn note_row_moved(&self, db: &str, coll: &str, from: &Bson, to: &Bson) -> Result<()> {
        if let Some(held) = active_held_rows() {
            let moved = MovedRow {
                db: db.to_string(),
                coll: coll.to_string(),
                from: id_key(from)?,
                to: id_key(to)?,
            };
            let mut held = held.lock().unwrap_or_else(|e| e.into_inner());
            held.moved.push(moved);
        }
        Ok(())
    }
}
