//! Where a forward scan of `local.oplog.rs` starts and stops.
//!
//! An oplog entry's RecordId is its `ts`, so a `ts` comparison bounds a scan
//! of it (mongod's `extractTsRange` and `keyForOptime`; measured 8.2.11,
//! 2026-12-01, RM-1048). The bounds only narrow what is read: the whole
//! filter still runs on every entry, so `$gt` starts AT its value.

use bson::{Bson, Document, Timestamp};

/// The RecordId of the entry at `ts`. `None` where mongod has none: its
/// seconds and its increment each have to fit a signed 32-bit integer.
pub fn record_id(ts: Timestamp) -> Option<i64> {
    (ts.time <= i32::MAX as u32 && ts.increment <= i32::MAX as u32)
        .then(|| (i64::from(ts.time) << 32) | i64::from(ts.increment))
}

/// The lowest and highest RecordId `filter` lets a forward scan read, both
/// included: the tightest of the `$gt` / `$gte` / `$eq` and of the `$lt` /
/// `$lte` / `$eq` comparisons of `ts` to a timestamp, at the top of the
/// filter or in its `$and`s. Nothing else bounds the scan: not an `$or`, a
/// `$not`, an `$in` or an `$expr`. An end whose tightest timestamp is no
/// RecordId is left open.
pub fn ts_bounds(filter: &Document) -> (Option<i64>, Option<i64>) {
    let (mut min, mut max) = (None, None);
    collect(filter, &mut min, &mut max);
    (min.and_then(record_id), max.and_then(record_id))
}

fn collect(filter: &Document, min: &mut Option<Timestamp>, max: &mut Option<Timestamp>) {
    let at_least = |end: &mut Option<Timestamp>, ts: Timestamp| {
        *end = Some(end.map_or(ts, |have| have.max(ts)));
    };
    let at_most = |end: &mut Option<Timestamp>, ts: Timestamp| {
        *end = Some(end.map_or(ts, |have| have.min(ts)));
    };
    for (key, value) in filter {
        match (key.as_str(), value) {
            ("$and", Bson::Array(parts)) => {
                for part in parts.iter().filter_map(Bson::as_document) {
                    collect(part, min, max);
                }
            }
            ("ts", Bson::Timestamp(ts)) => {
                at_least(min, *ts);
                at_most(max, *ts);
            }
            ("ts", Bson::Document(pred)) => {
                for (op, operand) in pred {
                    let Bson::Timestamp(ts) = operand else {
                        continue;
                    };
                    if matches!(op.as_str(), "$gt" | "$gte" | "$eq") {
                        at_least(min, *ts);
                    }
                    if matches!(op.as_str(), "$lt" | "$lte" | "$eq") {
                        at_most(max, *ts);
                    }
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::doc;

    fn ts(time: u32, increment: u32) -> Timestamp {
        Timestamp { time, increment }
    }

    fn id(time: i64, increment: i64) -> Option<i64> {
        Some((time << 32) | increment)
    }

    #[test]
    fn comparisons_bound_the_scan_at_their_value() {
        let t = ts(7, 3);
        for (op, want) in [
            ("$gt", (id(7, 3), None)),
            ("$gte", (id(7, 3), None)),
            ("$lt", (None, id(7, 3))),
            ("$lte", (None, id(7, 3))),
            ("$eq", (id(7, 3), id(7, 3))),
        ] {
            assert_eq!(ts_bounds(&doc! { "ts": { op: t } }), want, "{op}");
        }
        assert_eq!(ts_bounds(&doc! { "ts": t }), (id(7, 3), id(7, 3)));
        assert_eq!(ts_bounds(&doc! { "ts": { "$gte": ts(0, 0) } }).0, Some(0));
    }

    #[test]
    fn the_tightest_comparison_wins_and_ands_nest() {
        let f = doc! { "ns": "a.b", "$and": [
            { "ts": { "$gte": ts(3, 1), "$lt": ts(9, 1) } },
            { "$and": [ { "ts": { "$gt": ts(5, 1) } }, { "ts": { "$lte": ts(8, 1) } } ] },
        ] };
        assert_eq!(ts_bounds(&f), (id(5, 1), id(8, 1)));
    }

    #[test]
    fn nothing_else_bounds_it() {
        let t = ts(7, 3);
        for f in [
            doc! {},
            doc! { "ns": "a.b" },
            doc! { "ts.a": { "$gte": t } },
            doc! { "ts": { "$gte": 5 } },
            doc! { "ts": { "$in": [t, t] } },
            doc! { "ts": { "$ne": t } },
            doc! { "ts": { "$not": { "$lt": t } } },
            doc! { "$or": [ { "ts": { "$gte": t } }, { "ts": t } ] },
            doc! { "$nor": [ { "ts": { "$gte": t } } ] },
            doc! { "$expr": { "$gte": ["$ts", t] } },
        ] {
            assert_eq!(ts_bounds(&f), (None, None), "{f}");
        }
    }

    #[test]
    fn a_timestamp_with_no_record_id_leaves_its_end_open() {
        let big = i32::MAX as u32 + 1;
        assert_eq!(record_id(ts(big, 1)), None);
        assert_eq!(record_id(ts(1, big)), None);
        assert_eq!(
            record_id(ts(big - 1, big - 1)),
            Some(i64::MAX >> 32 << 32 | 0x7fff_ffff)
        );
        assert_eq!(
            ts_bounds(&doc! { "ts": { "$gte": ts(3, 1), "$lte": ts(big, 1) } }),
            (id(3, 1), None)
        );
    }
}
