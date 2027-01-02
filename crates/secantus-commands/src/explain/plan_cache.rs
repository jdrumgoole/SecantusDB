//! mongod's classic plan cache (8.2.11), per collection.
//!
//! mongod runs its trial of candidate plans (`super::trial`) once for a
//! query shape and keeps the winner, keyed by `super::cache_key`. The first
//! trial writes an INACTIVE entry holding the winner's `works`; the next
//! trial of that shape that takes no more works activates it, one that
//! takes more doubles the bar (`internalQueryCacheWorksGrowthCoefficient`,
//! 2) and keeps it inactive. A query that finds an ACTIVE entry runs its
//! plan without a trial, as long as the plan hands over its first batch or
//! runs out within ten times those works (`internalQueryCacheEvictionRatio`);
//! one that does not sends the entry inactive and the query to a trial whose
//! winner is written whatever happens (`CachedPlanStage::replan`). A branch
//! of a rooted `$or` is planned and cached on its own, and takes an active
//! entry's plan as it is (the subplanner), and its trial writes nothing when
//! the best plans tie or the winner returned nothing.
//!
//! A pipeline's front that mongod runs in SBE is planned by the same
//! classic planner, without index intersections, and cached under its `s`
//! key with `worksType: "reads"`: `works` is then the keys and documents
//! the winner read in its trial, and an active entry's plan is replanned
//! once its reads reach ten times that.
//!
//! The cache is an LRU of `internalQueryCacheMaxEntriesPerCollection`
//! (5000) entries, the latest used first, which is also the order
//! `$planCacheStats` lists them in. It is cleared when the collection's
//! indexes change -- one built, dropped, hidden or unhidden, or made
//! multikey -- and by `planCacheClear`; a collection dropped and made again
//! starts empty. Measured against mongod 8.2.11 (2026-10-27,
//! `tools/probes/plan_cache.py`).
//!
//! In memory, as mongod keeps it: a restart empties it.

use bson::{doc, Bson, Document};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use super::cache_key::CacheKey;

/// `internalQueryCacheMaxEntriesPerCollection`.
static MAX_ENTRIES: AtomicU64 = AtomicU64::new(5000);

fn max_entries() -> usize {
    MAX_ENTRIES.load(Ordering::Relaxed) as usize
}

/// Set how many entries a cache made from now on keeps. A cache here is made
/// by its first query, so those of `storage`'s collections are made first,
/// at the size they had.
pub(crate) fn set_max_entries(n: i32, storage: Option<&dyn crate::storage::Storage>) {
    if let Some(storage) = storage {
        for db in storage.list_databases().unwrap_or_default() {
            for coll in storage.list_collections(&db).unwrap_or_default() {
                if let Ok(Some(place)) = place_of(storage, &db, &coll) {
                    with(&place, |_| ());
                }
            }
        }
    }
    MAX_ENTRIES.store(u64::try_from(n).unwrap_or(0), Ordering::Relaxed);
}

/// `serverStatus.metrics.query.planCache.classic`: what each planned read
/// found in the plan cache, and what became of the entries (8.2.11). The
/// `sbe` counters beside them belong to a cache mongod keeps only under
/// `featureFlagSbeFull`, and stay at 0 there too.
struct Counters {
    hits: AtomicU64,
    misses: AtomicU64,
    skipped: AtomicU64,
    replanned: AtomicU64,
    replanned_same: AtomicU64,
    evicted: AtomicU64,
    inactive_replaced: AtomicU64,
}

static COUNTERS: Counters = Counters {
    hits: AtomicU64::new(0),
    misses: AtomicU64::new(0),
    skipped: AtomicU64::new(0),
    replanned: AtomicU64::new(0),
    replanned_same: AtomicU64::new(0),
    evicted: AtomicU64::new(0),
    inactive_replaced: AtomicU64::new(0),
};

/// What a planned read found in the cache.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Found {
    /// An active entry, though its plan may then have been replanned.
    Hit,
    /// No active entry for a query the cache may hold.
    Miss,
    /// A query it never holds (`shouldCacheQuery`), or an explained one.
    Skipped,
}

pub(crate) fn note_found(found: Found) {
    super::order::count_found(found);
}

/// [`note_found`], of a read that is not given up.
pub(super) fn add_found(found: Found) {
    let counter = match found {
        Found::Hit => &COUNTERS.hits,
        Found::Miss => &COUNTERS.misses,
        Found::Skipped => &COUNTERS.skipped,
    };
    counter.fetch_add(1, Ordering::Relaxed);
}

/// `serverStatus.metrics.query.planCache` of `storage`. A cache whose
/// collection was dropped, or whose indexes changed, since its last read is
/// emptied first, as mongod empties it there and then.
pub(crate) fn server_status(storage: Option<&dyn crate::storage::Storage>) -> Document {
    let (mut shapes, mut bytes) = (0u64, 0u64);
    if let Some(storage) = storage {
        let store = super::order::store_address(storage);
        let held: Vec<(String, String)> = {
            let guard = CACHES.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .iter()
                .flatten()
                .filter(|((s, ..), c)| {
                    *s == store && !(c.entries.is_empty() && c.forced.is_empty())
                })
                .map(|((_, db, coll), _)| (db.clone(), coll.clone()))
                .collect()
        };
        for (db, coll) in held {
            match place_of(storage, &db, &coll) {
                Ok(Some(place)) => {
                    let (n, size) = with(&place, |c| {
                        // Two entries may be one of mongod's: its key is
                        // the query with the document's values in it.
                        let forced = c
                            .forced
                            .values()
                            .filter(|e| e.query != 0)
                            .map(|e| e.query)
                            .collect::<HashSet<_>>()
                            .len();
                        let size = forced * (size_of::<ForcedEntry>() + size_of::<u128>());
                        (c.entries.len() + forced, c.counted + size as u64)
                    });
                    shapes += n as u64;
                    bytes += size;
                }
                Ok(None) => forget(store, &db, &coll),
                Err(_) => {}
            }
        }
    }
    let n = |c: &AtomicU64| c.load(Ordering::Relaxed) as i64;
    let c = &COUNTERS;
    let counts = |on: i64| {
        doc! {
            "cached_plans_evicted": on * n(&c.evicted),
            "hits": on * n(&c.hits),
            "inactive_cached_plans_replaced": on * n(&c.inactive_replaced),
            "misses": on * n(&c.misses),
            "replanned": on * n(&c.replanned),
            "replanned_plan_is_cached_plan": on * n(&c.replanned_same),
            "skipped": on * n(&c.skipped),
        }
    };
    doc! {
        "totalQueryShapes": shapes as i64,
        "totalSizeEstimateBytes": bytes as i64,
        "classic": counts(1),
        "sbe": counts(0),
    }
}

/// The collection is gone, and its cache with it.
fn forget(store: usize, db: &str, coll: &str) {
    let mut guard = CACHES.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(map) = guard.as_mut() {
        map.remove(&(store, db.to_string(), coll.to_string()));
    }
}

/// A renamed collection keeps its cache, under its new name.
pub(crate) fn renamed(storage: &dyn crate::storage::Storage, from: (&str, &str), to: (&str, &str)) {
    let store = super::order::store_address(storage);
    let mut guard = CACHES.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(map) = guard.as_mut() {
        if let Some(cache) = map.remove(&(store, from.0.to_string(), from.1.to_string())) {
            map.insert((store, to.0.to_string(), to.1.to_string()), cache);
        }
    }
}

/// `internalQueryCacheWorksGrowthCoefficient`.
const GROWTH: f64 = 2.0;

/// One cache entry, with what `$planCacheStats` reports of it.
#[derive(Clone, Debug)]
pub(crate) struct Entry {
    pub key: String,
    pub shape_hash: u32,
    pub key_hash: u32,
    /// The shape `planCacheClear` names (`encodeForPlanCacheCommand`).
    pub command_shape: String,
    pub active: bool,
    pub works: i64,
    /// `worksType: "reads"`: the plan runs in SBE, and `works` counts the
    /// keys and documents its trial read.
    pub reads: bool,
    pub created: bson::DateTime,
    /// The cached plan's structure (`plan::signature`).
    pub signature: String,
    /// The cached solution (`plan::solution`), which `explain` marks
    /// `isCached`.
    pub solution: String,
    pub index_filter_set: bool,
    /// `estimatedSizeBytes` (`super::entry_size`) without the `DebugInfo`;
    /// `None` where this server does not reproduce mongod's figure, and the
    /// field is left out.
    pub estimated_size: Option<i64>,
    pub solution_hash: i64,
    /// What only `$planCacheStats` reads; an entry made while the caches
    /// hold [`DEBUG_INFO_LIMIT`] bytes or more goes without.
    pub debug: Option<Arc<DebugInfo>>,
}

/// mongod's `DebugInfo`: the query an entry was made for and the trial that
/// made it. It repeats the filter for every candidate plan, so it is kept as
/// BSON, a small part of what the same documents take in memory.
#[derive(Debug, Default)]
pub(crate) struct DebugInfo {
    pub created_from: Vec<u8>,
    pub cached_plan: Vec<u8>,
    pub creation: Vec<Vec<u8>>,
    pub scores: Vec<f64>,
    /// Its part of `estimatedSizeBytes`.
    pub estimated_size: Option<i64>,
}

impl Entry {
    /// `estimatedSizeBytes`.
    fn estimated(&self) -> Option<i64> {
        let debug = match &self.debug {
            Some(d) => d.estimated_size?,
            None => 0,
        };
        Some(self.estimated_size? + debug)
    }

    /// What the entry counts towards [`DEBUG_INFO_LIMIT`]: mongod's
    /// estimate, or where there is none the bytes it holds.
    fn counted(&self) -> u64 {
        let held = || {
            let debug = self.debug.as_ref().map_or(0, |d| {
                d.created_from.len()
                    + d.cached_plan.len()
                    + d.creation.iter().map(Vec::len).sum::<usize>()
            });
            size_of::<Entry>()
                + self.key.len()
                + self.command_shape.len()
                + self.signature.len()
                + self.solution.len()
                + debug
        };
        self.estimated()
            .and_then(|n| u64::try_from(n).ok())
            .unwrap_or_else(|| held() as u64)
    }
}

/// `internalQueryCacheMaxSizeBytesBeforeStripDebugInfo`, 0.5 GB unless set:
/// an entry made while every collection's cache together is at or past it
/// keeps no `DebugInfo`, and entries made before keep theirs (measured
/// 8.2.12, 2026-12-30).
static DEBUG_INFO_LIMIT: AtomicU64 = AtomicU64::new(512 << 20);

pub(crate) fn set_debug_info_limit(bytes: i64) {
    DEBUG_INFO_LIMIT.store(u64::try_from(bytes).unwrap_or(0), Ordering::Relaxed);
}

/// Whether an entry made now for `place` keeps its [`DebugInfo`].
pub(crate) fn keeps_debug_info(place: &Place) -> bool {
    let guard = CACHES.lock().unwrap_or_else(|e| e.into_inner());
    let held: u64 = guard
        .iter()
        .flatten()
        .filter(|((store, ..), _)| *store == place.store)
        .map(|(_, c)| c.counted)
        .sum();
    held < DEBUG_INFO_LIMIT.load(Ordering::Relaxed)
}

/// One collection's cache, and the collection and indexes it was made for.
struct Collection {
    uuid: Vec<u8>,
    catalog: String,
    /// The latest used first.
    entries: Vec<Entry>,
    /// What `entries` count towards [`DEBUG_INFO_LIMIT`].
    counted: u64,
    /// The key and plan of an entry just made inactive, whose query is being
    /// planned again.
    replanning: Option<(String, i64)>,
    /// [`max_entries`] when the cache was made: mongod sizes a collection's
    /// cache once, when the collection is made or its indexes change
    /// (measured 8.2.12, 2026-12-30).
    limit: usize,
    /// The entry each sub-pipeline query of a `$lookup` keeps, whose plan
    /// cache is forced on (`forced_active`): whether it is active, and its
    /// works. By the hash of its key, which holds the query's text and can
    /// be megabytes long; the latest used `MAX_ENTRIES`, as `entries` is.
    forced: HashMap<u128, ForcedEntry>,
    /// When the collection's cache was last used ([`MAX_COLLECTIONS`]).
    used: u64,
}

/// One entry of [`Collection::forced`].
#[derive(Clone, Copy)]
pub(crate) struct ForcedEntry {
    active: bool,
    works: i64,
    /// Its plan ([`solution_hash`]).
    solution: i64,
    /// Its query's shape, its join's equality included ([`joined_shape`]).
    query: u128,
    used: u64,
}

/// How many collections keep a cache; past it the one used longest ago loses
/// its own and its next queries are planned again. A dropped collection's
/// cache goes this way.
const MAX_COLLECTIONS: usize = 10_000;

/// A count that says which of two uses came later.
fn next_use() -> u64 {
    static USES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    USES.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// Remove the entry of `map` used longest ago.
fn evict_oldest<K: Clone + Eq + std::hash::Hash, V>(
    map: &mut HashMap<K, V>,
    used: impl Fn(&V) -> u64,
) {
    let oldest = map
        .iter()
        .min_by_key(|(_, v)| used(v))
        .map(|(k, _)| k.clone());
    if let Some(k) = oldest {
        map.remove(&k);
    }
}

/// The key of `shape` in [`Collection::forced`]: 128 bits of hash, seeded for
/// this process, so that no client can choose two shapes that share one.
fn forced_key(shape: &str) -> u128 {
    use std::hash::{BuildHasher, RandomState};
    static SEEDS: std::sync::LazyLock<(RandomState, RandomState)> =
        std::sync::LazyLock::new(|| (RandomState::new(), RandomState::new()));
    u128::from(SEEDS.0.hash_one(shape)) << 64 | u128::from(SEEDS.1.hash_one(shape))
}

/// Each store's collections, by the store's address, database and name.
type Caches = HashMap<(usize, String, String), Collection>;

static CACHES: Mutex<Option<Caches>> = Mutex::new(None);

/// Which collection a cache belongs to: the store (by address), the
/// namespace, the collection's UUID and its indexes as the planner sees
/// them. A different UUID or catalog empties the cache.
pub(crate) struct Place<'a> {
    pub store: usize,
    pub db: &'a str,
    pub coll: &'a str,
    pub uuid: Vec<u8>,
    pub catalog: String,
}

fn with<T>(place: &Place, f: impl FnOnce(&mut Collection) -> T) -> T {
    let mut guard = CACHES.lock().unwrap_or_else(|e| e.into_inner());
    let map = guard.get_or_insert_with(HashMap::new);
    let key = (place.store, place.db.to_string(), place.coll.to_string());
    if map.len() >= MAX_COLLECTIONS && !map.contains_key(&key) {
        evict_oldest(map, |c| c.used);
    }
    let cache = map.entry(key).or_insert_with(|| Collection {
        uuid: place.uuid.clone(),
        catalog: place.catalog.clone(),
        entries: Vec::new(),
        counted: 0,
        replanning: None,
        limit: max_entries(),
        forced: HashMap::new(),
        used: 0,
    });
    cache.used = next_use();
    if cache.uuid != place.uuid || cache.catalog != place.catalog {
        cache.uuid = place.uuid.clone();
        cache.catalog = place.catalog.clone();
        cache.entries.clear();
        cache.counted = 0;
        cache.limit = max_entries();
        cache.forced.clear();
    }
    f(cache)
}

/// The entry for `key`, moved to the front (`LRUKeyValue::get`).
pub(crate) fn get(place: &Place, key: &CacheKey) -> Option<Entry> {
    with(place, |c| {
        let at = c.entries.iter().position(|e| e.key == key.key)?;
        let entry = c.entries.remove(at);
        c.entries.insert(0, entry.clone());
        Some(entry)
    })
}

/// `PlanCache::deactivate`.
pub(crate) fn deactivate(place: &Place, key: &CacheKey) {
    with(place, |c| {
        if let Some(at) = c.entries.iter().position(|e| e.key == key.key) {
            let mut entry = c.entries.remove(at);
            entry.active = false;
            COUNTERS.replanned.fetch_add(1, Ordering::Relaxed);
            c.replanning = Some((entry.key.clone(), entry.solution_hash));
            c.entries.insert(0, entry);
        }
    });
}

/// `PlanCache::set`: what a trial's winner does to the entry for its shape
/// (`getNewEntryState`). `new.works` is the trial's.
pub(crate) fn set(place: &Place, mut new: Entry) {
    with(place, |c| {
        if c.replanning.take() == Some((new.key.clone(), new.solution_hash)) {
            COUNTERS.replanned_same.fetch_add(1, Ordering::Relaxed);
        }
        let old = c
            .entries
            .iter()
            .position(|e| e.key == new.key)
            .map(|at| c.entries.remove(at));
        match old {
            None => new.active = false,
            Some(old) if old.active && new.works <= old.works => new.active = true,
            Some(old) if old.active => {
                // An active entry with fewer works stays as it is.
                c.entries.insert(0, old);
                return;
            }
            Some(old) if new.works > old.works => {
                // Worse than the inactive entry expected: the bar rises.
                let grown = ((old.works as f64) * GROWTH) as i64;
                new.works = grown.max(old.works + 1);
                new.active = false;
            }
            Some(old) => {
                if old.solution_hash != new.solution_hash {
                    COUNTERS.inactive_replaced.fetch_add(1, Ordering::Relaxed);
                }
                new.active = true;
            }
        }
        c.entries.insert(0, new);
        let over = c.entries.len().saturating_sub(c.limit) as u64;
        COUNTERS.evicted.fetch_add(over, Ordering::Relaxed);
        c.entries.truncate(c.limit);
        c.counted = c.entries.iter().map(Entry::counted).sum();
    });
}

/// `planCacheClear`: every entry, or those of one command shape.
pub(crate) fn clear(place: &Place, command_shape: Option<&str>) {
    with(place, |c| {
        match command_shape {
            None => {
                c.entries.clear();
                c.forced.clear();
            }
            Some(shape) => c.entries.retain(|e| e.command_shape != shape),
        }
        c.counted = c.entries.iter().map(Entry::counted).sum();
    });
}

/// What `PlanCache::set` does to the entry of a shape when a trial of its
/// plan took `works` (`getNewEntryState`): the entry that results as
/// `(active, works)`, `None` when the old one stays as it is.
fn next_entry(old: Option<(bool, i64)>, works: i64) -> Option<(bool, i64)> {
    match old {
        None => Some((false, works)),
        Some((true, w)) if works <= w => Some((true, works)),
        Some((true, _)) => None,
        Some((false, w)) if works > w => {
            // Worse than the inactive entry expected: the bar rises.
            Some((false, (((w as f64) * GROWTH) as i64).max(w + 1)))
        }
        Some((false, _)) => Some((true, works)),
    }
}

/// A `$lookup`'s sub-pipeline query runs with the plan cache forced on
/// (`ExpressionContext::setForcePlanCache`), so even a single plan is
/// multi-planned (`get_executor.cpp`) and written to the cache: an inactive
/// entry by the first run, which the next run of no more works activates
/// (`getNewEntryState`; one of more works only raises the bar, so a query
/// whose trial ends at its `limit`th result takes more trials the farther
/// that is), and which only the run after follows. What the run of `shape`
/// over `db.coll` does (RM-1101).
pub(crate) fn forced_run(
    storage: &dyn crate::storage::Storage,
    db: &str,
    coll: &str,
    shape: &str,
) -> Forced {
    let Ok(Some(place)) = place_of(storage, db, coll) else {
        return Forced::Unplaced;
    };
    with(&place, |c| match c.forced.get_mut(&forced_key(shape)) {
        Some(entry) if entry.active => {
            entry.used = next_use();
            Forced::Cached(entry.works)
        }
        _ => Forced::Trial,
    })
}

/// The plan cache's shape of a `$lookup` sub-pipeline's query: its filter
/// with the constants taken out (`encodeClassic`), so that queries that
/// differ in a constant share an entry as mongod's do (RM-1101). `None`
/// for a form the key does not encode.
pub(crate) fn forced_shape(query: &super::PipelineQuery) -> Option<String> {
    let parsed = super::parsed_query(&query.filter);
    let e = super::cache_key::parse(&parsed)?;
    Some(super::cache_key::shape(
        &e,
        &super::cache_key::Parts {
            sort: query.sort.as_ref(),
            projection: query.projection.as_ref(),
            collation: None,
            distinct: None,
            distinct_backward: false,
            sbe: false,
            subplanner: false,
        },
    ))
}

/// The entry of `shape`, for [`forced_restore`].
pub(crate) fn forced_entry(
    storage: &dyn crate::storage::Storage,
    (db, coll): (&str, &str),
    shape: &str,
) -> Option<ForcedEntry> {
    let place = place_of(storage, db, coll).ok()??;
    with(&place, |c| c.forced.get(&forced_key(shape)).copied())
}

/// Puts back the entry a trial that failed found: it writes none.
pub(crate) fn forced_restore(
    storage: &dyn crate::storage::Storage,
    (db, coll): (&str, &str),
    shape: &str,
    entry: Option<ForcedEntry>,
) {
    if let Ok(Some(place)) = place_of(storage, db, coll) {
        let key = forced_key(shape);
        with(&place, |c| match entry {
            Some(entry) => {
                let used = next_use();
                c.forced.insert(key, ForcedEntry { used, ..entry });
            }
            None => {
                c.forced.remove(&key);
            }
        });
    }
}

thread_local! {
    /// The shape of the `$lookup` query being planned ([`note_forced`]),
    /// and what tells its `$expr` from another's of that shape: a plan holds
    /// the expression with its constants, so two that differ in one are two
    /// plans to `inactive_cached_plans_replaced` (0: no `$expr`).
    static JOINED_SHAPE: std::cell::Cell<(u128, i64)> = const { std::cell::Cell::new((0, 0)) };
}

/// The key of a query's shape as a read outside a `$lookup` has it.
pub(crate) fn joined_shape(
    filter: &Document,
    sort: Option<&Document>,
    projection: Option<&Document>,
) -> Option<u128> {
    let query = super::PipelineQuery {
        filter: filter.clone(),
        sort: sort.filter(|s| !s.is_empty()).cloned(),
        projection: projection.filter(|p| !p.is_empty()).cloned(),
        skip: 0,
        limit: 0,
        rest: Vec::new(),
        projection_stage: None,
    };
    forced_shape(&query).map(|s| forced_key(&s))
}

/// Whether a `$lookup`'s query left an active entry for the shape of `ask`.
pub(crate) fn forced_active(
    storage: &dyn crate::storage::Storage,
    ask: &super::order::Ask,
) -> bool {
    let store = super::order::store_address(storage);
    let any = {
        let guard = CACHES.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .as_ref()
            .and_then(|m| m.get(&(store, ask.db.to_string(), ask.coll.to_string())))
            .is_some_and(|c| c.forced.values().any(|e| e.active))
    };
    if !any || ask.collation.is_some() {
        return false;
    }
    let Some(shape) = joined_shape(ask.filter, ask.sort, ask.asked.projection) else {
        return false;
    };
    holds_active(storage, ask.db, ask.coll, shape)
}

fn holds_active(storage: &dyn crate::storage::Storage, db: &str, coll: &str, shape: u128) -> bool {
    let Ok(Some(place)) = place_of(storage, db, coll) else {
        return false;
    };
    with(&place, |c| {
        c.forced.values().any(|e| e.active && e.query == shape)
    })
}

/// Counts what a query a `$lookup` or `$graphLookup` makes of `coll` found:
/// its entry, or nothing it may keep (no collection, everything, or one
/// `_id`). `forced` says what its own entry held, and `query` is the query
/// with this document's values in it.
pub(crate) fn note_forced(
    storage: &dyn crate::storage::Storage,
    db: &str,
    coll: &str,
    query: &super::PipelineQuery,
    forced: Forced,
) {
    let contested = super::order::take_joined();
    let everything = query.filter.is_empty() && query.sort.as_ref().is_none_or(|s| s.is_empty());
    let there = storage.collection_exists(db, coll).unwrap_or(true);
    let shape = joined_shape(
        &query.filter,
        query.sort.as_ref(),
        query.projection.as_ref(),
    )
    .unwrap_or(0);
    let expr = query
        .filter
        .contains_key("$expr")
        .then(|| solution_hash(&query.filter.to_string()));
    // What mongod keeps no entry for has no shape (0).
    let unkept = !there || everything || super::order::id_value(&query.filter).is_some();
    JOINED_SHAPE.with(|s| s.set((if unkept { 0 } else { shape }, expr.unwrap_or(0))));
    note_found(match (contested, forced) {
        _ if unkept => Found::Skipped,
        (Some(true), _) | (None, Forced::Cached(_)) => Found::Hit,
        (None, _) if shape != 0 && holds_active(storage, db, coll, shape) => Found::Hit,
        _ => Found::Miss,
    });
}

/// A `$graphLookup`'s search of `coll` by `filter`: it follows an entry that
/// a `$lookup` of its shape left, and leaves none itself (measured 8.2.11,
/// 2026-12-31).
pub(crate) fn note_search(
    storage: &dyn crate::storage::Storage,
    db: &str,
    coll: &str,
    filter: &Document,
) {
    if super::order::is_uncounted() {
        return;
    }
    let query = super::PipelineQuery {
        filter: filter.clone(),
        sort: None,
        projection: None,
        skip: 0,
        limit: 0,
        rest: Vec::new(),
        projection_stage: None,
    };
    super::order::take_joined();
    note_forced(storage, db, coll, &query, Forced::Trial);
}

/// How a `$lookup` sub-pipeline's query is run, as [`forced_run`] says.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Forced {
    /// The collection has no cache (it is not there): no trial is run.
    Unplaced,
    /// No entry, or an inactive one: a trial of the plan.
    Trial,
    /// An active entry of these works: its plan runs, within ten times them.
    Cached(i64),
}

/// A trial of `shape` over `db.coll` took `works`: `PlanCache::set`.
pub(crate) fn forced_set(
    storage: &dyn crate::storage::Storage,
    db: &str,
    coll: &str,
    shape: &str,
    works: i64,
    solution: i64,
) {
    let Ok(Some(place)) = place_of(storage, db, coll) else {
        return;
    };
    let (query, expr) = JOINED_SHAPE.with(std::cell::Cell::get);
    let solution = solution ^ expr;
    with(&place, |c| {
        let key = forced_key(shape);
        let kept = c.forced.get(&key).copied();
        let old = kept.map(|e| (e.active, e.works));
        if let Some((active, works)) = next_entry(old, works) {
            if old.is_none() && c.forced.len() >= c.limit {
                evict_oldest(&mut c.forced, |e| e.used);
                COUNTERS.evicted.fetch_add(1, Ordering::Relaxed);
            }
            if active && kept.is_some_and(|e| !e.active && e.solution != solution) {
                COUNTERS.inactive_replaced.fetch_add(1, Ordering::Relaxed);
            }
            let used = next_use();
            c.forced.insert(
                key,
                ForcedEntry {
                    active,
                    works,
                    solution,
                    query,
                    used,
                },
            );
        }
    });
}

/// `PlanCache::deactivate` for the entry of `shape`: the cached plan
/// ran out of its budget and the query is planned again.
pub(crate) fn forced_deactivate(
    storage: &dyn crate::storage::Storage,
    db: &str,
    coll: &str,
    shape: &str,
) {
    let Ok(Some(place)) = place_of(storage, db, coll) else {
        return;
    };
    with(&place, |c| {
        if let Some(entry) = c.forced.get_mut(&forced_key(shape)) {
            entry.active = false;
            COUNTERS.replanned.fetch_add(1, Ordering::Relaxed);
            // The one plan it has is the plan it is planned with again.
            COUNTERS.replanned_same.fetch_add(1, Ordering::Relaxed);
        }
    });
}

/// The entries, the latest used first.
pub(crate) fn entries(place: &Place) -> Vec<Entry> {
    with(place, |c| c.entries.clone())
}

/// The plan's `solutionHash`. mongod's is `absl::Hash` of the solution,
/// seeded per process: two equal plans hash alike within one run, and
/// differently from one run to the next. So is this.
pub(crate) fn solution_hash(solution: &str) -> i64 {
    use std::hash::{BuildHasher, Hasher};
    static SEED: std::sync::OnceLock<std::collections::hash_map::RandomState> =
        std::sync::OnceLock::new();
    let mut h = SEED
        .get_or_init(std::collections::hash_map::RandomState::new)
        .build_hasher();
    h.write(solution.as_bytes());
    h.finish() as i64
}

/// The entry as `$planCacheStats` lists it (`Explain::planCacheEntryToBSON`
/// for the classic cache), before the stage adds `host`.
pub(crate) fn to_doc(e: &Entry) -> Document {
    let shape = super::cache_key::hex(e.shape_hash);
    let mut d = doc! {
        "version": "1",
        "queryHash": shape.clone(),
        "planCacheShapeHash": shape,
        "planCacheKey": super::cache_key::hex(e.key_hash),
        "isActive": e.active,
        "works": e.works,
        "worksType": if e.reads { "reads" } else { "works" },
        "timeOfCreation": e.created,
    };
    if let Some(debug) = &e.debug {
        let read = |bytes: &[u8]| secantus_core::bsondoc::from_bytes(bytes).unwrap_or_default();
        let creation: Vec<Bson> = debug.creation.iter().map(|c| read(c).into()).collect();
        d.insert("createdFromQuery", read(&debug.created_from));
        d.insert("cachedPlan", read(&debug.cached_plan));
        d.insert("creationExecStats", creation);
        d.insert("candidatePlanScores", debug.scores.clone());
    }
    d.insert("indexFilterSet", e.index_filter_set);
    if let Some(size) = e.estimated() {
        d.insert("estimatedSizeBytes", size);
    }
    d.insert("solutionHash", e.solution_hash);
    d
}

/// The cache of collection `db.coll` of `storage`, as its reads key it.
/// `None` when there is no such collection.
pub(crate) fn place_of<'a>(
    storage: &dyn crate::storage::Storage,
    db: &'a str,
    coll: &'a str,
) -> Result<Option<Place<'a>>, crate::storage::StorageError> {
    if !storage.collection_exists(db, coll)? {
        return Ok(None);
    }
    let Ok(uuid) = storage.collection_uuid(db, coll) else {
        return Ok(None);
    };
    let catalog = super::catalog(storage, db, coll, None)?;
    Ok(Some(Place {
        store: super::order::store_address(storage),
        db,
        coll,
        uuid,
        catalog: fingerprint(storage, db, coll, &catalog)?,
    }))
}

/// The collection's indexes as the cache is cleared by: every index,
/// hidden ones too, and which of their paths hold arrays. mongod clears the
/// cache when an index is built, dropped, hidden or unhidden, and when one
/// becomes multikey.
pub(crate) fn fingerprint(
    storage: &dyn crate::storage::Storage,
    db: &str,
    coll: &str,
    catalog: &[std::sync::Arc<super::IndexInfo>],
) -> Result<String, crate::storage::StorageError> {
    let specs = storage.list_indexes(db, coll)?;
    Ok(format!("{specs:?}{catalog:?}"))
}

/// `planCacheClear` (8.2.11, `plan_cache_clear_command.cpp`): every entry
/// of the collection, or with `query` (and `sort`, `projection`,
/// `collation`) those of that shape. A collection that does not exist has
/// nothing to clear.
pub(crate) fn clear_command(
    storage: &dyn crate::storage::Storage,
    db: &str,
    coll: &str,
    cmd: &Document,
) -> Result<(), crate::CommandError> {
    let bad = |m: &str| crate::CommandError::new(2, "BadValue", m);
    let shape = if let Some(query) = cmd.get("query") {
        let Bson::Document(query) = query else {
            return Err(bad("required field query must be an object"));
        };
        let object = |field: &str| -> Result<Option<&Document>, crate::CommandError> {
            match cmd.get(field) {
                None => Ok(None),
                Some(Bson::Document(d)) => Ok(Some(d)),
                Some(_) => Err(bad(&format!("optional field {field} must be an object"))),
            }
        };
        let sort = object("sort")?;
        let projection = object("projection")?;
        let collation = match cmd.get("collation") {
            None => None,
            Some(Bson::Document(d)) if d.is_empty() => {
                return Err(bad("optional field collation cannot be an empty object"))
            }
            Some(Bson::Document(d)) => secantus_core::collation::parse(d),
            Some(_) => return Err(bad("optional field collation must be an object")),
        };
        let parsed = super::parsed_query(query);
        let Some(e) = super::cache_key::parse(&parsed) else {
            return Ok(());
        };
        Some(super::cache_key::command_shape(
            &e,
            sort.filter(|s| !s.is_empty()),
            projection,
            collation.as_ref(),
        ))
    } else {
        if ["sort", "projection", "collation"]
            .iter()
            .any(|f| cmd.contains_key(*f))
        {
            return Err(bad("sort, projection, or collation provided without query"));
        }
        None
    };
    let place = place_of(storage, db, coll).map_err(crate::util::command_error)?;
    if let Some(place) = place {
        clear(&place, shape.as_deref());
    }
    Ok(())
}

/// Index filters change what a shape is planned over: setting or clearing
/// one removes that shape's entries (`removePlanCacheEntriesByPlanCache
/// CommandKeys`, keyed by query, sort, projection and the collation given).
pub(crate) fn clear_filtered_shape(
    storage: &dyn crate::storage::Storage,
    db: &str,
    coll: &str,
    query: &Document,
    sort: Option<&Document>,
    projection: Option<&Document>,
    collation: Option<&Document>,
) -> Result<(), crate::CommandError> {
    let parsed = super::parsed_query(query);
    let Some(e) = super::cache_key::parse(&parsed) else {
        return Ok(());
    };
    let collation = collation.and_then(secantus_core::collation::parse);
    let shape = super::cache_key::command_shape(
        &e,
        sort.filter(|s| !s.is_empty()),
        projection,
        collation.as_ref(),
    );
    if let Some(place) = place_of(storage, db, coll).map_err(crate::util::command_error)? {
        clear(&place, Some(&shape));
    }
    Ok(())
}

fn bad_value(msg: String) -> crate::CommandError {
    crate::CommandError::new(9, "FailedToParse", msg)
}

/// `$planCacheStats`' argument, as mongod parses it (8.2.11): an object
/// holding at most `allHosts`, which only a sharded cluster takes.
pub(crate) fn check_spec(spec: &Bson) -> Result<(), crate::CommandError> {
    let Bson::Document(d) = spec else {
        return Err(bad_value(format!(
            "$planCacheStats value must be an object. Found: {}",
            secantus_core::query::bson_type_name(spec)
        )));
    };
    let mut fields = d.iter();
    if let Some((name, value)) = fields.next() {
        if name != "allHosts" {
            return Err(bad_value(format!(
                "$planCacheStats parameters object may contain only 'allHosts' field. Found: {name}"
            )));
        }
        if fields.next().is_some() {
            return Err(bad_value(
                "$planCacheStats parameters object may contain at most one field.".into(),
            ));
        }
        if crate::util::truthy(value) {
            return Err(crate::CommandError::new(
                4503200,
                "Location4503200",
                "$planCacheStats stage supports allHosts parameter only for sharded clusters",
            ));
        }
    }
    Ok(())
}

/// What `explain` makes of `$planCacheStats` and the stages after it, as
/// mongod's optimizer leaves them (8.2.11,
/// `DocumentSourcePlanCacheStats::doOptimizeAt`): the stage absorbs a
/// `$match` right after it, and absorbs again -- replacing the one it held
/// -- each `$match` a later stage swaps ahead of itself, which sends the
/// optimizer back to the stage. A `$match` that is right after it once it
/// has absorbed one stays where it is: the optimizer moves on from the
/// stage to that `$match`, which only merges with what follows.
pub(crate) struct Absorbed {
    /// The stage as `explain` lists it: the filter it holds as it was
    /// written when the `$match` reached it unchanged, parsed when the
    /// optimizer rewrote it on the way (a rename through `$project`, a
    /// split through `$addFields`); then `allHosts`.
    pub listed: Document,
    /// The `$match` that runs right after the stage, when it absorbed one.
    pub run: Option<Document>,
    /// The stages after it, not yet reordered.
    pub rest: Vec<Bson>,
}

/// [`Absorbed`], from the stages after `$planCacheStats` (desugared).
pub(crate) fn absorb_matches(mut rest: Vec<Bson>) -> Absorbed {
    use super::hoist::{as_match, hoist_matches, PUSHED_MATCH};
    let mut held: Option<(Document, Document)> = None;
    // The stage's own first look: a `$match` right after it.
    if let Some(filter) = rest.first().and_then(as_match).cloned() {
        rest.remove(0);
        held = Some((filter.clone(), filter));
    }
    // Then each `$match` another stage swaps ahead of itself, in turn.
    while let Some(at) = rest.iter().position(|s| as_match(s).is_some()) {
        if at == 0 {
            break;
        }
        let moved = hoist_matches(&rest[..=at]);
        let Some(front) = moved.first().and_then(as_match).cloned() else {
            break;
        };
        let pushed = moved[0]
            .as_document()
            .is_some_and(|d| d.contains_key(PUSHED_MATCH));
        let listed = if pushed || Some(&front) == as_match(&rest[at]) {
            front.clone()
        } else {
            super::parsed::parsed_query(&front)
        };
        held = Some((listed, front));
        let mut next: Vec<Bson> = moved[1..].to_vec();
        next.extend(rest[at + 1..].iter().cloned());
        rest = next;
    }
    let mut spec = Document::new();
    if let Some((listed, _)) = &held {
        spec.insert("match", listed.clone());
    }
    spec.insert("allHosts", false);
    Absorbed {
        listed: doc! { "$planCacheStats": spec },
        run: held.map(|(_, filter)| doc! { "$match": filter }),
        rest,
    }
}

thread_local! {
    /// The port of the server running this thread's pipeline.
    static PORT: std::cell::Cell<u16> = const { std::cell::Cell::new(27017) };
}

/// Say which port the server running this thread's pipeline listens on.
pub(crate) fn serving_on(port: u16) {
    PORT.with(|p| p.set(port));
}

/// `$planCacheStats`: the collection's cache entries, the latest used first,
/// those `matched` keeps (a `$match` right after the stage is absorbed into
/// it and sees the entry before `host` is added), each with this server's
/// `host`. `command_ns` is the namespace of the command it runs in.
pub(crate) fn stats_stage(
    storage: &dyn crate::storage::Storage,
    db: &str,
    coll: &str,
    command_ns: &str,
    matched: &dyn Fn(&Document) -> Result<bool, crate::CommandError>,
) -> Result<Vec<Document>, crate::CommandError> {
    let ns = format!("{db}.{coll}");
    let place = place_of(storage, db, coll)
        .map_err(crate::util::command_error)?
        .ok_or_else(|| {
            crate::CommandError::new(
                50933,
                "Location50933",
                format!(
                    "Executor error during aggregate command on namespace: {command_ns} :: \
                     caused by :: collection '{ns}' does not exist"
                ),
            )
        })?;
    let host = format!("{}:{}", crate::dbhash::host_name(), PORT.with(|p| p.get()));
    let mut out = Vec::new();
    for e in entries(&place) {
        let mut d = to_doc(&e);
        if !matched(&d)? {
            continue;
        }
        d.insert("host", &host);
        out.push(d);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn place() -> Place<'static> {
        Place {
            store: 0xdead_beef,
            db: "t",
            coll: "plan_cache_unit",
            uuid: vec![1],
            catalog: "a_1,b_1".into(),
        }
    }

    fn entry(works: i64) -> Entry {
        Entry {
            key: "an[eqa,eqb]||||fc<1><1>".into(),
            shape_hash: 0,
            key_hash: 0,
            command_shape: "an[eqa,eqb]|||".into(),
            active: false,
            works,
            reads: false,
            created: bson::DateTime::now(),
            signature: String::new(),
            solution: String::new(),
            index_filter_set: false,
            estimated_size: None,
            solution_hash: 0,
            debug: None,
        }
    }

    #[test]
    fn inactive_then_active_then_grows() {
        let p = place();
        let key = CacheKey {
            key: "an[eqa,eqb]||||fc<1><1>".into(),
            shape_hash: 0,
            key_hash: 0,
        };
        clear(&p, None);
        // mongod 8.2.11 (2026-10-27): 101 works, inactive; a second trial
        // of 202 works keeps it inactive at 202; one of 101 activates it.
        set(&p, entry(101));
        let e = get(&p, &key).unwrap();
        assert!(!e.active);
        assert_eq!(e.works, 101);
        set(&p, entry(150));
        let e = get(&p, &key).unwrap();
        assert!(!e.active);
        assert_eq!(e.works, 202);
        set(&p, entry(101));
        let e = get(&p, &key).unwrap();
        assert!(e.active);
        assert_eq!(e.works, 101);
        // Deactivated, it takes a trial of fewer works to come back.
        deactivate(&p, &key);
        assert!(!get(&p, &key).unwrap().active);
        set(&p, entry(61));
        let e = get(&p, &key).unwrap();
        assert!(e.active);
        assert_eq!(e.works, 61);
        // A new catalog empties the cache.
        let moved = Place {
            catalog: "a_1,b_1,c_1".into(),
            ..place()
        };
        assert!(get(&moved, &key).is_none());
    }

    fn stages(docs: Vec<Document>) -> Vec<Bson> {
        docs.into_iter().map(Bson::Document).collect()
    }

    /// RM-466, measured against mongod 8.2.11: the first `$match` is
    /// absorbed as written, one swapped ahead later replaces it, and one
    /// right after an absorbed `$match` stays.
    #[test]
    fn absorbs_matches_as_mongods_optimizer_does() {
        let a = absorb_matches(stages(vec![doc! { "$match": { "a": 1 } }]));
        assert_eq!(
            a.listed,
            doc! { "$planCacheStats": { "match": { "a": 1 }, "allHosts": false } }
        );
        assert_eq!(a.run, Some(doc! { "$match": { "a": 1 } }));
        assert!(a.rest.is_empty());

        let a = absorb_matches(stages(vec![
            doc! { "$match": { "a": 1 } },
            doc! { "$sort": { "a": 1 } },
            doc! { "$match": { "b": 1 } },
        ]));
        assert_eq!(
            a.listed,
            doc! { "$planCacheStats": { "match": { "b": 1 }, "allHosts": false } }
        );
        assert_eq!(a.rest, stages(vec![doc! { "$sort": { "a": 1 } }]));

        let a = absorb_matches(stages(vec![
            doc! { "$match": { "a": 1 } },
            doc! { "$match": { "b": 2 } },
        ]));
        assert_eq!(a.run, Some(doc! { "$match": { "a": 1 } }));
        assert_eq!(a.rest, stages(vec![doc! { "$match": { "b": 2 } }]));

        let a = absorb_matches(stages(vec![doc! { "$limit": 3 }]));
        assert_eq!(a.listed, doc! { "$planCacheStats": { "allHosts": false } });
        assert_eq!(a.run, None);
    }
}
