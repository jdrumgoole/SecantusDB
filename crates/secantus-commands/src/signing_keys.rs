//! The keys mongod 8.2.11's `KeysCollectionManager` keeps in
//! `admin.system.keys` (RM-1082), ported from r8.2.11's
//! `key_generator.cpp`, `keys_collection_cache.cpp` and
//! `keys_collection_manager.cpp`.
//!
//! A replica-set member that becomes primary generates its signing keys: it
//! reads the `HMAC` keys that have not expired, and inserts the ones it
//! lacks -- one valid for `KeysRotationIntervalSec` (90 days) from the
//! cluster time, and a reserve valid for the same again after it -- each
//! with a random 20-byte key and `_id` the cluster time as a 64-bit integer
//! (the reserve's one more). Nothing here signs: mongod signs a reply's
//! `$clusterTime` with them only when authorization is on, and this server
//! sends the zero signature of a set that does not.
//!
//! `top` counts what the manager does (measured on mongod 8.2.11,
//! 2026-12-15): at a restart three reads of `admin.system.keys` (the
//! monitor's refresh, the generator's read and the cache's refresh after it)
//! and three of `config.external_validation_keys` (the refresher reads it
//! first, whatever it does next); at an initiation two inserts and two or
//! three reads of `admin.system.keys`, and five or six reads of the external
//! keys, how many depending on the time the initiation took (the refresher
//! retries, at 200 ms times the failures so far, until the set is
//! initiated). A figure that depends on the time is not counted here: a
//! fresh store counts the two inserts and the two reads every run made.

use bson::{doc, Binary, Bson, Document, Timestamp};
use rand::RngCore;

use crate::storage::{Storage, StorageError};

/// `KeysRotationIntervalSec`'s default: how long a key is valid (90 days).
pub const KEYS_ROTATION_INTERVAL_SECS: u32 = 7_776_000;

/// What the manager did, for `top` to count.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct KeyWork {
    /// Reads of `admin.system.keys`.
    pub key_reads: u32,
    /// Reads of `config.external_validation_keys`.
    pub external_reads: u32,
    /// Keys inserted into `admin.system.keys`.
    pub inserts: u32,
}

fn after(a: Timestamp, b: Timestamp) -> bool {
    (a.time, a.increment) > (b.time, b.increment)
}

/// `KeysCollectionClientDirect::getNewInternalKeys`: the `HMAC` keys that
/// expire after `newer_than`, soonest first.
fn new_internal_keys(
    storage: &dyn Storage,
    newer_than: Timestamp,
) -> Result<Vec<Timestamp>, StorageError> {
    let rows = storage.find(
        "admin",
        "system.keys",
        &doc! {"purpose": "HMAC", "expiresAt": {"$gt": newer_than}},
        Some(&doc! {"expiresAt": 1_i32}),
        None,
    )?;
    let mut out: Vec<Timestamp> = rows
        .iter()
        .filter_map(|bytes| secantus_core::bsondoc::from_bytes(bytes).ok())
        .filter_map(|d| d.get_timestamp("expiresAt").ok())
        .collect();
    out.sort_by_key(|t| (t.time, t.increment));
    Ok(out)
}

fn insert_new_key(
    storage: &dyn Storage,
    key_id: i64,
    expires_at: Timestamp,
) -> Result<(), StorageError> {
    let mut key = vec![0u8; 20];
    rand::rng().fill_bytes(&mut key);
    let key_doc: Document = doc! {
        "_id": key_id,
        "purpose": "HMAC",
        "key": Bson::Binary(Binary { subtype: bson::spec::BinarySubtype::Generic, bytes: key }),
        "expiresAt": expires_at,
    };
    let bytes = secantus_core::bsondoc::to_vec(&key_doc)
        .map_err(|e| StorageError::Internal(e.to_string()))?;
    let (_, errors) = storage.insert("admin", "system.keys", vec![bytes], true)?;
    if let Some(e) = errors.first() {
        return Err(StorageError::Internal(format!(
            "inserting a signing key: {e}"
        )));
    }
    Ok(())
}

fn plus(t: Timestamp, secs: u32) -> Timestamp {
    Timestamp {
        time: t.time.saturating_add(secs),
        increment: 0,
    }
}

/// `KeyGenerator::generateNewKeysIfNeeded` at `now`, returning the keys
/// inserted.
fn generate_new_keys_if_needed(storage: &dyn Storage, now: Timestamp) -> Result<u32, StorageError> {
    let keys = new_internal_keys(storage, now)?;
    let mut iter = keys.into_iter().peekable();
    let mut key_id = ((now.time as i64) << 32) | i64::from(now.increment);
    let mut inserted = 0;
    let mut current_expires_at;
    match iter.peek().copied() {
        None => {
            current_expires_at = plus(now, KEYS_ROTATION_INTERVAL_SECS);
            insert_new_key(storage, key_id, current_expires_at)?;
            inserted += 1;
            key_id += 1;
        }
        Some(first) if after(now, first) => {
            // `getNewInternalKeys` returns what expires after `now`, so a
            // key that has expired already is never here; mongod's branch
            // is kept as it is written.
            current_expires_at = plus(now, KEYS_ROTATION_INTERVAL_SECS);
            insert_new_key(storage, key_id, current_expires_at)?;
            inserted += 1;
            key_id += 1;
            iter.next();
        }
        Some(first) => {
            current_expires_at = first;
            iter.next();
        }
    }
    match iter.peek().copied() {
        None => {
            let reserve = plus(current_expires_at, KEYS_ROTATION_INTERVAL_SECS);
            insert_new_key(storage, key_id, reserve)?;
            inserted += 1;
        }
        Some(second) if after(now, second) => {
            current_expires_at = plus(current_expires_at, KEYS_ROTATION_INTERVAL_SECS);
            insert_new_key(storage, key_id, current_expires_at)?;
            inserted += 1;
        }
        Some(_) => {}
    }
    Ok(inserted)
}

/// What a replica-set member's start does with its keys: the generator runs
/// as it becomes primary. `fresh` is a store this start initiated.
pub fn start_key_manager(storage: &dyn Storage, fresh: bool) -> Result<KeyWork, StorageError> {
    let mut work = KeyWork::default();
    if !fresh {
        // The monitor's first refresh, before the member is primary.
        work.key_reads += 1;
    }
    let now = storage.current_cluster_time();
    work.inserts = generate_new_keys_if_needed(storage, now)?;
    // The generator's read, and the cache refresh after it.
    work.key_reads += 2;
    if !fresh {
        work.external_reads = 3;
    }
    Ok(work)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_later_key_is_after_an_earlier_one() {
        let a = Timestamp {
            time: 5,
            increment: 1,
        };
        let b = Timestamp {
            time: 5,
            increment: 2,
        };
        assert!(after(b, a));
        assert!(!after(a, b));
        assert!(!after(a, a));
    }

    #[test]
    fn the_reserve_key_expires_a_rotation_after_the_first() {
        let t = Timestamp {
            time: 100,
            increment: 7,
        };
        assert_eq!(plus(t, KEYS_ROTATION_INTERVAL_SECS).time, 100 + 7_776_000);
        assert_eq!(plus(t, 1).increment, 0);
    }
}
