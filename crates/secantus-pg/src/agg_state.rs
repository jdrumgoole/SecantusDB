//! Aggregates computed a row at a time, and the HashAggregate over them
//! (RP-1227).
//!
//! PostgreSQL's executor never holds an aggregate's input: each group keeps
//! a TRANSITION STATE per aggregate, each input row advances it
//! (`advance_aggregates`), and the final function reads the answer off it
//! (`nodeAgg.c`). Here `count`, `min` / `max`, `bool_and` / `bool_or` and a
//! numeric `sum` / `avg` have such a state ([`TransState`]); any other
//! aggregate (and one with DISTINCT or an ORDER BY of its own) is still
//! computed from its group's rows by `compute_aggregate`. Either way a
//! FILTER is tested first, and an aggregate's arguments are evaluated only
//! for a row it keeps ([`AggInput`], as `ExecBuildAggTrans` orders them).
//!
//! A state answers exactly what `compute_aggregate` answers over the same
//! rows in the same order. A `sum` there picks its arithmetic from the
//! VALUES (all integers, a numeric among them, a float among them), not from
//! the planned type, so [`SumState`] keeps each kind's total beside the
//! others and picks when it is read: that is what lets it take an
//! expression, whose chunks' partial sums could each be of another kind.
//! A float total is the one-pass addition, in row order.
//!
//! [`PgHandler::hash_aggregate`] is `agg_fill_hash_table`: a hash table of
//! groups, each its key and its states. Past the memory bound it enters
//! spill mode (`hash_agg_enter_spill_mode`): a row of a group already in the
//! table still advances it, and a row of a new group is written to one of
//! the spill's partitions by its key's hash. Each partition is then read
//! back as a batch of its own (`agg_refill_hash_table`, the last one made
//! first), which may spill again on other bits of the hash. A pass always
//! admits its first group, so every pass makes progress.

use super::*;
use distinct_set::{IdentHash, IdentIndex};
use secantus_pgplan::numeric::NumericSum;

/// How many partitions a spill writes. `hash_choose_num_partitions` sizes
/// them from the planner's estimate of the groups, which a join's
/// aggregate has none of here; this is a power of two between its bounds
/// (4 and 1024), low enough that a spill which spills again stays well
/// within a process's open files.
const SPILL_PARTITIONS: usize = 8;

/// `sum` / `avg` over integers, numerics and floats.
#[derive(Default)]
pub(crate) struct SumState {
    /// The non-NULL values.
    count: i64,
    /// The integers' total: an `int8` column's sum may pass `i64`.
    ints: i128,
    /// The numerics' total, where there was one.
    numerics: NumericSum,
    any_numeric: bool,
    any_float: bool,
    /// A value that is none of the three, or a numeric that did not parse.
    other: bool,
    /// Every value added in order as `float8pl` adds, and as `float4pl`.
    float8: f64,
    float4: f32,
    /// An addition of two finite values overflowed (22003, were this total
    /// the one read).
    overflow8: bool,
    overflow4: bool,
}

impl SumState {
    fn add(&mut self, avg: bool, v: &Bson) {
        self.count += 1;
        let (as8, as4) = match v {
            Bson::Int32(n) => {
                self.ints += i128::from(*n);
                (f64::from(*n), *n as f32)
            }
            Bson::Int64(n) => {
                self.ints += i128::from(*n);
                (*n as f64, *n as f32)
            }
            Bson::Double(n) => {
                self.any_float = true;
                (*n, *n as f32)
            }
            other => {
                self.any_numeric |= secantus_pgplan::is_numeric(other);
                let text = secantus_pgplan::numeric::numeric_text(other);
                if text.as_deref().and_then(|t| self.numerics.add(t)).is_none() {
                    self.other = true;
                }
                // Beside a float, `avg` reads a numeric's value and `sum`
                // reads none, as `compute_basic_aggregate` does.
                let n = match text {
                    Some(t) if avg => t.parse::<f64>().unwrap_or(0.0),
                    _ => 0.0,
                };
                (n, 0.0)
            }
        };
        let next = self.float8 + as8;
        self.overflow8 |= next.is_infinite() && !self.float8.is_infinite() && !as8.is_infinite();
        self.float8 = next;
        let next = self.float4 + as4;
        self.overflow4 |= next.is_infinite() && !self.float4.is_infinite() && !as4.is_infinite();
        self.float4 = next;
    }

    /// The integers and numerics together, at the widest scale added.
    fn exact(&self) -> Option<Bson> {
        let mut all = self.numerics.clone();
        all.add(&self.ints.to_string())?;
        all.total()
    }

    fn float8(&self) -> PgWireResult<f64> {
        if self.overflow8 {
            return Err(overflow());
        }
        Ok(self.float8)
    }

    fn sum(&self, item: &AggItem) -> PgWireResult<Bson> {
        if self.count == 0 {
            return Ok(Bson::Null);
        }
        if self.any_numeric && !self.any_float && !self.other {
            if let Some(total) = self.exact() {
                return Ok(total);
            }
        }
        if !self.any_numeric && !self.any_float && !self.other {
            return Ok(match i64::try_from(self.ints) {
                Ok(t) => Bson::Int64(t),
                Err(_) => self.exact().unwrap_or(Bson::Null),
            });
        }
        if matches!(item.source_type.as_deref(), Some("real" | "float4")) {
            // `float4pl`: a `real` total, rounded at every step.
            if self.overflow4 {
                return Err(overflow());
            }
            return Ok(Bson::Double(f64::from(self.float4)));
        }
        Ok(Bson::Double(self.float8()?))
    }

    fn avg(&self) -> PgWireResult<Bson> {
        if self.count == 0 {
            return Ok(Bson::Null);
        }
        if self.any_float {
            return Ok(Bson::Double(self.float8()? / self.count as f64));
        }
        if self.other {
            return Ok(Bson::Null);
        }
        Ok(self
            .exact()
            .and_then(|t| secantus_pgplan::numeric::numeric_operand_text(&t))
            .and_then(|t| secantus_pgplan::numeric::decimal_arith("/", &t, &self.count.to_string()))
            .and_then(Result::ok)
            .unwrap_or(Bson::Null))
    }
}

fn overflow() -> PgWireError {
    PgHandler::err(&PlanError::NumericOutOfRange(
        "value out of range: overflow".into(),
    ))
}

/// What one aggregate keeps of the rows it has seen.
pub(crate) enum TransState {
    CountStar(i64),
    Count(i64),
    BoolAnd(Option<bool>),
    BoolOr(Option<bool>),
    /// `min` / `max`: the value held, as `*smaller` / `*larger` keep it.
    Best(Option<Bson>),
    Sum(Box<SumState>),
    Avg(Box<SumState>),
}

impl TransState {
    /// `item`'s initial state, or `None` for an aggregate without one here.
    fn new(item: &AggItem) -> Option<TransState> {
        if item.distinct || !item.order.is_empty() || item.field2.is_some() {
            return None;
        }
        if item.func == AggFunc::CountStar {
            return Some(TransState::CountStar(0));
        }
        item.field.as_ref()?;
        // An `interval` or `money` sum has other arithmetic.
        let number = matches!(
            item.source_type.as_deref(),
            Some(
                "int2"
                    | "int4"
                    | "int8"
                    | "smallint"
                    | "integer"
                    | "bigint"
                    | "numeric"
                    | "float4"
                    | "float8"
                    | "real"
                    | "double precision"
            )
        );
        Some(match item.func {
            AggFunc::Count => TransState::Count(0),
            AggFunc::BoolAnd => TransState::BoolAnd(None),
            AggFunc::BoolOr => TransState::BoolOr(None),
            AggFunc::Min | AggFunc::Max => TransState::Best(None),
            AggFunc::Sum if number => TransState::Sum(Box::default()),
            AggFunc::Avg if number => TransState::Avg(Box::default()),
            _ => return None,
        })
    }

    /// Advance over one row, whose expression slots are filled. Returns the
    /// bytes by which the state grew.
    fn advance(&mut self, item: &AggItem, row: &Document) -> PgWireResult<usize> {
        if let TransState::CountStar(n) = self {
            *n += 1;
            return Ok(0);
        }
        // Every transition function below is strict: a NULL changes nothing.
        let field = item.field.as_deref().unwrap_or_default();
        let value = match row.get(field) {
            None | Some(Bson::Null) => return Ok(0),
            Some(v) => v,
        };
        match self {
            TransState::CountStar(_) => {}
            TransState::Count(n) => *n += 1,
            TransState::BoolAnd(b) => {
                *b = Some(b.unwrap_or(true) && *value == Bson::Boolean(true));
            }
            TransState::BoolOr(b) => {
                *b = Some(b.unwrap_or(false) || *value == Bson::Boolean(true));
            }
            TransState::Sum(s) => s.add(false, value),
            TransState::Avg(s) => s.add(true, value),
            TransState::Best(best) => {
                // A timestamp is its date with its hidden sub-millisecond
                // companion, as `compute_basic_aggregate` reads it.
                let joined;
                let value = if matches!(value, Bson::DateTime(_)) && reads_companion(item) {
                    joined = secantus_pgplan::field_value(row, field);
                    &joined
                } else {
                    value
                };
                let coerced;
                let value = match item
                    .source_type
                    .as_deref()
                    .and_then(secantus_pgplan::min_max_input_type)
                {
                    Some(target) => {
                        coerced = secantus_pgplan::coerce_min_max_input(value, &target)
                            .map_err(|e| PgHandler::err(&e))?;
                        &coerced
                    }
                    None => value,
                };
                let takes = match best.as_ref() {
                    None => true,
                    Some(held) => min_max_takes(item, value, held),
                };
                if takes {
                    let before = best.as_ref().map_or(0, stream_join::value_mem_bytes);
                    let after = stream_join::value_mem_bytes(value);
                    *best = Some(value.clone());
                    return Ok(after.saturating_sub(before));
                }
            }
        }
        Ok(0)
    }

    /// The aggregate's value (its final function).
    fn value(&self, item: &AggItem) -> PgWireResult<Bson> {
        Ok(match self {
            TransState::CountStar(n) | TransState::Count(n) => Bson::Int64(*n),
            TransState::BoolAnd(b) | TransState::BoolOr(b) => b.map_or(Bson::Null, Bson::Boolean),
            TransState::Best(v) => v.clone().unwrap_or(Bson::Null),
            TransState::Sum(s) => s.sum(item)?,
            TransState::Avg(s) => s.avg()?,
        })
    }
}

/// Whether `item` reads a timestamp whose microseconds are a companion's.
fn reads_companion(item: &AggItem) -> bool {
    item.source_type
        .as_deref()
        .and_then(secantus_pgplan::pgtypes::oid_of_name)
        .is_some_and(|o| o == 1114 || o == 1184)
}

/// Every item's initial state, or `None` unless every one has one.
pub(crate) fn initial_states(items: &[AggItem]) -> Option<Vec<TransState>> {
    items.iter().map(TransState::new).collect()
}

/// A grouping's aggregates as they read their input rows: each one's FILTER
/// and then, for a row it keeps, its arguments.
pub(crate) struct AggInput<'a> {
    items: &'a [AggItem],
    /// Each FILTER's large `$in` / `$nin` lists, hashed once.
    in_sets: Vec<Option<secantus_core::query::InSets>>,
}

impl<'a> AggInput<'a> {
    pub(crate) fn new(items: &'a [AggItem]) -> Self {
        AggInput {
            items,
            in_sets: items
                .iter()
                .map(|it| {
                    it.filter
                        .as_ref()
                        .map(secantus_core::query::InSets::prepare)
                })
                .collect(),
        }
    }

    /// Whether item `i`'s FILTER keeps `row`, whose FILTER slot is filled.
    fn kept(&self, i: usize, row: &Document) -> bool {
        let (Some(filter), Some(in_sets)) = (&self.items[i].filter, &self.in_sets[i]) else {
            return true;
        };
        let empty = secantus_core::vars::Vars::new();
        let _in_sets = secantus_core::query::InSetsGuard::install(in_sets);
        secantus_core::query::matches(row, filter, &empty, None).unwrap_or(false)
    }

    /// Whether item `i`'s FILTER keeps `row`: one evaluated per row
    /// (`AggItem::filter_expr`) is evaluated here.
    pub(crate) fn filter(&self, i: usize, row: &Document) -> Result<bool, PlanError> {
        match &self.items[i].filter_expr {
            Some(expr) => Ok(secantus_pgplan::apply_row_expr(expr, row)? == Bson::Boolean(true)),
            None => Ok(self.kept(i, row)),
        }
    }

    /// Fill `row`'s hidden slots: each FILTER evaluated per row, then, where
    /// the FILTER keeps the row, each argument that is an expression. One
    /// whose FILTER drops the row reads nothing of it, so its argument is
    /// never evaluated: `sum(10 / a) FILTER (WHERE a <> 0)` divides by no
    /// zero.
    pub(crate) fn fill_slots(&self, row: &mut Document) -> Result<(), PlanError> {
        for (i, item) in self.items.iter().enumerate() {
            if item.expr.is_none() && item.expr2.is_none() && item.filter_expr.is_none() {
                continue;
            }
            let kept = self.filter(i, row)?;
            if let (Some(_), Some(slot)) = (&item.filter_expr, item.filter_field.as_deref()) {
                row.insert(slot, kept);
            }
            for (expr, slot) in [
                (item.expr.as_ref(), item.field.as_deref()),
                (item.expr2.as_ref(), item.field2.as_deref()),
            ] {
                if let (Some(expr), Some(slot)) = (expr, slot) {
                    let v = if kept {
                        secantus_pgplan::apply_row_expr(expr, row)?
                    } else {
                        Bson::Null
                    };
                    row.insert(slot, v);
                }
            }
        }
        Ok(())
    }

    /// Advance every state over one row, whose slots are filled; the bytes
    /// by which they grew.
    pub(crate) fn advance(&self, states: &mut [TransState], row: &Document) -> PgWireResult<usize> {
        let mut grew = 0;
        for (i, (item, state)) in self.items.iter().zip(states).enumerate() {
            if self.kept(i, row) {
                grew += state.advance(item, row)?;
            }
        }
        Ok(grew)
    }
}

/// Every state's value, with a zero for each `GROUPING()` of a plain GROUP
/// BY, whose every key is in its set.
pub(crate) fn state_values(
    agg: &secantus_pgplan::Aggregate,
    states: &[TransState],
) -> PgWireResult<Vec<Bson>> {
    let mut vals = Vec::with_capacity(agg.items.len() + agg.groupings.len());
    for (item, state) in agg.items.iter().zip(states) {
        vals.push(state.value(item)?);
    }
    vals.extend(agg.groupings.iter().map(|_| Bson::Int32(0)));
    Ok(vals)
}

/// The hidden fields a row's group keys are computed into, once: a spilled
/// row carries them, so a volatile key is never computed again.
fn key_fields(agg: &secantus_pgplan::Aggregate) -> Vec<String> {
    (0..agg.group_by.len())
        .map(|i| format!("\u{1f}hk{i}"))
        .collect()
}

/// Each group's key and its aggregates' values.
pub(crate) type Groups = Vec<(Vec<Option<Bson>>, Vec<Bson>)>;

/// Reads an input, handing it to the sink a batch at a time until the sink
/// answers `false`.
pub(crate) type BatchFeed<'f> =
    &'f mut dyn FnMut(&mut dyn FnMut(stream_join::RowBatch) -> bool) -> PgWireResult<()>;

/// What a HashAggregate made of its input.
pub(crate) struct HashedGroups {
    /// Each group's key and values. Without a spill, in first-seen order.
    pub(crate) groups: Groups,
    /// The input's rows.
    pub(crate) rows: usize,
    /// Whether a row of an earlier group followed the last group's first
    /// (`hashagg::hash_agg_order`).
    pub(crate) trailing_rows: bool,
    pub(crate) spilled: bool,
}

/// One pass's hash table, and what it spilled.
struct HashTable<'a> {
    agg: &'a secantus_pgplan::Aggregate,
    input: &'a AggInput<'a>,
    key_fields: &'a [String],
    bound: usize,
    /// How many spills the rows of this pass have been through: the hash
    /// bits the passes before used.
    depth: u32,
    index: IdentIndex<Vec<Option<Bson>>>,
    keys: Vec<Vec<Option<Bson>>>,
    states: Vec<Vec<TransState>>,
    bytes: usize,
    rows: usize,
    trailing_rows: bool,
    spill: Option<Vec<crate::grace_join::Spool>>,
}

impl<'a> HashTable<'a> {
    fn new(
        agg: &'a secantus_pgplan::Aggregate,
        input: &'a AggInput<'a>,
        key_fields: &'a [String],
        bound: usize,
        depth: u32,
    ) -> Self {
        HashTable {
            agg,
            input,
            key_fields,
            bound,
            depth,
            index: IdentIndex::new(),
            keys: Vec::new(),
            states: Vec::new(),
            bytes: 0,
            rows: 0,
            trailing_rows: false,
            spill: None,
        }
    }

    /// Advance the row's group, adding it or -- in spill mode -- writing the
    /// row out. Its key fields and expression slots are filled.
    fn add(&mut self, row: &Document) -> PgWireResult<()> {
        self.rows += 1;
        let key: Vec<Option<Bson>> = self
            .key_fields
            .iter()
            .map(|f| match row.get(f) {
                None | Some(Bson::Null) => None,
                Some(v) => Some(v.clone()),
            })
            .collect();
        // By VALUE, not the stored form: the key printed is the first row's.
        let ident: Vec<Option<Bson>> = key
            .iter()
            .zip(&self.agg.group_by)
            .map(|(v, k)| typed_ident(v, &k.pg_type))
            .collect();
        let at = if let Some(spill) = self.spill.as_mut() {
            match self.index.find(&ident) {
                Some(at) => {
                    self.trailing_rows = true;
                    at
                }
                None => return spill[partition(&ident, self.depth)].push(row),
            }
        } else {
            match self.index.find_or_add(ident) {
                Ok(at) => {
                    self.trailing_rows = true;
                    at
                }
                Err(at) => {
                    self.trailing_rows = false;
                    let states = initial_states(&self.agg.items).ok_or_else(|| {
                        PgHandler::err(&PlanError::Internal("an aggregate without a state".into()))
                    })?;
                    // The key, and its identity in the index.
                    self.bytes += 2 * key
                        .iter()
                        .flatten()
                        .map(|v| std::mem::size_of::<Bson>() + stream_join::value_mem_bytes(v))
                        .sum::<usize>()
                        + states
                            .iter()
                            .map(|s| {
                                std::mem::size_of::<TransState>()
                                    + match s {
                                        TransState::Sum(_) | TransState::Avg(_) => {
                                            std::mem::size_of::<SumState>()
                                        }
                                        _ => 0,
                                    }
                            })
                            .sum::<usize>();
                    self.keys.push(key);
                    self.states.push(states);
                    at
                }
            }
        };
        self.bytes += self.input.advance(&mut self.states[at], row)?;
        // `hash_agg_check_limits`, once there is a group to make progress on.
        if self.spill.is_none() && self.bytes > self.bound {
            self.spill = Some(
                std::iter::repeat_with(crate::grace_join::Spool::default)
                    .take(SPILL_PARTITIONS)
                    .collect(),
            );
        }
        Ok(())
    }

    /// The table's groups, and the partitions its spill wrote rows to.
    fn finish(self) -> PgWireResult<(Groups, Vec<crate::grace_join::Spool>)> {
        let agg = self.agg;
        let groups = self
            .keys
            .into_iter()
            .zip(&self.states)
            .map(|(key, states)| Ok((key, state_values(agg, states)?)))
            .collect::<PgWireResult<Vec<_>>>()?;
        let spilled = self
            .spill
            .unwrap_or_default()
            .into_iter()
            .filter(|s| s.rows > 0)
            .collect();
        Ok((groups, spilled))
    }
}

/// The spill partition of a group key, by bits of its hash no shallower
/// pass used: the depth seeds the hash, so a partition's rows spread again
/// when its own pass spills.
fn partition(ident: &Vec<Option<Bson>>, depth: u32) -> usize {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    depth.hash(&mut h);
    ident.ident_hash(&mut h);
    (h.finish() % SPILL_PARTITIONS as u64) as usize
}

impl PgHandler {
    /// A plain GROUP BY as PostgreSQL's HashAggregate runs it, holding each
    /// group's key and transition states and no row (see the module doc).
    /// `feed` hands over the input's rows. `None`, before anything is read,
    /// when an aggregate has no state here.
    pub(crate) fn hash_aggregate(
        &self,
        agg: &secantus_pgplan::Aggregate,
        feed: BatchFeed<'_>,
    ) -> PgWireResult<Option<HashedGroups>> {
        if initial_states(&agg.items).is_none() {
            return Ok(None);
        }
        let bound = group_in_memory_bytes();
        let key_fields = key_fields(agg);
        let input = AggInput::new(&agg.items);
        let mut table = HashTable::new(agg, &input, &key_fields, bound, 0);
        let mut stopped: Option<PgWireError> = None;
        let fed = feed(&mut |batch| {
            let fold = || -> PgWireResult<()> {
                self.check_cancel()?;
                for mut row in batch.into_docs()? {
                    // The input's target list: the keys, then the
                    // aggregates' arguments.
                    for (k, field) in agg.group_by.iter().zip(&key_fields) {
                        let v = match &k.expr {
                            Some(expr) => secantus_pgplan::apply_row_expr(expr, &row)
                                .map_err(|e| Self::err(&e))?,
                            None => secantus_pgplan::field_value(&row, &k.field),
                        };
                        row.insert(field.clone(), v);
                    }
                    input.fill_slots(&mut row).map_err(|e| Self::err(&e))?;
                    table.add(&row)?;
                }
                Ok(())
            };
            match fold() {
                Ok(()) => true,
                Err(e) => {
                    stopped = Some(e);
                    false
                }
            }
        });
        if let Some(e) = stopped {
            return Err(e);
        }
        fed?;
        let (rows, trailing_rows) = (table.rows, table.trailing_rows);
        let (mut groups, spilled) = table.finish()?;
        let mut batches: Vec<(crate::grace_join::Spool, u32)> =
            spilled.into_iter().map(|s| (s, 1)).collect();
        let any_spilled = !batches.is_empty();
        while let Some((spool, depth)) = batches.pop() {
            let mut table = HashTable::new(agg, &input, &key_fields, bound, depth);
            let mut reader = spool.reader()?;
            loop {
                self.check_cancel()?;
                let batch = reader.next_batch(256)?;
                if batch.is_empty() {
                    break;
                }
                for row in &batch {
                    table.add(row)?;
                }
            }
            let (more, spilled) = table.finish()?;
            groups.extend(more);
            batches.extend(spilled.into_iter().map(|s| (s, depth + 1)));
        }
        Ok(Some(HashedGroups {
            groups,
            rows,
            trailing_rows,
            spilled: any_spilled,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use secantus_pgplan::numeric::parse_numeric;

    fn item(func: AggFunc, ty: &str) -> AggItem {
        AggItem {
            func,
            field: Some("v".into()),
            source_type: Some(ty.into()),
            source_typmod: -1,
            ..Default::default()
        }
    }

    fn rows(values: &[Bson]) -> Vec<Document> {
        values.iter().map(|v| bson::doc! { "v": v }).collect()
    }

    /// Every state answers what `compute_aggregate` does over the same
    /// rows, whatever mix of kinds an expression's values are.
    #[test]
    fn a_state_answers_what_the_rows_do() {
        let n = |t: &str| parse_numeric(t).unwrap();
        let inputs: Vec<Vec<Bson>> = vec![
            vec![],
            vec![Bson::Null],
            vec![Bson::Int32(1), Bson::Null, Bson::Int32(5)],
            vec![Bson::Int64(i64::MAX), Bson::Int64(i64::MAX)],
            vec![Bson::Int32(1), n("2.50"), n("0.125")],
            vec![n("1.0"), n("NaN"), n("2")],
            vec![n("Infinity"), n("-Infinity"), Bson::Int32(1)],
            vec![n("123456789012345678901234567890123456.7"), n("0.001")],
            vec![Bson::Double(0.1), Bson::Double(0.2), Bson::Double(0.3)],
            vec![Bson::Double(1e16), Bson::Double(1.0), Bson::Double(-1e16)],
            vec![Bson::Int32(3), Bson::Double(0.5)],
            vec![n("1.5"), Bson::Double(0.25)],
            vec![Bson::Double(f64::NAN), Bson::Double(1.0)],
            vec![Bson::Boolean(true), Bson::Null, Bson::Boolean(false)],
            vec![Bson::Boolean(true), Bson::Boolean(true)],
            vec!["b".into(), "a ".into(), "a".into(), "c".into()],
        ];
        let items = [
            item(AggFunc::CountStar, "int4"),
            item(AggFunc::Count, "int4"),
            item(AggFunc::Sum, "int4"),
            item(AggFunc::Sum, "numeric"),
            item(AggFunc::Sum, "float4"),
            item(AggFunc::Sum, "float8"),
            item(AggFunc::Avg, "int8"),
            item(AggFunc::Avg, "float8"),
            item(AggFunc::Min, "text"),
            item(AggFunc::Max, "bpchar"),
            item(AggFunc::BoolAnd, "bool"),
            item(AggFunc::BoolOr, "bool"),
        ];
        for input in &inputs {
            let rows = rows(input);
            for it in &items {
                let mut state = TransState::new(it).expect("it has a state");
                for r in &rows {
                    state.advance(it, r).unwrap();
                }
                let got = state.value(it).unwrap();
                let want = compute_aggregate(it, &rows).unwrap();
                // As text: a NaN is not equal to itself.
                assert_eq!(
                    format!("{got:?}"),
                    format!("{want:?}"),
                    "{:?} of {:?} over {input:?}",
                    it.func,
                    it.source_type
                );
            }
        }
    }

    /// A float total that overflows is 22003, as `float8pl` raises it, and
    /// one whose values are all integers never reads the float total.
    #[test]
    fn a_float_overflow_is_an_error() {
        for (ty, v) in [("float8", f64::MAX), ("float4", f64::from(f32::MAX))] {
            let it = item(AggFunc::Sum, ty);
            let mut state = TransState::new(&it).unwrap();
            for r in &rows(&[Bson::Double(v), Bson::Double(v)]) {
                state.advance(&it, r).unwrap();
            }
            assert!(state.value(&it).is_err(), "{ty}");
        }
    }

    /// The aggregates that read their rows whole have no state.
    #[test]
    fn other_aggregates_have_no_state() {
        assert!(TransState::new(&item(AggFunc::ArrayAgg, "int4")).is_none());
        assert!(TransState::new(&item(AggFunc::StddevSamp, "int4")).is_none());
        assert!(TransState::new(&item(AggFunc::Sum, "interval")).is_none());
        assert!(TransState::new(&item(AggFunc::Sum, "money")).is_none());
        let mut distinct = item(AggFunc::Count, "int4");
        distinct.distinct = true;
        assert!(TransState::new(&distinct).is_none());
    }

    /// A partition's rows spread over several partitions at the next depth.
    #[test]
    fn a_deeper_spill_splits_a_partition() {
        let ident = |i: i32| vec![Some(Bson::Int32(i))];
        let first: Vec<i32> = (0..1000)
            .filter(|i| partition(&ident(*i), 0) == 0)
            .collect();
        let deeper: std::collections::HashSet<usize> =
            first.iter().map(|i| partition(&ident(*i), 1)).collect();
        assert!(deeper.len() > 1, "{deeper:?}");
    }
}
