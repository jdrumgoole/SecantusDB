//! mongod's logical session cache and its transaction reaper (RM-224).
//!
//! Every command that names a session puts it in the cache's set of active
//! sessions (`params::ServerParams::note_session`). Every
//! `logicalSessionRefreshMillis` (five minutes; a startup parameter) mongod
//! runs two jobs, which `refreshLogicalSessionCacheNow` and
//! `reapLogicalSessionCacheNow` run at once when test commands are on:
//!
//! * the **refresh** writes each active session's `lastUse` to
//!   `config.system.sessions` (an upsert: an `i` entry for a new record, a
//!   `u` with the `lastUse` diff for one already there), deletes the records
//!   of the sessions `endSessions` ended, closes their cursors, and starts
//!   the active set again. A record nobody refreshes is expired by the
//!   collection's TTL index `lsidTTLIndex` after
//!   `localLogicalSessionTimeoutMinutes` (30; startup only), which the TTL
//!   monitor runs like any other.
//! * the **reaper** looks at the `config.transactions` rows written more than
//!   `TransactionRecordMinimumLifetimeMinutes` (30; startup only) ago, and
//!   for each whose session has no record left in `config.system.sessions`
//!   deletes the session's retry image from `config.image_collection` and
//!   then its row -- logged deletes, all the images first -- and forgets the
//!   session's retryable writes, so a retry of one runs it again.
//!
//! Measured against mongod 8.2.11 on a one-member replica set (2026-10-27):
//! the entries, their order, the documents, and `serverStatus`'s
//! `logicalSessionRecordCache`.

use std::collections::{BTreeSet, HashSet};
use std::sync::Mutex;

use bson::{doc, Bson, Document};

use crate::cursors::CursorRegistry;
use crate::params::ServerParams;
use crate::storage::{Storage, StorageError};
use crate::topstats::TopStats;
use crate::transactions::TransactionRegistry;

/// mongod's defaults (8.2.11).
pub const DEFAULT_REFRESH_MILLIS: i64 = 300_000;
pub const DEFAULT_TIMEOUT_MINUTES: i64 = 30;
pub const DEFAULT_RECORD_LIFETIME_MINUTES: i64 = 30;

const CONFIG: &str = "config";
const SESSIONS: &str = "system.sessions";
const TRANSACTIONS: &str = "transactions";
const IMAGES: &str = "image_collection";

/// The logical session cache's state beside the active sessions: the
/// sessions ended since the last refresh, and what its jobs last did.
#[derive(Default)]
pub struct LogicalSessionCache {
    state: Mutex<CacheState>,
}

#[derive(Default)]
struct CacheState {
    /// The keys of the sessions that have ended.
    ending: BTreeSet<Vec<u8>>,
    refresh: Option<JobStats>,
    refreshes: i32,
    reap: Option<JobStats>,
    reaps: i32,
}

/// One run of a job, as `serverStatus` reports it.
#[derive(Clone, Copy)]
struct JobStats {
    started: bson::DateTime,
    finished: bson::DateTime,
    millis: i32,
    /// The refresh: (records refreshed, records ended, cursors closed); the
    /// reaper: (rows deleted, 0, 0).
    counts: (i32, i32, i32),
}

impl LogicalSessionCache {
    fn locked(&self) -> std::sync::MutexGuard<'_, CacheState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `endSessions`: the sessions leave the active set now, and the next
    /// refresh deletes their records.
    pub fn end(&self, keys: Vec<Vec<u8>>) {
        self.locked().ending.extend(keys);
    }

    /// `serverStatus.logicalSessionRecordCache`, in mongod's order.
    pub fn server_status(&self, active: usize, catalog: usize) -> Document {
        let state = self.locked();
        let zero = bson::DateTime::from_millis(0);
        let refresh = state.refresh.unwrap_or(JobStats {
            started: zero,
            finished: zero,
            millis: 0,
            counts: (0, 0, 0),
        });
        let reap = state.reap.unwrap_or(JobStats {
            started: zero,
            finished: zero,
            millis: 0,
            counts: (0, 0, 0),
        });
        doc! {
            "activeSessionsCount": active as i32,
            "sessionsCollectionJobCount": state.refreshes,
            "lastSessionsCollectionJobDurationMillis": refresh.millis,
            "lastSessionsCollectionJobDurationMillisUpdatedTimestamp": refresh.finished,
            "lastSessionsCollectionJobTimestamp": refresh.started,
            "lastSessionsCollectionJobEntriesRefreshed": refresh.counts.0,
            "lastSessionsCollectionJobEntriesRefreshedUpdatedTimestamp": refresh.finished,
            "lastSessionsCollectionJobEntriesEnded": refresh.counts.1,
            "lastSessionsCollectionJobEntriesEndedUpdatedTimestamp": refresh.finished,
            "lastSessionsCollectionJobCursorsClosed": refresh.counts.2,
            "lastSessionsCollectionJobCursorsClosedUpdatedTimestamp": refresh.finished,
            "transactionReaperJobCount": state.reaps,
            "lastTransactionReaperJobDurationMillis": reap.millis,
            "lastTransactionReaperJobDurationUpdatedTimestamp": reap.finished,
            "lastTransactionReaperJobTimestamp": reap.started,
            "lastTransactionReaperJobEntriesCleanedUp": reap.counts.0,
            "lastTransactionReaperJobEntriesCleanedUpUpdatedTimestamp": reap.finished,
            "sessionCatalogSize": catalog as i32,
        }
    }
}

/// The logical session id a record is kept under: `{id, uid}`.
fn record_id(key: &[u8]) -> Document {
    crate::session::logical_session_id(key)
}

/// The key of the session a record's `_id` names.
fn session_of(record_id: &Document) -> Option<Vec<u8>> {
    match (record_id.get("id"), record_id.get("uid")) {
        (Some(Bson::Binary(id)), Some(Bson::Binary(uid))) => {
            Some(crate::session::session_key(&id.bytes, &uid.bytes))
        }
        _ => None,
    }
}

fn elapsed_millis(since: std::time::Instant) -> i32 {
    i32::try_from(since.elapsed().as_millis()).unwrap_or(i32::MAX)
}

/// How long a session record lives without a refresh, in seconds: the TTL
/// of `lsidTTLIndex`.
pub fn session_timeout_seconds(params: &ServerParams) -> i64 {
    params.number("localLogicalSessionTimeoutMinutes", DEFAULT_TIMEOUT_MINUTES) * 60
}

/// The refresh job: write the active sessions' records, delete the ended
/// sessions' records, and close the ended (or expired) sessions' cursors.
pub fn refresh(
    storage: &dyn Storage,
    params: &ServerParams,
    cursors: Option<&CursorRegistry>,
    top: Option<&TopStats>,
) -> Result<(), StorageError> {
    let started = bson::DateTime::now();
    let clock = std::time::Instant::now();
    let cache = params.logical_sessions();
    // mongod sets the collection up again when it is missing.
    let before = sessions_state(storage, params)?;
    count_setup(top, before);
    crate::cluster_admin::record_sessions_collection_ttl(storage, session_timeout_seconds(params))?;
    let ending = std::mem::take(&mut cache.locked().ending);
    let mut active = params.take_sessions();
    // A session with only an open cursor is not refreshed: mongod writes the
    // `lastUse` of the sessions its commands used since the last refresh,
    // and of those running an operation, and looks the cursors' sessions up
    // (measured 8.2.11, 2026-12-15: its record's `lastUse` stood still
    // across a refresh).
    for key in &ending {
        active.remove(key);
    }
    let now = bson::DateTime::now();
    let mut refreshed = 0i32;
    for key in active.keys() {
        storage.update_matching(
            CONFIG,
            SESSIONS,
            &doc! {"_id": record_id(key)},
            &doc! {"$set": {"lastUse": now}},
            false,
            true,
        )?;
        refreshed += 1;
        count(top, &["writeLock", "update"]);
    }
    for key in &ending {
        storage.delete_matching(CONFIG, SESSIONS, &doc! {"_id": record_id(key)}, 1)?;
        count(top, &["writeLock", "remove"]);
    }
    // The cursors of a session that ended, or whose record has expired, are
    // closed.
    let mut closed = 0i32;
    if let Some(cursors) = cursors {
        let mut gone: HashSet<Vec<u8>> = ending.iter().cloned().collect();
        let open: Vec<Vec<u8>> = cursors.sessions();
        if !open.is_empty() {
            let ids: Vec<Bson> = open
                .iter()
                .map(|key| Bson::Document(record_id(key)))
                .collect();
            let present = present_records(storage, ids, top)?;
            for key in open {
                if !present.contains(&key) {
                    gone.insert(key);
                }
            }
        }
        closed = cursors.kill_sessions(&gone) as i32;
    }
    let mut state = cache.locked();
    state.refreshes += 1;
    state.refresh = Some(JobStats {
        started,
        finished: bson::DateTime::now(),
        millis: elapsed_millis(clock),
        counts: (refreshed, ending.len() as i32, closed),
    });
    Ok(())
}

/// The keys of the sessions among `ids` (record ids) that have a record in
/// `config.system.sessions`.
fn present_records(
    storage: &dyn Storage,
    ids: Vec<Bson>,
    top: Option<&TopStats>,
) -> Result<HashSet<Vec<u8>>, StorageError> {
    let mut present = HashSet::new();
    for chunk in ids.chunks(1000) {
        count(top, &["readLock", "queries"]);
        let filter = doc! {"_id": {"$in": chunk.to_vec()}};
        for bytes in storage.find(CONFIG, SESSIONS, &filter, None, None)? {
            let record = crate::bsondoc::from_bytes(&bytes)
                .map_err(|e| StorageError::Internal(format!("config.system.sessions: {e}")))?;
            if let Some(id) = record.get_document("_id").ok().and_then(session_of) {
                present.insert(id);
            }
        }
    }
    Ok(present)
}

/// The transaction reaper: delete the images and `config.transactions` rows
/// of the sessions that have expired.
pub fn reap(
    storage: &dyn Storage,
    params: &ServerParams,
    transactions: Option<&TransactionRegistry>,
    top: Option<&TopStats>,
) -> Result<(), StorageError> {
    let started = bson::DateTime::now();
    let clock = std::time::Instant::now();
    let lifetime = params.number(
        "TransactionRecordMinimumLifetimeMinutes",
        DEFAULT_RECORD_LIFETIME_MINUTES,
    );
    let cutoff = bson::DateTime::from_millis(
        started
            .timestamp_millis()
            .saturating_sub(lifetime.saturating_mul(60_000)),
    );
    // The sessions held in memory go first: one idle for as long, with no
    // record, is forgotten, whether or not it ever wrote a row; one whose
    // transaction is open stays (measured 8.2.11, 2026-12-29).
    if let Some(registry) = transactions {
        let idle = registry.sessions_idle_for(lifetime.saturating_mul(60) as f64);
        if !idle.is_empty() {
            let ids = idle.iter().map(|k| Bson::Document(record_id(k))).collect();
            let present = present_records(storage, ids, top)?;
            for session in idle.iter().filter(|k| !present.contains(*k)) {
                registry.forget_session(session);
            }
        }
    }
    let mut candidates: Vec<Document> = Vec::new();
    // The reaper checks the sessions collection first, and goes no further
    // when it is not set up.
    count_reap_check(top, sessions_state(storage, params)?);
    if storage.collection_exists(CONFIG, TRANSACTIONS)? {
        let filter = doc! {"lastWriteDate": {"$lt": cutoff}};
        for bytes in storage.find(CONFIG, TRANSACTIONS, &filter, None, None)? {
            let row = crate::bsondoc::from_bytes(&bytes)
                .map_err(|e| StorageError::Internal(format!("config.transactions: {e}")))?;
            if let Ok(id) = row.get_document("_id") {
                candidates.push(id.clone());
            }
        }
    }
    // The rows past a cursor's first batch are one `getMore` (from 101 of
    // them), and each expired session is two deletes, its image's first
    // (measured 8.2.11, 2026-12-29, 0 to 2,500 rows).
    if candidates.len() >= 101 {
        count_on(top, TRANSACTIONS_NS, &["readLock", "getmore"]);
    }
    let present = if candidates.is_empty() {
        HashSet::new()
    } else {
        present_records(
            storage,
            candidates.iter().cloned().map(Bson::Document).collect(),
            top,
        )?
    };
    // A session is expired when it has no record, whether or not it was
    // used since the last refresh: mongod 8.2.11 reaps the row of a session
    // no refresh has recorded yet.
    let expired: Vec<Document> = candidates
        .into_iter()
        .filter(|id| session_of(id).is_some_and(|s| !present.contains(&s)))
        .collect();
    if !expired.is_empty() && storage.collection_exists(CONFIG, IMAGES)? {
        for id in &expired {
            storage.delete_matching(CONFIG, IMAGES, &doc! {"_id": id.clone()}, 1)?;
        }
    }
    for id in &expired {
        count_on(top, "config.image_collection", &["writeLock", "remove"]);
        storage.delete_matching(CONFIG, TRANSACTIONS, &doc! {"_id": id.clone()}, 1)?;
        count_on(top, TRANSACTIONS_NS, &["writeLock", "remove"]);
        if let (Some(registry), Some(session)) = (transactions, session_of(id)) {
            registry.forget_session(&session);
        }
    }
    let cache = params.logical_sessions();
    let mut state = cache.locked();
    state.reaps += 1;
    state.reap = Some(JobStats {
        started,
        finished: bson::DateTime::now(),
        millis: elapsed_millis(clock),
        counts: (expired.len() as i32, 0, 0),
    });
    Ok(())
}

/// What the sessions collection holds, as mongod's `checkSessionsCollectionExists`
/// finds it with a `listIndexes`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SessionsState {
    /// No collection.
    Missing,
    /// A collection with no `lsidTTLIndex`.
    NoTtlIndex,
    /// An `lsidTTLIndex` expiring at another time than the server's timeout.
    WrongTimeout,
    /// The collection mongod sets up.
    Ready,
}

pub fn sessions_state(
    storage: &dyn Storage,
    params: &ServerParams,
) -> Result<SessionsState, StorageError> {
    if !storage.collection_exists(CONFIG, SESSIONS)? {
        return Ok(SessionsState::Missing);
    }
    let indexes = storage.list_indexes(CONFIG, SESSIONS)?;
    Ok(
        match indexes
            .iter()
            .find(|ix| ix.get_str("name") == Ok("lsidTTLIndex"))
        {
            None => SessionsState::NoTtlIndex,
            Some(ix) => {
                let current = ix.get("expireAfterSeconds").and_then(crate::util::as_i64);
                if current == Some(session_timeout_seconds(params)) {
                    SessionsState::Ready
                } else {
                    SessionsState::WrongTimeout
                }
            }
        },
    )
}

/// One operation of the cache's own on `config.system.sessions`, which
/// mongod's `top` counts (RM-1082).
fn count(top: Option<&TopStats>, keys: &[&'static str]) {
    count_on(top, "config.system.sessions", keys);
}

const TRANSACTIONS_NS: &str = "config.transactions";

/// [`count`] for a job's operation on another collection.
fn count_on(top: Option<&TopStats>, ns: &str, keys: &[&'static str]) {
    if let Some(top) = top {
        top.record_internal(ns, keys);
        top.count_internal_op(keys);
    }
}

/// The `listIndexes` of `config.system.sessions` that both jobs begin with.
fn count_list_indexes(top: Option<&TopStats>) {
    count(top, &["readLock", "commands"]);
}

/// A refresh sets the collection up first: a `listIndexes`, and a
/// `createIndexes` when the collection or its TTL index is not there. (A TTL
/// index of another timeout is changed by a `collMod`, which is not counted:
/// not measured.)
fn count_setup(top: Option<&TopStats>, state: SessionsState) {
    count_list_indexes(top);
    if matches!(state, SessionsState::Missing | SessionsState::NoTtlIndex) {
        count(top, &["commands"]);
    }
}

/// The reaper's look at the collection, and at `config.transactions` when
/// the collection is as it should be.
fn count_reap_check(top: Option<&TopStats>, state: SessionsState) {
    count_list_indexes(top);
    if state == SessionsState::Ready {
        count_on(top, TRANSACTIONS_NS, &["readLock", "queries"]);
    }
}

/// What the cache's two jobs count as the server starts: both run at once.
///
/// A replica-set member's refresh finds the set not yet configured and does
/// nothing, and its reaper looks at `config.system.sessions` with a
/// `listIndexes`. That is all every start made (eight starts with the
/// collection missing; six with it there): in about half of the starts with
/// the collection there the set's configuration is loaded before the jobs run,
/// and both go further (a second `listIndexes`, an update of a session
/// record, a read of `config.transactions`), a race this server does not
/// model.
///
/// A standalone's refresh sets the collection up, and its reaper runs beside
/// it, finding the collection missing on a new store (measured 8.2.11, eight
/// starts of each, 2026-12-15; the refresh also writes a session's record in
/// some runs, which is not counted here).
pub fn count_startup(top: &TopStats, before: SessionsState, standalone: bool) {
    let top = Some(top);
    if standalone {
        count_setup(top, before);
        count_reap_check(top, before);
    } else {
        count_list_indexes(top);
    }
}
