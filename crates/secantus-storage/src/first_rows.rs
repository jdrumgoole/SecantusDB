//! The first rows of a collection in the order of an indexed field, read off
//! the index: what `ORDER BY created_at DESC LIMIT 20` or `max(id)` needs.
//! Sorting the collection for them read every document -- 190 ms for five of
//! 60,000 -- where the index holds them in order.
//!
//! The PostgreSQL server's: SQL's NULL sorts above every value where BSON's
//! sorts below, and an SQL column holds one type, so the caller says which
//! class of value the field holds and anything else in the index sends the
//! read back to a sort.

use bson::Bson;
use secantus_core::vars::Vars;

use super::*;

/// The class of value an SQL column's index holds besides NULL. An index
/// whose lowest or highest value is of another (`infinity` in a `timestamp`
/// column is a string, a `NaN` or a wide `numeric` is no plain number) does
/// not have SQL's order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyClass {
    Number,
    Text,
    Instant,
}

impl KeyClass {
    fn holds(self, v: &Bson) -> bool {
        match (self, v) {
            (Self::Number, Bson::Int32(_) | Bson::Int64(_)) => true,
            (Self::Number, Bson::Double(f)) => !f.is_nan(),
            (Self::Number, Bson::Decimal128(d)) => !d.to_string().contains("NaN"),
            (Self::Text, Bson::String(_)) => true,
            (Self::Instant, Bson::DateTime(_)) => true,
            _ => false,
        }
    }
}

/// Where NULLs go among the rows asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NullKeys {
    /// The field is never NULL, or a NULL one is not wanted.
    None,
    /// Before every value.
    First,
    /// After every value.
    Last,
}

/// What [`Storage::first_by_index`] is asked.
#[derive(Clone, Copy, Debug)]
pub struct FirstRows<'a> {
    pub field: &'a str,
    pub class: KeyClass,
    pub descending: bool,
    pub nulls: NullKeys,
    /// This many rows.
    pub want: usize,
    /// And every row that ties with the last of them, for a caller that has
    /// more to order them by.
    pub ties: bool,
    /// Each row returned matches it.
    pub filter: &'a Document,
    /// Give up past this many entries.
    pub budget: usize,
}

/// What [`Storage::rows_by_index`] found.
pub enum IndexRows {
    /// No index answers the filter.
    NoIndex,
    /// More rows than were asked for.
    TooMany,
    Rows(Vec<Vec<u8>>),
}

impl Storage {
    /// `coll`'s documents matching `filter`, found through an index and in
    /// RecordId order, read on the current session (inside
    /// `with_user_transaction`, that transaction's).
    pub fn rows_by_index(
        &self,
        db: &str,
        coll: &str,
        filter: &Document,
        most: usize,
    ) -> Result<IndexRows> {
        if filter.is_empty() || overlay_for(db, coll).is_some() || self.is_oplog_rs(db, coll) {
            return Ok(IndexRows::NoIndex);
        }
        let in_sets = secantus_core::query::InSets::prepare(filter);
        let _in_sets = secantus_core::query::InSetsGuard::install(&in_sets);
        let session = self.op_session()?;
        let mut ids = match self.try_index_id_keys(&session, db, coll, filter)? {
            Some(ids) => ids,
            None => match self.try_or_index_id_keys(&session, db, coll, filter)? {
                Some(ids) => ids,
                None => return Ok(IndexRows::NoIndex),
            },
        };
        ids.sort_unstable();
        ids.dedup();
        let cur = match open_doc_cursor(&session, db, coll, None) {
            Ok(c) => c,
            Err(e) if e.is_missing_table() => return Ok(IndexRows::Rows(Vec::new())),
            Err(e) => return Err(e.into()),
        };
        let vars = Vars::new();
        let mut rows = Vec::new();
        for id in ids {
            cur.reset()?;
            cur.set_key_ssq(db, coll, &id);
            match cur.search() {
                Ok(()) => {}
                Err(e) if e.is_not_found() => continue,
                Err(e) => return Err(e.into()),
            }
            let value = cur.get_value_u()?;
            let blob = value.as_slice();
            let raw =
                bson::RawDocument::from_bytes(blob).map_err(|_| StorageError::QueryUnsupported)?;
            if secantus_core::query::matches_raw(raw, filter, &vars, None).map_err(query_fault)? {
                if rows.len() == most {
                    return Ok(IndexRows::TooMany);
                }
                rows.push(blob.to_vec());
            }
        }
        Ok(IndexRows::Rows(rows))
    }

    /// The first rows of `coll` in the order of a field, read through an
    /// index that field leads, or follows columns the filter holds to one
    /// value (`user_id = 7 order by created_at`, on both); in the index's
    /// order, and that index's name. Fewer than `want` only when no more match. `None` when no index
    /// gives that order, or the budget ran out: the caller sorts.
    pub fn first_by_index(
        &self,
        db: &str,
        coll: &str,
        ask: FirstRows<'_>,
    ) -> Result<Option<(String, Vec<Vec<u8>>)>> {
        if self.is_oplog_rs(db, coll) || overlay_for(db, coll).is_some() {
            return Ok(None);
        }
        let session = self.op_session()?;
        if self.is_timeseries(&session, db, coll)? || is_clustered(&session, db, coll)? {
            return Ok(None);
        }
        let Some(index) = self.ordering_index(&session, db, coll, &ask)? else {
            return Ok(None);
        };
        match self.walk_first(&session, db, coll, &index, &ask) {
            // The index or the collection was dropped since it was listed.
            Err(StorageError::Wt(e)) if e.code == SNAPSHOT_UNAVAILABLE || e.is_missing_table() => {
                Ok(None)
            }
            out => Ok(out?.map(|rows| (index.name, rows))),
        }
    }

    /// An index whose entries of one stretch are in the order of `ask.field`
    /// and hold every row asked for; the one with the longest prefix.
    fn ordering_index(
        &self,
        session: &Session,
        db: &str,
        coll: &str,
        ask: &FirstRows<'_>,
    ) -> Result<Option<OrderingIndex>> {
        let value = |field: &str| {
            scan_bounds::for_filter(ask.filter, field, false)
                .as_ref()
                .and_then(scan_bounds::Bounds::one_value)
                .filter(|v| !matches!(v, Bson::Null))
                .cloned()
        };
        // `_id` itself; or a member of a composite key, by which its documents
        // are ordered (`composite_id_keys`).
        if ask.field == "_id" {
            return Ok(Some(OrderingIndex::on_id()));
        }
        if let Some(member) = ask.field.strip_prefix("_id.") {
            let mut index = OrderingIndex::on_id();
            for name in self.id_members(session, db, coll)? {
                if name == member {
                    index.member = Some(name);
                    return Ok(Some(index));
                }
                let Some(v) = value(&format!("_id.{name}")) else {
                    break;
                };
                index.names.push(name);
                index.prefix.push(v);
            }
            return Ok(None);
        }
        let mut best: Option<OrderingIndex> = None;
        for desc in self.planner_descs(session, db, coll)? {
            if desc.sparse
                || !desc
                    .key_spec
                    .values()
                    .all(|d| matches!(direction_of(d), Some(1 | -1)))
            {
                continue;
            }
            let mut index = OrderingIndex {
                name: desc.name.clone(),
                ..OrderingIndex::on_id()
            };
            let mut found = false;
            let mut held: Vec<&str> = Vec::new();
            for (field, dir) in &desc.key_spec {
                if field == ask.field {
                    index.dir = direction_of(dir).unwrap_or(1);
                    found = true;
                    if ask.nulls == NullKeys::None {
                        held.push(field);
                    }
                    break;
                }
                let Some(v) = value(field) else {
                    break;
                };
                held.push(field);
                index.prefix.push(v);
            }
            if !found
                || best
                    .as_ref()
                    .is_some_and(|b| b.prefix.len() >= index.prefix.len())
                || !desc.partial.as_ref().is_none_or(|p| {
                    only_leaves_out_nulls_of(p, &held) || query_implies_partial(ask.filter, p)
                })
                || self.flagged_multikey(session, db, coll, &desc.name)?
            {
                continue;
            }
            best = Some(index);
        }
        Ok(best)
    }

    fn walk_first(
        &self,
        session: &Session,
        db: &str,
        coll: &str,
        index: &OrderingIndex,
        ask: &FirstRows<'_>,
    ) -> Result<Option<Vec<Vec<u8>>>> {
        let cur = open_index_cursor(session, db, coll, &index.name, None)?;
        let is_id = index.name == ID_INDEX_NAME;
        let shape = if is_id {
            self.id_shape(session, db, coll)?
        } else {
            self.index_shape(session, db, coll, &index.name)?
        };
        // What the entries under the prefix start with, and those whose next
        // value is `v`.
        let under = |next: Option<&Bson>| -> Result<Vec<u8>> {
            if let Some(member) = &index.member {
                let mut d: Document = index
                    .names
                    .iter()
                    .cloned()
                    .zip(index.prefix.iter().cloned())
                    .collect();
                if let Some(v) = next {
                    d.insert(member.clone(), v.clone());
                }
                let mut key = shape.prefix(&[Bson::Document(d)])?;
                // The document's end, which a longer one has later.
                key.pop();
                return Ok(key);
            }
            let mut key = shape.prefix(&index.prefix)?;
            if let Some(v) = next {
                key.extend(shape.field_bytes(index.prefix.len(), v)?);
            }
            Ok(key)
        };
        let past = |mut key: Vec<u8>| {
            key.push(0xFF);
            key
        };
        // The entry under the cursor: its value of the field, when it is of
        // the shape asked for, and its row.
        let entry = || -> Result<(Option<Bson>, RecordId)> {
            let (key, value) = (cur.get_key_u()?, cur.get_value_u()?);
            if !is_id {
                let (values, rid) = shape.decode(&key, &value)?;
                return Ok((values.into_iter().nth(index.prefix.len()), rid));
            }
            let (id, rid) = shape.decode_id(&key, &value)?;
            let v = match (&index.member, id) {
                (None, id) => Some(id),
                (Some(m), Bson::Document(d)) => d
                    .into_iter()
                    .nth(index.names.len())
                    .filter(|(k, _)| k == m)
                    .map(|(_, v)| v),
                _ => None,
            };
            Ok((v, RecordId::Long(rid)))
        };
        // The first entry from `lo` up to but not at `hi`, or the last.
        let start = |lo: &[u8], hi: &[u8], forward: bool| -> Result<bool> {
            cur.reset()?;
            Ok(if forward {
                seek_ge(&cur, lo)? && cur.with_key_u(|k| k < hi)?
            } else {
                Self::seek_le(&cur, hi)? && cur.with_key_u(|k| k >= lo)?
            })
        };
        // The stretches of the NULLs and of the values. A primary key has no
        // NULL.
        let all = (under(None)?, past(under(None)?));
        let null = under(Some(&Bson::Null))?;
        let (nulls, mut values) = match (is_id, index.dir) {
            (true, _) => (None, all),
            (_, -1) => (Some((null.clone(), all.1)), (all.0, null)),
            _ => (
                Some((null.clone(), past(null.clone()))),
                (past(null), all.1),
            ),
        };
        // The lowest value and the highest: SQL's order is the index's only
        // where every value is of the class.
        for forward in [true, false] {
            if start(&values.0, &values.1, forward)?
                && !entry()?.0.is_some_and(|v| ask.class.holds(&v))
            {
                return Ok(None);
            }
        }
        // The part of it the filter leaves.
        let bounds = scan_bounds::for_filter(ask.filter, ask.field, index.dir == -1);
        if let Some(b) = &bounds {
            let (low, high) = b.ends(|v| ask.class.holds(v));
            let (from, to) = if index.dir == -1 {
                (high, low)
            } else {
                (low, high)
            };
            if let Some(v) = from {
                values.0 = values.0.max(under(Some(v))?);
            }
            if let Some(v) = to {
                values.1 = values.1.min(past(under(Some(v))?));
            }
        }
        let nulls = nulls.filter(|_| {
            ask.nulls != NullKeys::None && bounds.as_ref().is_none_or(|b| b.holds_null())
        });
        let stretches = if ask.nulls == NullKeys::First {
            [nulls, Some(values)]
        } else {
            [Some(values), nulls]
        };
        let forward = ask.descending == (index.dir == -1);
        let docs = open_doc_cursor(session, db, coll, None)?;
        let vars = Vars::new();
        let in_sets = secantus_core::query::InSets::prepare(ask.filter);
        let _in_sets = secantus_core::query::InSetsGuard::install(&in_sets);
        let mut out = Vec::new();
        let mut last: Option<Bson> = None;
        let mut read = 0usize;
        for (lo, hi) in stretches.into_iter().flatten() {
            let mut more = start(&lo, &hi, forward)?;
            while more {
                if deadline::check().is_err() {
                    return Err(StorageError::MaxTimeExpired);
                }
                let (Some(v), rid) = entry()? else {
                    return Ok(None);
                };
                if !matches!(v, Bson::Null) && !ask.class.holds(&v) {
                    return Ok(None);
                }
                if out.len() >= ask.want && !(ask.ties && last.as_ref() == Some(&v)) {
                    return Ok(Some(out));
                }
                read += 1;
                if read > ask.budget {
                    return Ok(None);
                }
                docs.reset()?;
                docs.set_key_ssq(db, coll, &rid);
                match docs.search() {
                    Ok(()) => {
                        let value = docs.get_value_u()?;
                        let blob = value.as_slice();
                        let raw = bson::RawDocument::from_bytes(blob)
                            .map_err(|_| StorageError::QueryUnsupported)?;
                        if ask.filter.is_empty()
                            || secantus_core::query::matches_raw(raw, ask.filter, &vars, None)
                                .map_err(query_fault)?
                        {
                            out.push(blob.to_vec());
                            last = Some(v);
                        }
                    }
                    Err(e) if e.is_not_found() => {}
                    Err(e) => return Err(e.into()),
                }
                more = if forward {
                    cur.next()? && cur.with_key_u(|k| k < hi.as_slice())?
                } else {
                    cur.prev()? && cur.with_key_u(|k| k >= lo.as_slice())?
                };
            }
        }
        Ok(Some(out))
    }
}

/// The index [`Storage::first_by_index`] reads.
struct OrderingIndex {
    name: String,
    /// The columns before the field, each held to one value.
    prefix: Vec<Bson>,
    /// Their names, and the field's own, in a composite `_id`.
    names: Vec<String>,
    member: Option<String>,
    dir: i32,
}

impl OrderingIndex {
    fn on_id() -> Self {
        OrderingIndex {
            name: ID_INDEX_NAME.to_string(),
            prefix: Vec::new(),
            names: Vec::new(),
            member: None,
            dir: 1,
        }
    }
}
