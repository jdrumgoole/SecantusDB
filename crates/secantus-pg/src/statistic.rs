//! `pg_statistic`: the rows ANALYZE recorded (`record_analyze`), laid out as
//! PostgreSQL's `compute_scalar_stats` fills its slots -- the most common
//! values first (`STATISTIC_KIND_MCV`, under the type's `=`), then the
//! histogram's bounds (`STATISTIC_KIND_HISTOGRAM`, under `<`) when at least
//! two remain, then the correlation (`STATISTIC_KIND_CORRELATION`, `<`).
//! `pg_stats` is PostgreSQL's own view over it.
//!
//! Only the columns whose type's equality ANALYZE models here have a row
//! (`analyze_sample`): integers, booleans, floats, `text` / `varchar`,
//! `char(n)`, `name`, `"char"`, `int2vector`, `oidvector` and the `reg*` types; a table larger than ANALYZE's sample has relation statistics
//! only. The other types a GIN index is modelled over have element
//! statistics in their arrays (`element_key`), but no row here.
//!
//! The built-in catalogs' rows are the ones PostgreSQL 15.19's `initdb`
//! leaves (RP-311): its ANALYZE of the catalogs, copied into every database
//! from `template1`, dumped into `pg15_catalog_statistics.txt` by
//! `tools/probes/pg15_system_catalog_dump.py` in heap order, and listed
//! before any table's.

use super::*;
use crate::catcache::{Cache, Inval, K};

const MCV: i32 = 1;
const HISTOGRAM: i32 = 2;
const CORRELATION: i32 = 3;
const MCELEM: i32 = 4;
const DECHIST: i32 = 5;
const DEFAULT_COLLATION: i64 = 100;
const C_COLLATION: i64 = 950;

/// The `RELSTATS_COLLECTION` row holding a database-wide ANALYZE's measure
/// of the built-in catalogs, by `"<relid>:<attnum>"` (RP-313).
pub(crate) const CATALOG_STATISTICS: &str = "\u{0}catalogs";

/// Where a database-wide ANALYZE records what it measured of each built-in
/// catalog (`vac_update_relstats`, RP-1097), in the cluster-wide namespace:
/// one document a database, `_id` its oid (0 for the shared catalogs, whose
/// `pg_class` rows are the cluster's), `sizes` holding `[relpages,
/// reltuples, relallvisible]` by relation oid.
const CATALOG_SIZES: &str = "catalog_sizes";

/// `pg_catalog`'s oid.
const PG_CATALOG_OID: i64 = 11;

/// A type's `=` and `<` operators (its default B-tree opclass), and the
/// collation its slots are recorded under (`stacollN`; 0 for a type that
/// is not collatable): the database's default for `text` and `bpchar`, and
/// `C` (950) for `name`, whose `typcollation` it is.
pub(crate) fn operators(pg_type: &str) -> Option<(i64, i64, i64)> {
    // An array of a type whose `=` and `<` are modelled: `array_eq` and
    // `array_lt` (`array_typanalyze`'s scalar stats), under the element's
    // collation.
    if let Some(elem) = array_element(pg_type) {
        let (_, _, coll) = operators(elem)?;
        return Some((1070, 1072, coll));
    }
    Some(match pg_type.trim_start_matches("pg_catalog.") {
        "int2" => (94, 95, 0),
        "int4" => (96, 97, 0),
        "int8" => (410, 412, 0),
        "float4" => (620, 622, 0),
        "float8" => (670, 672, 0),
        "bool" => (91, 58, 0),
        "oid" => (607, 609, 0),
        // `int2vector` is an array to `type_is_array` (a varlena with a
        // `typelem`), so `GetDefaultOpClass` takes `array_ops`: `array_eq`
        // and `array_lt`, not `int2vectoreq` (its rows in PostgreSQL 15.19
        // carry 1070 / 1072 and a histogram).
        "int2vector" => (1070, 1072, 0),
        // `oidvector` has its own opclass, `oidvector_ops`, which
        // `GetDefaultOpClass` finds by exact type before `array_ops`:
        // `oidvectoreq` and `oidvectorlt`.
        "oidvector" => (649, 645, 0),
        // A `reg*` type has no opclass of its own: `GetDefaultOpClass` takes
        // `oid_ops`, as the type is binary-coercible to `oid` (so `initdb`'s
        // rows for `pg_type.typinput` carry `oideq` and `oidlt`).
        t if secantus_pgplan::regobj::is_kind(t) => (607, 609, 0),
        "text" | "varchar" | "character varying" => (98, 664, DEFAULT_COLLATION),
        "bpchar" | "character" => (1054, 1058, DEFAULT_COLLATION),
        "name" => (93, 660, C_COLLATION),
        secantus_pgplan::QUOTED_CHAR => (92, 631, 0),
        t if secantus_pgplan::vector::is_vector_type(t) => {
            let oid = secantus_pgplan::user_casts::type_oid(t)?;
            let of = |op| secantus_pgplan::regobj::extension_operator_oid(op, oid, oid);
            (of("=")?, of("<")?, 0)
        }
        // `numeric_ops`, `timestamp_ops`, `timestamptz_ops`.
        "numeric" | "decimal" => (1752, 1754, 0),
        "timestamp" | "timestamp without time zone" => (2060, 2062, 0),
        "timestamptz" | "timestamp with time zone" => (1320, 1322, 0),
        // `jsonb_ops`: `jsonb_eq` and `jsonb_lt`; `jsonb` is not collatable.
        "jsonb" => (3240, 3242, 0),
        _ => return None,
    })
}

/// The collation a string column declared for itself, when its values
/// do not order by their bytes under it but by a deterministic collation's
/// comparison this server has (ICU, or a libc locale imported from the
/// host): ANALYZE sorts the column's sample by it (`varstr_cmp`), which
/// orders its histogram and measures its correlation, and records its slots
/// under it (`stacollN`, the column's `attcollation`). The stored keys stay
/// the values' bytes, equal where a deterministic collation's are.
/// `None` for a column of the default collation, one that compares by
/// bytes, and a nondeterministic collation, whose equal values ANALYZE
/// would group, which its byte keys do not.
pub(crate) fn sort_collation(c: &secantus_pgcatalog::Column) -> Option<String> {
    use secantus_pgplan::collation::{self, Resolved};
    if !matches!(
        c.pg_type.trim_start_matches("pg_catalog."),
        "text" | "varchar" | "character varying" | "bpchar" | "character"
    ) {
        return None;
    }
    let coll = c.extra.get_str("collation").ok()?.trim_matches('"');
    // A nondeterministic ICU collation too: its sort key carries no tie
    // break, so values it calls equal sort, and count, as one (RP-1838).
    match collation::resolve(coll).ok()? {
        Resolved::Libc { .. } | Resolved::Icu { .. } => {}
        _ => return None,
    }
    // Its locale opens (`pg_newlocale_from_collation`).
    collation::sort_key(coll, "").ok()?;
    Some(coll.to_string())
}

/// A sampled key's order under [`sort_collation`]'s `collation`: its sort
/// key, then, under a deterministic one, its bytes (`varstr_cmp`'s
/// `strcmp` tie-break), whose bytes order as the collation compares, and
/// are equal exactly where it calls two values equal.
pub(crate) fn collation_order(collation: &str, key: &[u8]) -> Vec<u8> {
    secantus_pgplan::collation::sort_key(collation, &String::from_utf8_lossy(key))
        .map_or_else(|_| key.to_vec(), String::into_bytes)
}

/// The `=` of a type with no `<` whose statistics are modelled
/// (`compute_distinct_stats`): `aclitem[]`'s `array_eq`, as `aclitem` has
/// `aclitemeq` and a hash opclass but no B-tree one.
pub(crate) fn equality_only(pg_type: &str) -> Option<i64> {
    match pg_type.trim_start_matches("pg_catalog.") {
        "aclitem[]" | "_aclitem" | "pg_catalog.aclitem[]" => Some(1070),
        _ => None,
    }
}

/// The element type of a one-dimensional array type (`text[]`, `_text`);
/// `None` for any other type.
pub(crate) fn array_element(pg_type: &str) -> Option<&str> {
    let t = pg_type.trim_start_matches("pg_catalog.");
    let elem = t
        .strip_suffix("[]")
        .or_else(|| t.strip_prefix('_'))?
        .trim_start_matches("pg_catalog.");
    (!elem.is_empty() && !elem.ends_with("[]")).then_some(elem)
}

/// An array's element as a column of its own, which ANALYZE samples it as.
pub(crate) fn element_column(c: &secantus_pgcatalog::Column) -> Option<secantus_pgcatalog::Column> {
    Some(secantus_pgcatalog::Column::new(
        &c.name,
        array_element(&c.pg_type)?,
        false,
    ))
}

/// An array element type with a B-tree order whose own columns' statistics
/// are not modelled (`analyze_sample`), but whose arrays' are, for
/// `arraycontsel` (RP-1514): the keys are `element_key`'s. `pg_stats` shows
/// no row of such an array, as `value_of` cannot read every key back.
pub(crate) fn element_keyed(elem: &str) -> bool {
    matches!(
        elem,
        "bytea"
            | "bit"
            | "varbit"
            | "bit varying"
            | "uuid"
            | "macaddr"
            | "macaddr8"
            | "money"
            | "inet"
            | "cidr"
            | "date"
            | "timestamp"
            | "timestamp without time zone"
            | "timestamptz"
            | "timestamp with time zone"
            | "time"
            | "time without time zone"
            | "timetz"
            | "time with time zone"
            | "interval"
            | "numeric"
            | "decimal"
    )
}

/// Does ANALYZE keep an array's element statistics for this element type?
/// `array_typanalyze` leaves one without a `=`, a B-tree comparison and a
/// hash function to the standard statistics: `bit`, `varbit` and `money`
/// have no hash opclass, so `arraycontsel` finds no MCELEM slot for them.
pub(crate) fn element_analyzed(elem: &str) -> bool {
    operators(elem).is_some()
        || (element_keyed(elem) && !matches!(elem, "bit" | "varbit" | "bit varying" | "money"))
}

/// The key of a non-NULL element of an [`element_keyed`] type: equal where
/// the type's `=` holds, its bytes ordered as the type's B-tree comparison
/// orders its values. `None` for a value not held as its type's.
pub(crate) fn element_key(elem: &str, v: &Bson) -> Option<Vec<u8>> {
    use secantus_pgplan::{colstats::int_key, hashfn, money, net, numeric};
    Some(match (elem, v) {
        // `byteacmp`.
        ("bytea", Bson::Binary(b)) => b.bytes.clone(),
        // A bit string's digits order as `bit_cmp` (a prefix first), and
        // these types' lower-case hex as their bytes.
        ("bit" | "varbit" | "bit varying" | "uuid" | "macaddr" | "macaddr8", Bson::String(s)) => {
            s.as_bytes().to_vec()
        }
        ("money", v) => int_key(money::cents_of(v)?),
        // `network_cmp`; what follows the bar is the value as written.
        ("inet" | "cidr", Bson::String(s)) => {
            let key = net::sort_key(s)?;
            key.split('|').next()?.as_bytes().to_vec()
        }
        ("date", Bson::String(s)) => int_key(i64::from(secantus_pgplan::extstats::date_days(s)?)),
        (
            "timestamp"
            | "timestamp without time zone"
            | "timestamptz"
            | "timestamp with time zone",
            v,
        ) => int_key(
            secantus_pgplan::timestamp_bson_to_pg_micros(v).or_else(|| match v {
                Bson::String(s) => secantus_pgplan::timestamp_text_to_pg_micros(s),
                _ => None,
            })?,
        ),
        ("time" | "time without time zone", v) => int_key(hashfn::time_micros(v).ok()?),
        // `timetz_cmp_internal`: the time in UTC, then the zone.
        ("timetz" | "time with time zone", v) => {
            let (micros, zone) = hashfn::timetz_parts(v).ok()?;
            let mut key = int_key(micros + i64::from(zone) * 1_000_000);
            key.extend(int_key(i64::from(zone)));
            key
        }
        // `interval_cmp_internal`: 128 bits, the sign bit flipped.
        ("interval", v) => {
            let n = secantus_pgplan::Interval::from_bson(v)?.comparable_micros();
            ((n as u128) ^ (1 << 127)).to_be_bytes().to_vec()
        }
        ("numeric" | "decimal", v) => {
            numeric::numeric_sort_key(&numeric::numeric_operand_text(v)?).into_bytes()
        }
        _ => return None,
    })
}

/// An array's key, ordered as `array_cmp` orders arrays: element by
/// element (each its own type's key, NUL-escaped), a NULL element after
/// every value, and an array that is a prefix of another before it.
pub(crate) fn array_key(elements: &[Option<Vec<u8>>]) -> Vec<u8> {
    let mut key = Vec::new();
    for e in elements {
        match e {
            Some(k) => {
                key.push(1);
                for &b in k {
                    key.push(b);
                    if b == 0 {
                        key.push(0xFF);
                    }
                }
                key.extend([0, 0]);
            }
            None => key.push(2),
        }
    }
    key.push(0);
    key
}

/// The element keys `array_key` joined.
pub(crate) fn array_key_elements(key: &[u8]) -> Option<Vec<Option<Vec<u8>>>> {
    let mut out = Vec::new();
    let mut i = 0;
    loop {
        match *key.get(i)? {
            0 => return (i + 1 == key.len()).then_some(out),
            2 => {
                out.push(None);
                i += 1;
            }
            1 => {
                i += 1;
                let mut k = Vec::new();
                loop {
                    let b = *key.get(i)?;
                    if b == 0 {
                        let next = *key.get(i + 1)?;
                        i += 2;
                        if next == 0 {
                            break;
                        }
                        k.push(0);
                    } else {
                        k.push(b);
                        i += 1;
                    }
                }
                out.push(Some(k));
            }
            _ => return None,
        }
    }
}

/// An array's datum size, its 4-byte header included (`VARSIZE` of a
/// one-dimensional array as `construct_md_array` builds it, whose
/// elements keep 4-byte headers): the header and dimensions, a null
/// bitmap when an element is NULL, `MAXALIGN`ed, then each element padded
/// to its `typalign`.
/// `sizes` holds each non-null element's size, `None` for a NULL.
pub(crate) fn array_datum_size(elem_type: &str, sizes: &[Option<usize>]) -> usize {
    if sizes.is_empty() {
        return 16;
    }
    let maxalign = |n: usize| n.div_ceil(8) * 8;
    let nulls = sizes.iter().any(Option::is_none);
    let overhead = if nulls {
        maxalign(16 + 8 + sizes.len().div_ceil(8))
    } else {
        maxalign(16 + 8)
    };
    let align = match elem_type {
        "int2" => 2,
        "int8" | "float8" => 8,
        "bool" | "name" | secantus_pgplan::QUOTED_CHAR => 1,
        _ => 4,
    };
    let mut off = 0usize;
    // `construct_md_array` aligns after each element, the last too.
    for s in sizes.iter().flatten() {
        off = (off + s).div_ceil(align) * align;
    }
    overhead + off
}

/// The most common elements and their frequencies, MCELEM's three extra
/// numbers (least and greatest frequency, NULL-element frequency; empty
/// with no common element), and DECHIST's numbers.
pub(crate) type ArrayElementStats = (Vec<(Vec<u8>, f32)>, Vec<f32>, Vec<f32>);

/// One tracked element: (key, (frequency, delta, last array), hash, live).
type ElementEntry = (Vec<u8>, (i64, i64, usize), u32, bool);

/// The element counts of `compute_array_stats`, kept as its dynahash
/// table keeps them (`hash_create` with `num_mcelem` elements, the element
/// type's hash function): buckets are split one at a time as entries
/// outnumber them (`expand_table`), a new entry goes at the end of its
/// bucket's chain, and a scan reads the buckets in order. Which tied
/// elements ANALYZE keeps is that order (RP-1518). `hashed` is false once
/// an element's hash is not modelled, and the order is then the keys'.
struct ElementTable {
    entries: Vec<ElementEntry>,
    index: HashMap<Vec<u8>, usize>,
    buckets: Vec<Vec<usize>>,
    max_bucket: u32,
    low_mask: u32,
    high_mask: u32,
    live: usize,
    hashed: bool,
}

impl ElementTable {
    fn new(nelem: usize) -> Self {
        // `init_htab`: the next power of two at or above `nelem`.
        let nbuckets = nelem.max(1).next_power_of_two() as u32;
        ElementTable {
            entries: Vec::new(),
            index: HashMap::new(),
            buckets: vec![Vec::new(); nbuckets as usize],
            max_bucket: nbuckets - 1,
            low_mask: nbuckets - 1,
            high_mask: (nbuckets << 1) - 1,
            live: 0,
            hashed: true,
        }
    }

    fn calc_bucket(&self, hash: u32) -> usize {
        let mut bucket = hash & self.high_mask;
        if bucket > self.max_bucket {
            bucket &= self.low_mask;
        }
        bucket as usize
    }

    /// `expand_table`: split the bucket the new one pairs with, each
    /// chain keeping its order.
    fn expand(&mut self) {
        let new_bucket = self.max_bucket + 1;
        self.max_bucket = new_bucket;
        if new_bucket > self.high_mask {
            self.low_mask = self.high_mask;
            self.high_mask = new_bucket | self.low_mask;
        }
        let old_bucket = (new_bucket & self.low_mask) as usize;
        let chain = std::mem::take(&mut self.buckets[old_bucket]);
        let (mut old, mut new) = (Vec::new(), Vec::new());
        for i in chain {
            if self.calc_bucket(self.entries[i].2) == old_bucket {
                old.push(i);
            } else {
                new.push(i);
            }
        }
        self.buckets[old_bucket] = old;
        self.buckets.push(new);
    }

    /// The entry for `key`, after the split `HASH_ENTER` makes first when
    /// the entries outnumber the buckets.
    fn enter(&mut self, key: &[u8]) -> Option<&mut (i64, i64, usize)> {
        if self.live > self.max_bucket as usize {
            self.expand();
        }
        let i = *self.index.get(key)?;
        Some(&mut self.entries[i].1)
    }

    /// A new entry, at the end of its bucket's chain.
    fn insert(&mut self, key: &[u8], item: (i64, i64, usize), hash: &dyn Fn(&[u8]) -> Option<u32>) {
        let h = match hash(key) {
            Some(h) => h,
            None => {
                self.hashed = false;
                0
            }
        };
        let i = self.entries.len();
        self.entries.push((key.to_vec(), item, h, true));
        self.index.insert(key.to_vec(), i);
        let b = self.calc_bucket(h);
        self.buckets[b].push(i);
        self.live += 1;
    }

    /// `prune_element_hashtable`'s `HASH_REMOVE`s, which leave the other
    /// entries where they were.
    fn retain(&mut self, keep: impl Fn(&(i64, i64, usize)) -> bool) {
        for chain in &mut self.buckets {
            chain.retain(|&i| {
                let e = &mut self.entries[i];
                if keep(&e.1) {
                    return true;
                }
                e.3 = false;
                self.index.remove(&e.0);
                self.live -= 1;
                false
            });
        }
    }

    fn scan_order(&self) -> Vec<usize> {
        self.buckets.iter().flatten().copied().collect()
    }
}

/// `compute_array_stats`' element slots of an array column: the most
/// common elements (`STATISTIC_KIND_MCELEM`, each element counted once
/// per array, by Lossy Counting) with their frequencies followed by the
/// least and greatest of them and the frequency of a NULL element, and
/// the histogram of distinct-element counts (`STATISTIC_KIND_DECHIST`)
/// followed by their average. `arrays` holds each non-null array's
/// elements' keys; `None` with no array to analyse.
pub(crate) fn array_element_stats(
    arrays: &[Vec<Option<Vec<u8>>>],
    target: usize,
    hash: &dyn Fn(&[u8]) -> Option<u32>,
) -> Option<ArrayElementStats> {
    if arrays.is_empty() {
        return None;
    }
    let mut num_mcelem = target * 10;
    let bucket_width = (num_mcelem * 1000 / 7).max(1) as i64;
    // "Analyzed elements table": element -> (frequency, delta, last array)
    let mut tracked = ElementTable::new(num_mcelem);
    let mut counts: HashMap<i64, i64> = HashMap::new();
    let (mut b_current, mut element_no, mut null_elem_cnt) = (1i64, 0i64, 0i64);
    for (array_no, elements) in arrays.iter().enumerate() {
        let prev = element_no;
        let mut null_present = false;
        for e in elements {
            let Some(k) = e else {
                null_present = true;
                continue;
            };
            // `hash_search(HASH_ENTER)`, which may split a bucket first.
            match tracked.enter(k) {
                Some(item) => {
                    if item.2 == array_no {
                        continue;
                    }
                    item.0 += 1;
                    item.2 = array_no;
                }
                None => tracked.insert(k, (1, b_current - 1, array_no), hash),
            }
            element_no += 1;
            if element_no % bucket_width == 0 {
                // prune_element_hashtable
                tracked.retain(|item| item.0 + item.1 > b_current);
                b_current += 1;
            }
        }
        if null_present {
            null_elem_cnt += 1;
        }
        *counts.entry(element_no - prev).or_insert(0) += 1;
    }
    let nonnull = arrays.len() as f64;
    let cutoff = 9 * element_no / bucket_width;
    // `hash_seq_search`'s order, which the sort by frequency alone keeps
    // ties in as `qsort` leaves them.
    let ordered = tracked.hashed.then(|| tracked.scan_order());
    let mut items: Vec<(Vec<u8>, i64)> = match ordered {
        Some(order) => order
            .into_iter()
            .map(|i| &tracked.entries[i])
            .filter(|e| e.1 .0 > cutoff)
            .map(|e| (e.0.clone(), e.1 .0))
            .collect(),
        None => tracked
            .entries
            .iter()
            .filter(|e| e.3 && e.1 .0 > cutoff)
            .map(|e| (e.0.clone(), e.1 .0))
            .collect(),
    };
    let mut minfreq = items.iter().map(|i| i.1).min().unwrap_or(element_no);
    let maxfreq = items.iter().map(|i| i.1).max().unwrap_or(0);
    if num_mcelem < items.len() {
        if tracked.hashed {
            // `trackitem_compare_frequencies_desc`
            secantus_pgplan::pg_qsort::pg_qsort(&mut items, &mut |a, b| b.1.cmp(&a.1));
        } else {
            // An element type whose hash is not modelled: ties by element.
            items.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        }
        items.truncate(num_mcelem);
        minfreq = items.last().map_or(minfreq, |i| i.1);
    } else {
        num_mcelem = items.len();
    }
    let mut mcelem = Vec::new();
    let mut tail = Vec::new();
    if num_mcelem > 0 {
        items.sort_by(|a, b| a.0.cmp(&b.0));
        mcelem = items
            .into_iter()
            .map(|(k, f)| (k, (f as f64 / nonnull) as f32))
            .collect();
        tail = vec![
            (minfreq as f64 / nonnull) as f32,
            (maxfreq as f64 / nonnull) as f32,
            (null_elem_cnt as f64 / nonnull) as f32,
        ];
    }
    // The distinct-element count histogram.
    let num_hist = target.max(2) as i64;
    let mut sorted: Vec<(i64, i64)> = counts.into_iter().collect();
    sorted.sort_unstable();
    let delta = arrays.len() as i64 - 1;
    let mut j = 0usize;
    let mut frac = sorted[0].1 * (num_hist - 1);
    let mut hist = Vec::with_capacity(num_hist as usize + 1);
    for _ in 0..num_hist {
        while frac <= 0 {
            j += 1;
            frac += sorted[j].1 * (num_hist - 1);
        }
        hist.push(sorted[j].0 as f32);
        frac -= delta;
    }
    hist.push((element_no as f64 / nonnull) as f32);
    Some((mcelem, tail, hist))
}

/// A key `analyze_sample` made, as the column's value again.
pub(crate) fn value_of(key: &[u8], c: &secantus_pgcatalog::Column) -> Option<Bson> {
    // An array prints as its text, which the slot's array quotes.
    if let Some(e) = element_column(c) {
        let items = array_key_elements(key)?
            .iter()
            .map(|k| match k {
                Some(k) => value_of(k, &e),
                None => Some(Bson::Null),
            })
            .collect::<Option<Vec<_>>>()?;
        return Some(Bson::String(secantus_pgplan::render_array(&items)));
    }
    Some(match c.pg_type.trim_start_matches("pg_catalog.") {
        "int2" | "int4" => Bson::Int32(secantus_pgplan::colstats::int_of_key(key)? as i32),
        "int8" | "oid" => Bson::Int64(secantus_pgplan::colstats::int_of_key(key)?),
        t if secantus_pgplan::regobj::is_kind(t) => {
            secantus_pgplan::regobj::value(t, secantus_pgplan::colstats::int_of_key(key)?)
        }
        "float4" | "float8" => Bson::Double(secantus_pgplan::colstats::float_of_key(key)?),
        "bool" => Bson::Boolean(*key.first()? != 0),
        // `analyze_sample`'s microseconds since 2000, the infinities at
        // the ends, as the type prints in the session's `DateStyle` and
        // zone.
        "timestamp" | "timestamp without time zone" => {
            Bson::String(secantus_pgplan::session_timestamp_text(
                secantus_pgplan::colstats::int_of_key(key)?,
                false,
            ))
        }
        "timestamptz" | "timestamp with time zone" => {
            Bson::String(secantus_pgplan::session_timestamp_text(
                secantus_pgplan::colstats::int_of_key(key)?,
                true,
            ))
        }
        "aclitem" => Bson::String(String::from_utf8(key.to_vec()).ok()?),
        // `int2vector`: its numbers, from `analyze_sample`'s `array_key`,
        // in `int2vectorout`'s text (space-separated, which the slot's
        // array quotes: `{"1 2",1}`).
        "int2vector" => Bson::String(
            array_key_elements(key)?
                .iter()
                .map(|k| {
                    secantus_pgplan::colstats::int_of_key(k.as_deref()?).map(|n| n.to_string())
                })
                .collect::<Option<Vec<_>>>()?
                .join(" "),
        ),
        // `oidvector`: `analyze_sample`'s length-prefixed oids, in
        // `oidvectorout`'s space-separated text.
        "oidvector" => {
            let (len, oids) = key.split_first_chunk::<4>()?;
            let (oids, rest) = oids.as_chunks::<4>();
            if !rest.is_empty() || oids.len() != u32::from_be_bytes(*len) as usize {
                return None;
            }
            Bson::String(
                oids.iter()
                    .map(|o| u32::from_be_bytes(*o).to_string())
                    .collect::<Vec<_>>()
                    .join(" "),
            )
        }
        "text" | "varchar" | "character varying" | "name" | secantus_pgplan::QUOTED_CHAR => {
            Bson::String(String::from_utf8(key.to_vec()).ok()?)
        }
        // Compared trimmed, shown padded to the declared length.
        "bpchar" | "character" => {
            let text = String::from_utf8(key.to_vec()).ok()?;
            let width = if c.typmod >= 4 {
                c.typmod as usize - 4
            } else {
                0
            };
            let pad = width.saturating_sub(text.chars().count());
            Bson::String(format!("{text}{}", " ".repeat(pad)))
        }
        t if secantus_pgplan::vector::is_vector_type(t) => {
            Bson::String(secantus_pgplan::vector::text_of_sort_key(key))
        }
        _ => return None,
    })
}

/// A dumped `real`: the double the `float4` is carried as.
fn float4(text: &str) -> Option<Bson> {
    Some(Bson::Double(f64::from(text.parse::<f32>().ok()?)))
}

/// One dumped slot's values (`array_to_json` of the `anyarray`), each as its
/// element type is carried here; a type with no wider form keeps
/// PostgreSQL's text for it, which is what the array prints. An array
/// column's values are arrays themselves, each kept as its text.
fn builtin_values(elem: i64, json: &str) -> Option<Bson> {
    fn value(elem: i64, v: &serde_json::Value) -> Option<Bson> {
        let text = match v {
            serde_json::Value::Null => return Some(Bson::Null),
            serde_json::Value::Array(items) => {
                // The element type of the array (and vector) types an
                // ANALYZE of the catalogs reaches.
                let inner = match elem {
                    1005 | 22 => 21,
                    1028 | 30 => 26,
                    _ => 0,
                };
                let items = items
                    .iter()
                    .map(|v| value(inner, v))
                    .collect::<Option<Vec<_>>>()?;
                // Its own text output, which the slot's array quotes:
                // `{"{1,2}"}`, and a vector's `{"1981 1978"}`.
                return Some(Bson::String(if matches!(elem, 22 | 30) {
                    items
                        .iter()
                        .map(secantus_pgplan::value_text)
                        .collect::<Vec<_>>()
                        .join(" ")
                } else {
                    secantus_pgplan::render_array(&items)
                }));
            }
            serde_json::Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        Some(match elem {
            16 => Bson::Boolean(text == "true" || text == "t"),
            21 | 23 => Bson::Int32(text.parse().ok()?),
            20 | 26 => Bson::Int64(text.parse().ok()?),
            _ => Bson::String(text),
        })
    }
    let serde_json::Value::Array(items) = serde_json::from_str(json).ok()? else {
        return None;
    };
    items
        .iter()
        .map(|v| value(elem, v))
        .collect::<Option<Vec<_>>>()
        .map(Bson::Array)
}

/// `initdb`'s `pg_statistic` rows, parsed once: each the column names'
/// values, in the order the dump wrote them.
fn builtin_rows() -> &'static [Vec<(String, Bson)>] {
    static ROWS: OnceLock<Vec<Vec<(String, Bson)>>> = OnceLock::new();
    ROWS.get_or_init(|| {
        include_str!("pg15_catalog_statistics.txt")
            .lines()
            .map(|line| {
                let cells: Vec<Option<String>> = line
                    .split('\t')
                    .map(|c| (c != "\\N").then(|| unescape_copy_text(c)))
                    .collect();
                assert_eq!(cells.len(), 36, "pg15_catalog_statistics.txt: {line}");
                let cell = |i: usize| cells[i].as_deref().expect("dumped NOT NULL column");
                let int = |i: usize| cell(i).parse::<i64>().expect("dumped integer");
                let mut row = vec![
                    ("starelid".to_string(), Bson::Int64(int(0))),
                    ("staattnum".to_string(), Bson::Int32(int(1) as i32)),
                    ("stainherit".to_string(), Bson::Boolean(cell(2) == "t")),
                    (
                        "stanullfrac".to_string(),
                        float4(cell(3)).expect("dumped real"),
                    ),
                    ("stawidth".to_string(), Bson::Int32(int(4) as i32)),
                    (
                        "stadistinct".to_string(),
                        float4(cell(5)).expect("dumped real"),
                    ),
                ];
                for n in 0..5 {
                    let slot = n + 1;
                    let numbers = cells[21 + n].as_deref().map(|text| {
                        Bson::Array(
                            text.trim_start_matches('{')
                                .trim_end_matches('}')
                                .split(',')
                                .map(|x| float4(x).expect("dumped real"))
                                .collect(),
                        )
                    });
                    let values = match (&cells[26 + 2 * n], &cells[27 + 2 * n]) {
                        (Some(elem), Some(json)) => {
                            builtin_values(elem.parse().expect("dumped type oid"), json)
                                .expect("dumped values")
                        }
                        _ => Bson::Null,
                    };
                    row.extend([
                        (format!("stakind{slot}"), Bson::Int32(int(6 + n) as i32)),
                        (format!("staop{slot}"), Bson::Int64(int(11 + n))),
                        (format!("stacoll{slot}"), Bson::Int64(int(16 + n))),
                        (format!("stanumbers{slot}"), numbers.unwrap_or(Bson::Null)),
                        (format!("stavalues{slot}"), values),
                    ]);
                }
                row
            })
            .collect()
    })
}

/// `initdb`'s `pg_statistic` rows of the built-in catalog `starelid`, as
/// the planner reads them (RP-314).
pub(crate) fn builtin_stats(starelid: i64) -> impl Iterator<Item = &'static [(String, Bson)]> {
    builtin_rows()
        .iter()
        .filter(move |row| row.first().map(|(_, v)| v) == Some(&Bson::Int64(starelid)))
        .map(Vec::as_slice)
}

impl PgHandler {
    /// ANALYZE of the built-in catalogs, as a database-wide ANALYZE takes
    /// them (`get_all_vacuum_rels`; RP-313): each catalog column whose type's
    /// statistics are modelled here, over the catalog's rows as they stand
    /// (all of them -- no catalog outgrows ANALYZE's sample), replaces
    /// `initdb`'s row for it. A column of another type keeps `initdb`'s.
    /// The statistics ANALYZE computed for its catalogs
    /// (`columns`, from [`Self::analyze_catalog_columns`]) replace
    /// `initdb`'s, and each catalog's `pg_class` measure is updated.
    pub(crate) fn store_catalog_statistics(&self, columns: Document) -> PgWireResult<()> {
        self.put_comment_doc(
            Self::RELSTATS_COLLECTION,
            CATALOG_STATISTICS,
            Some(bson::doc! {"_id": CATALOG_STATISTICS, "catalogs": columns}),
        )?;
        self.update_catalog_relstats()
    }

    /// `do_analyze_rel` over the built-in catalogs `rels`: each column
    /// whose `initdb` statistics row this server models goes into
    /// `columns` under `"<relid>:<attnum>"`.
    pub(crate) fn analyze_catalog_columns(
        &self,
        rels: &[i64],
        columns: &mut Document,
    ) -> PgWireResult<()> {
        let target = self
            .settings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get("default_statistics_target")
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or(100);
        let int = |b: Option<&Bson>| match b {
            Some(Bson::Int32(n)) => Some(i64::from(*n)),
            Some(Bson::Int64(n)) => Some(*n),
            _ => None,
        };
        let (Some(class), Some(attribute)) = (
            Self::virtual_table("pg_class"),
            Self::virtual_table("pg_attribute"),
        ) else {
            return Ok(());
        };
        let field = |d: &TableDef, n: &str| d.field_of(n).unwrap_or_default();
        let (oid_f, relname_f) = (field(&class, "oid"), field(&class, "relname"));
        let names: HashMap<i64, String> = self
            .table_docs("pg_class")?
            .iter()
            .filter_map(|d| Some((int(d.get(&oid_f))?, d.get_str(&relname_f).ok()?.to_string())))
            .collect();
        let (relid_f, attnum_f, attname_f) = (
            field(&attribute, "attrelid"),
            field(&attribute, "attnum"),
            field(&attribute, "attname"),
        );
        let attnames: HashMap<(i64, i64), String> = self
            .table_docs("pg_attribute")?
            .iter()
            .filter_map(|d| {
                Some((
                    (int(d.get(&relid_f))?, int(d.get(&attnum_f))?),
                    d.get_str(&attname_f).ok()?.to_string(),
                ))
            })
            .collect();
        let (store, db) = (
            std::sync::Arc::as_ptr(&self.storage) as usize,
            self.stats().db,
        );
        let has_stats: std::collections::HashSet<i64> = builtin_rows()
            .iter()
            .filter_map(|r| int(Some(&r[0].1)))
            .collect();
        for &rel in rels.iter().filter(|r| has_stats.contains(r)) {
            let Some(name) = names.get(&rel) else {
                continue;
            };
            let Some(def) = Self::virtual_table(name) else {
                continue;
            };
            let mut docs = self.table_docs(name)?;
            // ANALYZE computes nothing from no rows.
            if docs.is_empty() {
                continue;
            }
            // `acquire_sample_rows` reads the heap block by block, and
            // `compute_scalar_stats` correlates each column's sort order
            // with that order (RP-358): the rows go in it, a row whose
            // place is not modelled after every placed one, in this
            // server's order.
            if let Some(order) = crate::catalog_btree::heap_order(store, db, rel) {
                let fields: Option<Vec<String>> = order
                    .attnums
                    .iter()
                    .map(|a| Some(def.column(attnames.get(&(rel, *a))?)?.field()))
                    .collect();
                if let Some(fields) = fields {
                    docs.sort_by_cached_key(|d| {
                        let values: Vec<Option<&Bson>> = fields.iter().map(|f| d.get(f)).collect();
                        order.place(&values).unwrap_or(i64::MAX)
                    });
                }
            }
            let totalrows = docs.len() as f64;
            for row in builtin_rows()
                .iter()
                .filter(|r| int(Some(&r[0].1)) == Some(rel))
            {
                let Some(attnum) = int(Some(&row[1].1)) else {
                    continue;
                };
                let Some(c) = attnames.get(&(rel, attnum)).and_then(|n| def.column(n)) else {
                    continue;
                };
                if operators(&c.pg_type).is_none() && equality_only(&c.pg_type).is_none() {
                    continue;
                }
                let f = c.field();
                let values: Vec<Option<&Bson>> = docs.iter().map(|d| d.get(&f)).collect();
                let mut entry = Self::stats_entry(c, &values, target, false, totalrows);
                entry.insert("catalog", true);
                if !entry.get_bool("unmodelled").unwrap_or(false) {
                    columns.insert(format!("{rel}:{attnum}"), entry);
                }
            }
        }
        Ok(())
    }

    /// `vac_update_relstats` of each built-in catalog a database-wide
    /// ANALYZE takes (RP-1097): the catalog's `relpages` (its heap's blocks),
    /// `reltuples` (its rows) and `relallvisible` (the visibility map's
    /// all-visible blocks), and its indexes' `reltuples`, written in place
    /// over its `pg_class` row only when one of them changed
    /// (`heap_inplace_update` under the `dirty` check). A changed row sends
    /// its invalidations at commit (`CacheInvalidateHeapTuple`): the row's
    /// two `pg_class` cache entries and the relation's cache entry, which
    /// for a relation an init file holds removes the init files
    /// (`RelationCacheInitFilePreInvalidate`). PostgreSQL 15.20, a fresh
    /// cluster (2026-11-27): `pg_database` (initdb's VACUUM measured it
    /// before `template0` and `postgres` were made) and `pg_shdescription`
    /// change; a second ANALYZE with nothing new changes none; after a
    /// CREATE TABLE, `pg_class`, `pg_type`, `pg_attribute`, `pg_depend`.
    ///
    /// The measure goes where `pg_class` keeps it: the shared catalogs'
    /// under the cluster's key 0, the others' under the database's. Not
    /// modelled: `pg_class` showing it (RP-313), and the order of the
    /// measures (PostgreSQL takes each catalog in `pg_class` order among
    /// the tables, here every catalog after them).
    fn update_catalog_relstats(&self) -> PgWireResult<()> {
        if Self::virtual_table("pg_class").is_none() {
            return Ok(());
        }
        let facts = crate::catalog_facts::builtin();
        let (store, db) = (
            std::sync::Arc::as_ptr(&self.storage) as usize,
            self.stats().db,
        );
        let mut recorded = [self.catalog_sizes(0)?, self.catalog_sizes(db)?];
        let mut changed = [false, false];
        let mut invals = Vec::new();
        let pg_class_row = |out: &mut Vec<Inval>, oid: i64| {
            let Some(rel) = facts.relations.get(&oid) else {
                return;
            };
            out.push(Inval::Cat(Cache::RelOid, vec![K::O(oid)]));
            out.push(Inval::Cat(
                Cache::RelNameNsp,
                vec![K::N(rel.name.clone()), K::O(PG_CATALOG_OID)],
            ));
            out.push(Inval::Rel(oid));
        };
        let heaps = crate::catalog_heap::initdb_heaps();
        let mut oids: Vec<i64> = heaps.keys().copied().collect();
        oids.sort_unstable();
        for oid in oids {
            let Some(rel) = facts.relations.get(&oid) else {
                continue;
            };
            if rel.kind != 'r' || Self::virtual_table(&rel.name).is_none() {
                continue;
            }
            let rows = self.table_docs(&rel.name)?.len();
            let (visible, blocks) = crate::catalog_places::heap_state(store, db, oid)
                .unwrap_or_else(|| (heaps[&oid].all_visible.clone(), heaps[&oid].blocks));
            let now = (
                i32::try_from(blocks).unwrap_or(i32::MAX),
                // `reltuples` is a `real`.
                f64::from(rows as f32),
                visible.iter().filter(|v| **v).count() as i32,
            );
            let which = usize::from(!rel.shared);
            let key = oid.to_string();
            let before = recorded[which]
                .get_array(&key)
                .ok()
                .and_then(|a| match a.as_slice() {
                    [Bson::Int32(p), Bson::Double(t), Bson::Int32(v)] => Some((*p, *t, *v)),
                    _ => None,
                })
                .or_else(|| crate::catalog_meta::initdb_class_size(oid))
                .unwrap_or((0, -1.0, 0));
            if now == before {
                continue;
            }
            recorded[which].insert(
                key,
                vec![Bson::Int32(now.0), Bson::Double(now.1), Bson::Int32(now.2)],
            );
            changed[which] = true;
            pg_class_row(&mut invals, oid);
            // Each index's `reltuples` is the table's rows again.
            if now.1 != before.1 {
                for ix in facts.indexes_of.get(&oid).into_iter().flatten() {
                    pg_class_row(&mut invals, *ix);
                }
            }
        }
        for (which, key) in [(0, 0), (1, db)] {
            if changed[which] {
                self.put_catalog_sizes(key, &recorded[which])?;
            }
        }
        if !invals.is_empty() && self.backend_pid.load(std::sync::atomic::Ordering::Relaxed) != 0 {
            self.catcache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .local(invals);
        }
        Ok(())
    }

    /// What ANALYZE last measured of the built-in catalogs `pg_class` keeps
    /// under `db` (0: the shared ones), by relation oid.
    fn catalog_sizes(&self, db: i64) -> PgWireResult<Document> {
        let ns = DatabaseRegistry::NAMESPACE;
        let exists = self
            .storage
            .collection_exists(ns, CATALOG_SIZES)
            .map_err(|e| Self::storage_err("could not read the catalogs' sizes", e))?;
        if !exists {
            return Ok(Document::new());
        }
        Ok(self
            .storage
            .find_matching(ns, CATALOG_SIZES, &bson::doc! {"_id": db})
            .map_err(|e| Self::storage_err("could not read the catalogs' sizes", e))?
            .first()
            .and_then(|b| decode_doc(b).ok())
            .and_then(|d| d.get_document("sizes").ok().cloned())
            .unwrap_or_default())
    }

    fn put_catalog_sizes(&self, db: i64, sizes: &Document) -> PgWireResult<()> {
        let ns = DatabaseRegistry::NAMESPACE;
        let err = |e| Self::storage_err("could not record the catalogs' sizes", e);
        if !self
            .storage
            .collection_exists(ns, CATALOG_SIZES)
            .map_err(err)?
        {
            self.storage
                .create_collection(ns, CATALOG_SIZES)
                .map_err(err)?;
        }
        self.storage
            .delete_matching(
                ns,
                CATALOG_SIZES,
                &bson::doc! {"_id": db},
                0,
                &secantus_core::vars::Vars::new(),
                None,
            )
            .map_err(err)?;
        let bytes = encode_doc(&bson::doc! {"_id": db, "sizes": sizes.clone()})
            .map_err(|e| Self::storage_err("could not encode the catalogs' sizes", e))?;
        self.storage
            .insert(ns, CATALOG_SIZES, vec![bytes], true)
            .map_err(err)?;
        Ok(())
    }

    /// One `pg_statistic` row of column `c` (attnum `attnum`) of relation
    /// `rel`, from what ANALYZE recorded of it; `None` when its values are
    /// not shown here.
    fn statistic_row(
        def: &TableDef,
        rel: i64,
        attnum: i16,
        c: &secantus_pgcatalog::Column,
        entry: &Document,
    ) -> Option<Document> {
        let f = |n: &str| def.field_of(n).expect("column");
        if entry.get_bool("unmodelled").unwrap_or(false) {
            return None;
        }
        let (eq, lt, coll) =
            operators(&c.pg_type).or_else(|| Some((equality_only(&c.pg_type)?, 0, 0)))?;
        // A catalog's collatable column is `C` (its `attcollation`); a
        // column's own collation is its own.
        let coll = if coll != 0 && entry.get_bool("catalog").unwrap_or(false) {
            C_COLLATION
        } else if let Some(own) = sort_collation(c) {
            secantus_pgplan::regobj::collation_names()
                .into_iter()
                .find(|(n, _)| *n == own)
                .map_or(coll, |(_, oid)| oid)
        } else {
            coll
        };
        // A numeric's or a jsonb's slot value is the datum ANALYZE kept, at
        // its own scale, which its key does not hold (`stats_entry`'s
        // `shown`).
        let shown: Vec<(Vec<u8>, String)> = entry
            .get_array("shown")
            .map(|a| {
                a.iter()
                    .filter_map(|p| {
                        let p = p.as_array()?;
                        match (p.first()?, p.get(1)?) {
                            (Bson::Binary(k), Bson::String(t)) => {
                                Some((k.bytes.clone(), t.clone()))
                            }
                            _ => None,
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        let value_of = |k: &[u8], c: &secantus_pgcatalog::Column| {
            shown
                .iter()
                .find(|(s, _)| s.as_slice() == k)
                .map(|(_, t)| Bson::String(t.clone()))
                .or_else(|| value_of(k, c))
        };
        let mut d = Document::new();
        d.insert(f("starelid"), Bson::Int64(rel));
        d.insert(f("staattnum"), Bson::Int32(i32::from(attnum)));
        d.insert(f("stainherit"), false);
        d.insert(
            f("stanullfrac"),
            Bson::Double(entry.get_f64("null_frac").unwrap_or(0.0)),
        );
        d.insert(
            f("stawidth"),
            Bson::Int32(entry.get_i32("width").unwrap_or(0)),
        );
        d.insert(
            f("stadistinct"),
            Bson::Double(entry.get_f64("distinct").unwrap_or(0.0)),
        );
        // (kind, operator, numbers, values), in compute_scalar_stats'
        // order.
        let mut slots: Vec<(i32, i64, Bson, Bson)> = Vec::new();
        if let Some(s) = Self::stored_slots(entry) {
            if !s.mcv.is_empty() {
                let values: Vec<Bson> = s
                    .mcv
                    .iter()
                    .map(|(k, _)| value_of(k, c))
                    .collect::<Option<_>>()?;
                slots.push((
                    MCV,
                    eq,
                    Bson::Array(
                        s.mcv
                            .iter()
                            .map(|(_, freq)| Bson::Double(f64::from(*freq)))
                            .collect(),
                    ),
                    Bson::Array(values),
                ));
            }
            if s.histogram.len() >= 2 {
                let values: Vec<Bson> = s
                    .histogram
                    .iter()
                    .map(|k| value_of(k, c))
                    .collect::<Option<_>>()?;
                slots.push((HISTOGRAM, lt, Bson::Null, Bson::Array(values)));
            }
            if let Some(corr) = s.correlation {
                slots.push((
                    CORRELATION,
                    lt,
                    Bson::Array(vec![Bson::Double(f64::from(corr))]),
                    Bson::Null,
                ));
            }
        }
        // `compute_array_stats`' slots, under the element's `=`.
        if let (Some(e), Some((elem_eq, _, _))) = (
            element_column(c),
            array_element(&c.pg_type).and_then(operators),
        ) {
            let nums =
                |name: &str| -> Option<Vec<Bson>> { Some(entry.get_array(name).ok()?.to_vec()) };
            if let (Ok(mcelem), Some(tail)) = (entry.get_array("mcelem"), nums("mcelem_tail")) {
                if !mcelem.is_empty() {
                    let mut values = Vec::new();
                    let mut numbers = Vec::new();
                    for m in mcelem {
                        let pair = m.as_array()?;
                        let Some(Bson::Binary(k)) = pair.first() else {
                            return None;
                        };
                        values.push(value_of(&k.bytes, &e)?);
                        numbers.push(pair.get(1)?.clone());
                    }
                    numbers.extend(tail);
                    slots.push((MCELEM, elem_eq, Bson::Array(numbers), Bson::Array(values)));
                }
            }
            if let Some(hist) = nums("dechist") {
                slots.push((DECHIST, elem_eq, Bson::Array(hist), Bson::Null));
            }
        }
        for n in 1..=5usize {
            let slot = slots.get(n - 1);
            d.insert(
                f(&format!("stakind{n}")),
                Bson::Int32(slot.map_or(0, |s| s.0)),
            );
            d.insert(
                f(&format!("staop{n}")),
                Bson::Int64(slot.map_or(0, |s| s.1)),
            );
            d.insert(
                f(&format!("stacoll{n}")),
                Bson::Int64(if slot.is_some() { coll } else { 0 }),
            );
            d.insert(
                f(&format!("stanumbers{n}")),
                slot.map_or(Bson::Null, |s| s.2.clone()),
            );
            d.insert(
                f(&format!("stavalues{n}")),
                slot.map_or(Bson::Null, |s| s.3.clone()),
            );
        }
        Some(d)
    }

    /// The `pg_statistic` row of column `attnum` of relation `rel`, as
    /// `examine_variable` finds it, keyed by column name: a built-in
    /// catalog's (a database-wide ANALYZE's, else `initdb`'s), or a
    /// table's own ANALYZE's. `None` when the column has none.
    pub(crate) fn column_statistic(&self, rel: i64, attnum: i64) -> Option<Document> {
        let def = Self::virtual_table("pg_statistic")?;
        let named = |d: Document| -> Document {
            def.columns
                .iter()
                .filter_map(|c| Some((c.name.clone(), d.get(def.field_of(&c.name)?)?.clone())))
                .collect()
        };
        let att = i16::try_from(attnum).ok()?;
        let measured = self
            .relstats(CATALOG_STATISTICS)
            .and_then(|d| d.get_document("catalogs").ok().cloned())
            .unwrap_or_default();
        if let Ok(entry) = measured.get_document(format!("{rel}:{attnum}")) {
            if let (Ok(name), Ok(ty)) = (entry.get_str("name"), entry.get_str("type")) {
                let c = secantus_pgcatalog::Column::new(name, ty, false);
                if let Some(d) = Self::statistic_row(&def, rel, att, &c, entry) {
                    return Some(named(d));
                }
            }
        }
        if let Some(row) = builtin_stats(rel)
            .find(|r| r.get(1).map(|(_, v)| v) == Some(&Bson::Int32(i32::from(att))))
        {
            return Some(row.iter().cloned().collect());
        }
        let defs = self.shared_table_defs().ok()?;
        let t = defs
            .iter()
            .find(|t| self.relation_oid(&t.name) == Some(rel))?;
        let doc = self.relstats(&t.name)?;
        let columns = doc.get_document("columns").ok()?;
        let (_, c) = t
            .columns
            .iter()
            .enumerate()
            .find(|(i, _)| t.attnum(*i) == att)?;
        let entry = columns.get_document(c.field()).ok()?;
        Self::statistic_row(&def, rel, att, c, entry).map(named)
    }

    pub(crate) fn pg_statistic_rows(&self, def: &TableDef) -> Vec<Document> {
        let f = |n: &str| def.field_of(n).expect("column");
        // A database-wide ANALYZE's measure of the catalogs replaces
        // `initdb`'s rows it re-measured (RP-313).
        let measured = self
            .relstats(CATALOG_STATISTICS)
            .and_then(|d| d.get_document("catalogs").ok().cloned())
            .unwrap_or_default();
        let catalog = |rel: i64, attnum: i32| -> Option<Document> {
            let entry = measured.get_document(format!("{rel}:{attnum}")).ok()?;
            let ty = entry.get_str("type").ok()?;
            let c = secantus_pgcatalog::Column::new(entry.get_str("name").ok()?, ty, false);
            Self::statistic_row(def, rel, attnum as i16, &c, entry)
        };
        let mut out: Vec<Document> = builtin_rows()
            .iter()
            .map(|row| {
                let rel = match &row[0].1 {
                    Bson::Int64(n) => *n,
                    _ => 0,
                };
                let attnum = match &row[1].1 {
                    Bson::Int32(n) => *n,
                    _ => 0,
                };
                catalog(rel, attnum)
                    .unwrap_or_else(|| row.iter().map(|(k, v)| (f(k), v.clone())).collect())
            })
            .collect();
        for t in self.shared_table_defs().unwrap_or_default().iter() {
            let Some(rel) = self.relation_oid(&t.name) else {
                continue;
            };
            let Some(doc) = self.relstats(&t.name) else {
                continue;
            };
            if let Ok(columns) = doc.get_document("columns") {
                for (i, c) in t.columns.iter().enumerate() {
                    let Ok(entry) = columns.get_document(c.field()) else {
                        continue;
                    };
                    if let Some(d) = Self::statistic_row(def, rel, t.attnum(i), c, entry) {
                        out.push(d);
                    }
                }
            }
            // Its indexes' expressions' rows, under each index
            // (`compute_index_stats`).
            for (index, attnum, c, entry) in self.index_expression_statistics(t, &doc) {
                if let Some(d) = Self::statistic_row(def, index, attnum, &c, &entry) {
                    out.push(d);
                }
            }
        }
        out
    }

    /// The statistics ANALYZE kept of `table`'s index expressions (its
    /// relstats row `doc`), of the indexes that still exist as measured:
    /// `(index oid, attnum, column, entry)`.
    pub(crate) fn index_expression_statistics(
        &self,
        table: &TableDef,
        doc: &Document,
    ) -> Vec<(i64, i16, secantus_pgcatalog::Column, Document)> {
        let Ok(stored) = doc.get_document("expressions") else {
            return Vec::new();
        };
        if stored.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        for ix in self.index_expression_columns(table) {
            let Ok(kept) = stored.get_document(&ix.name) else {
                continue;
            };
            if kept.get_i64("oid") != Ok(ix.oid) {
                continue;
            }
            let Ok(columns) = kept.get_document("columns") else {
                continue;
            };
            for col in &ix.columns {
                let Ok(entry) = columns.get_document(col.attnum.to_string()) else {
                    continue;
                };
                if entry.get_str("name") != Ok(col.attname.as_str())
                    || entry.get_str("type") != Ok(col.pg_type.as_str())
                {
                    continue;
                }
                let Ok(attnum) = i16::try_from(col.attnum) else {
                    continue;
                };
                let c = secantus_pgcatalog::Column::new(&col.attname, &col.pg_type, false);
                out.push((ix.oid, attnum, c, entry.clone()));
            }
        }
        out
    }
}

#[cfg(test)]
mod array_tests {
    use super::*;

    fn key(items: &[Option<&str>]) -> Vec<u8> {
        array_key(
            &items
                .iter()
                .map(|i| i.map(|s| s.as_bytes().to_vec()))
                .collect::<Vec<_>>(),
        )
    }

    /// `array_cmp`: element by element, a prefix first, NULL after values.
    /// Each list ascends under its type's B-tree comparison (PostgreSQL
    /// 15.20's `ORDER BY`), and so must its keys.
    #[test]
    fn element_keys_order_as_their_types_do() {
        let cases: &[(&str, &[&str])] = &[
            ("bit", &["0", "00", "01", "010", "1", "11"]),
            ("money", &["-$2.00", "-$1.50", "$0.00", "$9.00", "$10.00"]),
            (
                "inet",
                &[
                    "9.0.0.1",
                    "10.0.0.0/8",
                    "10.0.0.5/8",
                    "10.0.0.0/16",
                    "10.0.0.1",
                    "::1",
                ],
            ),
            (
                "date",
                &[
                    "-infinity",
                    "0044-03-15 BC",
                    "1999-12-31",
                    "2000-01-02",
                    "infinity",
                ],
            ),
            (
                "timestamp",
                &[
                    "-infinity",
                    "0044-03-15 00:00:00 BC",
                    "1999-12-31 23:59:59.5",
                    "2000-01-01 00:00:00",
                    "infinity",
                ],
            ),
            ("time", &["00:00:00", "09:00:00.25001", "09:00:00.5"]),
            (
                "timetz",
                &["01:00:00+02", "00:00:00+00", "12:00:00+01", "12:00:00+00"],
            ),
            (
                "numeric",
                &[
                    "-Infinity",
                    "-100.5",
                    "-100",
                    "-0.01",
                    "0",
                    "0.001",
                    "9.9",
                    "10",
                    "1000",
                    "Infinity",
                    "NaN",
                ],
            ),
        ];
        let key = |ty: &str, t: &str| {
            let tz = secantus_pgplan::TimeZoneSetting::default();
            let v = secantus_pgplan::cast_text_to(t, ty, &tz).expect("a value");
            element_key(ty, &v).unwrap_or_else(|| panic!("{ty} {t}: {v:?}"))
        };
        for (ty, values) in cases {
            let keys: Vec<Vec<u8>> = values.iter().map(|t| key(ty, t)).collect();
            for (i, w) in keys.windows(2).enumerate() {
                assert!(w[0] < w[1], "{ty}: {} < {}", values[i], values[i + 1]);
            }
        }
        // Equal values that are written differently.
        assert_eq!(key("numeric", "1.50"), key("numeric", "1.5"));
        assert_eq!(key("interval", "1 mon"), key("interval", "30 days"));
        assert!(key("interval", "-1 day") < key("interval", "1 hour"));
        assert!(key("interval", "1 hour") < key("interval", "1 day"));
        assert_ne!(key("timetz", "12:00:00+00"), key("timetz", "13:00:00+01"));
    }

    /// `array_typanalyze` needs the element's hash function.
    #[test]
    fn an_element_type_with_no_hash_has_no_element_statistics() {
        for ty in ["bit", "varbit", "money", "json"] {
            assert!(!element_analyzed(ty), "{ty}");
        }
        for ty in ["int4", "text", "numeric", "uuid", "timetz", "cidr"] {
            assert!(element_analyzed(ty), "{ty}");
        }
    }

    #[test]
    fn array_keys_order_as_array_cmp() {
        let ordered = [
            key(&[]),
            key(&[Some("a")]),
            key(&[Some("a"), Some("")]),
            key(&[Some("a"), Some("b")]),
            key(&[Some("a"), None]),
            key(&[Some("a\0")]),
            key(&[Some("b")]),
            key(&[None]),
        ];
        for pair in ordered.windows(2) {
            assert!(pair[0] < pair[1], "{pair:?}");
        }
        for k in &ordered {
            assert_eq!(array_key(&array_key_elements(k).unwrap()), *k);
        }
    }

    /// An `int2vector`'s key orders as `array_cmp` (a prefix first) and
    /// prints as `int2vectorout`'s text (RP-313).
    #[test]
    fn int2vector_keys() {
        let key = |ns: &[i64]| {
            array_key(
                &ns.iter()
                    .map(|n| Some(secantus_pgplan::colstats::int_key(*n)))
                    .collect::<Vec<_>>(),
            )
        };
        assert!(key(&[3]) < key(&[3, 4]));
        assert!(key(&[1, 3]) < key(&[2]));
        assert!(key(&[0]) < key(&[1, 2]));
        let c = secantus_pgcatalog::Column::new("indkey", "int2vector", false);
        assert_eq!(
            value_of(&key(&[2, 3, 4]), &c),
            Some(Bson::String("2 3 4".into()))
        );
        assert_eq!(operators("int2vector"), Some((1070, 1072, 0)));
    }

    /// An `oidvector`'s key orders as `btoidvectorcmp` (length first, then
    /// each oid unsigned) and prints as `oidvectorout`'s text (RP-313).
    #[test]
    fn oidvector_keys() {
        let key = |ns: &[u32]| {
            let mut k = (ns.len() as u32).to_be_bytes().to_vec();
            ns.iter().for_each(|n| k.extend(n.to_be_bytes()));
            k
        };
        assert!(key(&[]) < key(&[5000]));
        assert!(key(&[5000]) < key(&[17, 23]));
        assert!(key(&[25, 16]) < key(&[25, 26]));
        assert!(key(&[3_000_000_000]) > key(&[26]));
        let c = secantus_pgcatalog::Column::new("proargtypes", "oidvector", false);
        assert_eq!(
            value_of(&key(&[23, 25, 26]), &c),
            Some(Bson::String("23 25 26".into()))
        );
        assert_eq!(value_of(&key(&[]), &c), Some(Bson::String(String::new())));
        assert_eq!(operators("oidvector"), Some((649, 645, 0)));
    }

    /// `construct_md_array` pads after each element; a NULL adds a bitmap.
    #[test]
    fn array_datum_sizes() {
        assert_eq!(array_datum_size("text", &[]), 16);
        assert_eq!(array_datum_size("text", &[Some(4 + 13)]), 44);
        assert_eq!(array_datum_size("text", &[Some(5), None]), 40);
        assert_eq!(array_datum_size("int4", &[Some(4), Some(4)]), 32);
    }

    /// `compute_array_stats`: each element once per array, DECHIST over
    /// the distinct counts and their average.
    #[test]
    fn array_element_slots() {
        let arrays = vec![
            vec![
                Some(b"x".to_vec()),
                Some(b"y".to_vec()),
                Some(b"x".to_vec()),
            ],
            vec![Some(b"x".to_vec()), None],
            vec![],
            vec![Some(b"f".to_vec())],
        ];
        let (mcelem, tail, hist) = array_element_stats(&arrays, 100, &|_| None).unwrap();
        assert_eq!(
            mcelem,
            vec![
                (b"f".to_vec(), 0.25),
                (b"x".to_vec(), 0.5),
                (b"y".to_vec(), 0.25)
            ]
        );
        assert_eq!(tail, vec![0.25, 0.5, 0.25]);
        assert_eq!(hist.len(), 101);
        assert_eq!((hist[0], hist[99], hist[100]), (0.0, 2.0, 1.0));
    }
}
