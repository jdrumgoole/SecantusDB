//! Aggregates computed a row at a time, and the HashAggregate over them
//! (RP-1227).
//!
//! PostgreSQL's executor never holds an aggregate's input: each group keeps
//! a TRANSITION STATE per aggregate, each input row advances it
//! (`advance_aggregates`), and the final function reads the answer off it
//! (`nodeAgg.c`). [`TransState`] is that state. Those of `array_agg`,
//! `string_agg`, the `json` aggregates and `range_agg` are their values
//! ([`TransState::Values`]), as PostgreSQL's are; every other one is of a
//! fixed size. `sum(money)` keeps its cents, added as `cash_pl` adds them
//! (22003 past `int8`). Only a `sum` or `avg` of a type the planner could
//! not name has none, and is computed from its group's rows by
//! `compute_basic_aggregate`. A FILTER is tested
//! first, and an aggregate's arguments are evaluated only for a row it
//! keeps ([`AggInput`], as `ExecBuildAggTrans` orders them).
//!
//! An aggregate with DISTINCT or an ORDER BY of its own sorts its arguments
//! alone, on disk past a run's memory, and advances its state over them in
//! order once its group has ended, a DISTINCT one over the first of each
//! run of equals ([`SortedInput`], `process_ordered_aggregate_single`): so a
//! DISTINCT aggregate reads its values SORTED. An ordered-set aggregate's
//! final function reads such a sort itself. None of these may be hashed
//! (`numOrderedAggs`): their groups are sorted, one open at a time.
//!
//! A `sum` or `avg` state answers exactly what `compute_basic_aggregate`
//! does over the same rows in the same order. A `sum` there picks its arithmetic from the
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
            return Ok(integer_sum(item, self.ints));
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

/// The sum of integers: a `bigint` for the narrower ones, and a `numeric` for
/// a `bigint` or `numeric` column, so that `sum(b) / 2` keeps its fraction.
pub(crate) fn integer_sum(item: &AggItem, total: i128) -> Bson {
    let numeric = secantus_pgplan::sum_result_type(item.source_type.as_deref()) == "numeric";
    match i64::try_from(total) {
        Ok(total) if !numeric => Bson::Int64(total),
        _ => secantus_pgplan::numeric::numeric_bson(&total.to_string()),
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
    /// `count`, and `regr_count` over its pairs.
    Count(i64),
    BoolAnd(Option<bool>),
    BoolOr(Option<bool>),
    /// `min` / `max`: the value held, as `*smaller` / `*larger` keep it.
    Best(Option<Bson>),
    Sum(Box<SumState>),
    Avg(Box<SumState>),
    /// `sum` / `avg` of intervals: how many, and their total.
    Interval(i64, Option<Bson>),
    /// `sum(money)`: the cents, NULL until a value arrives (`cash_pl`).
    Money(Option<i64>),
    /// `sum(vector)`: `vector_add`'s total.
    VectorSum(Option<Bson>),
    /// `avg(vector)`: `vector_accum`'s count and sums.
    VectorAvg(Box<secantus_pgplan::vector::AvgState>),
    /// The variance family over floats, and over integers and numerics.
    FloatVariance(aggregates::Variance),
    NumericVariance(Box<secantus_pgplan::numeric::NumericVariance>),
    Regr(Box<aggregates::Regr>),
    /// `bit_and` / `bit_or` / `bit_xor`.
    Bits(Option<Bson>),
    RangeIntersect(Option<Bson>),
    /// A `CREATE AGGREGATE`'s, once it has seen a row.
    User(Option<Box<secantus_pgplan::user_agg::Fold>>),
    /// The values themselves, and a second argument's.
    Values(Vec<Bson>, Vec<Bson>),
    /// `array_agg` of a pass-by-value type: its Datums.
    Datums(Datums),
    /// `string_agg` of text: the text made so far, as
    /// `string_agg_transfn` appends each value to its StringInfo, the
    /// delimiter before every one but the first (RP-1227); and whether a
    /// value of another form came, which joins as nothing.
    Text(Option<String>, bool),
    /// `json_agg`: the array's text so far, as `json_agg_transfn` keeps it.
    JsonText(Option<String>),
    /// `jsonb_agg`: its elements, as `jsonb_agg_transfn` keeps them parsed.
    JsonbItems(Vec<secantus_pgplan::json::Json>),
    Sorted(Box<SortedInput>),
}

/// `array_agg`'s state over a pass-by-value type, as PostgreSQL's
/// `ArrayBuildState` keeps it (`accumArrayResult`): each input as its
/// Datum beside its NULL flag, a few bytes, not as a decoded value -- an
/// `array_agg` of every row of a join holds no more than they take
/// (RP-1227). A value of another form turns it into
/// [`TransState::Values`].
pub(crate) enum Datums {
    Int32(Vec<Option<i32>>),
    Int64(Vec<Option<i64>>),
    Double(Vec<Option<f64>>),
    Bool(Vec<Option<bool>>),
}

impl Datums {
    /// The state for `array_agg` of `ty`, where it is pass-by-value.
    fn for_type(ty: Option<&str>) -> Option<Datums> {
        Some(match ty? {
            "int2" | "int4" | "smallint" | "integer" => Datums::Int32(Vec::new()),
            "int8" | "bigint" => Datums::Int64(Vec::new()),
            "float4" | "float8" | "real" | "double precision" => Datums::Double(Vec::new()),
            "bool" | "boolean" => Datums::Bool(Vec::new()),
            _ => return None,
        })
    }

    /// Keep `v`; false, keeping nothing, where it is not of this form.
    fn push(&mut self, v: &Bson) -> bool {
        match (self, v) {
            (Datums::Int32(d), Bson::Null) => d.push(None),
            (Datums::Int64(d), Bson::Null) => d.push(None),
            (Datums::Double(d), Bson::Null) => d.push(None),
            (Datums::Bool(d), Bson::Null) => d.push(None),
            (Datums::Int32(d), Bson::Int32(i)) => d.push(Some(*i)),
            (Datums::Int64(d), Bson::Int64(i)) => d.push(Some(*i)),
            (Datums::Double(d), Bson::Double(f)) => d.push(Some(*f)),
            (Datums::Bool(d), Bson::Boolean(b)) => d.push(Some(*b)),
            _ => return false,
        }
        true
    }

    /// The bytes one value takes.
    fn slot_bytes(&self) -> usize {
        match self {
            Datums::Int32(_) => std::mem::size_of::<Option<i32>>(),
            Datums::Int64(_) => std::mem::size_of::<Option<i64>>(),
            Datums::Double(_) => std::mem::size_of::<Option<f64>>(),
            Datums::Bool(_) => std::mem::size_of::<Option<bool>>(),
        }
    }

    /// The values, decoded.
    fn into_values(self) -> Vec<Bson> {
        fn all<T>(d: Vec<Option<T>>, f: impl Fn(T) -> Bson) -> Vec<Bson> {
            d.into_iter().map(|v| v.map_or(Bson::Null, &f)).collect()
        }
        match self {
            Datums::Int32(d) => all(d, Bson::Int32),
            Datums::Int64(d) => all(d, Bson::Int64),
            Datums::Double(d) => all(d, Bson::Double),
            Datums::Bool(d) => all(d, Bson::Boolean),
        }
    }
}

/// Called now and then while a state's value is computed, which may read a
/// sort as long as the input: a cancellation point.
pub(crate) type Interrupts<'a> = &'a dyn Fn() -> PgWireResult<()>;

impl TransState {
    /// `item`'s initial state, or `None` for an aggregate without one here.
    fn new(item: &AggItem) -> Option<TransState> {
        if aggregates::is_ordered_set(item.func) {
            return Some(TransState::Sorted(Box::new(SortedInput::new(item, None))));
        }
        let state = Self::unsorted(item)?;
        if item.distinct || !item.order.is_empty() {
            return Some(TransState::Sorted(Box::new(SortedInput::new(
                item,
                Some(state),
            ))));
        }
        Some(state)
    }

    /// `item`'s initial state over its input as it arrives.
    fn unsorted(item: &AggItem) -> Option<TransState> {
        if item.func == AggFunc::CountStar {
            return Some(TransState::CountStar(0));
        }
        item.field.as_ref()?;
        let ty = item.source_type.as_deref();
        let float = matches!(ty, Some("float4" | "float8" | "real" | "double precision"));
        let number = float
            || matches!(
                ty,
                Some("int2" | "int4" | "int8" | "smallint" | "integer" | "bigint" | "numeric")
            );
        Some(match item.func {
            AggFunc::CountStar | AggFunc::Count | AggFunc::RegrCount => TransState::Count(0),
            AggFunc::BoolAnd => TransState::BoolAnd(None),
            AggFunc::BoolOr => TransState::BoolOr(None),
            AggFunc::Min | AggFunc::Max => TransState::Best(None),
            AggFunc::Sum | AggFunc::Avg if ty == Some("interval") => TransState::Interval(0, None),
            AggFunc::Sum if number => TransState::Sum(Box::default()),
            AggFunc::Avg if number => TransState::Avg(Box::default()),
            // `cash_pl` over the cents; PostgreSQL has no `avg(money)`.
            AggFunc::Sum if ty == Some("money") => TransState::Money(None),
            AggFunc::Sum if ty.is_some_and(secantus_pgplan::vector::is_vector_type) => {
                TransState::VectorSum(None)
            }
            AggFunc::Avg if ty.is_some_and(secantus_pgplan::vector::is_vector_type) => {
                TransState::VectorAvg(Box::default())
            }
            AggFunc::Sum | AggFunc::Avg => return None,
            AggFunc::VarSamp | AggFunc::VarPop | AggFunc::StddevSamp | AggFunc::StddevPop => {
                if float {
                    TransState::FloatVariance(Default::default())
                } else {
                    TransState::NumericVariance(Box::default())
                }
            }
            AggFunc::Corr
            | AggFunc::CovarPop
            | AggFunc::CovarSamp
            | AggFunc::RegrAvgX
            | AggFunc::RegrAvgY
            | AggFunc::RegrSxx
            | AggFunc::RegrSyy
            | AggFunc::RegrSxy
            | AggFunc::RegrSlope
            | AggFunc::RegrIntercept
            | AggFunc::RegrR2 => TransState::Regr(Box::default()),
            AggFunc::BitAnd | AggFunc::BitOr | AggFunc::BitXor => TransState::Bits(None),
            AggFunc::RangeIntersectAgg => TransState::RangeIntersect(None),
            AggFunc::User => {
                item.user.as_ref()?;
                TransState::User(None)
            }
            AggFunc::ArrayAgg if item.field2.is_none() && Datums::for_type(ty).is_some() => {
                TransState::Datums(Datums::for_type(ty)?)
            }
            AggFunc::StringAgg
                if item.field2.is_none()
                    && matches!(ty, Some("text" | "varchar" | "bpchar" | "name")) =>
            {
                TransState::Text(None, false)
            }
            AggFunc::JsonAgg if item.field2.is_none() => TransState::JsonText(None),
            AggFunc::JsonbAgg if item.field2.is_none() => TransState::JsonbItems(Vec::new()),
            AggFunc::ArrayAgg
            | AggFunc::StringAgg
            | AggFunc::JsonAgg
            | AggFunc::JsonbAgg
            | AggFunc::JsonObjectAgg
            | AggFunc::JsonbObjectAgg
            | AggFunc::RangeAgg => TransState::Values(Vec::new(), Vec::new()),
            AggFunc::PercentileCont
            | AggFunc::PercentileDisc
            | AggFunc::Mode
            | AggFunc::HypRank
            | AggFunc::HypDenseRank
            | AggFunc::HypPercentRank
            | AggFunc::HypCumeDist => return None,
        })
    }

    /// Whether the transition function is strict: a NULL argument changes
    /// nothing. A user function's strictness is its own (`Fold::add`).
    fn strict(&self) -> bool {
        !matches!(
            self,
            TransState::CountStar(_)
                | TransState::User(_)
                | TransState::Values(..)
                | TransState::Datums(_)
                | TransState::Text(..)
                | TransState::JsonText(_)
                | TransState::JsonbItems(_)
                | TransState::Sorted(_)
        )
    }

    /// About the bytes of the state itself.
    fn size(&self) -> usize {
        std::mem::size_of::<TransState>()
            + match self {
                TransState::Sum(_) | TransState::Avg(_) => std::mem::size_of::<SumState>(),
                TransState::NumericVariance(_) => {
                    std::mem::size_of::<secantus_pgplan::numeric::NumericVariance>()
                }
                TransState::Regr(_) => std::mem::size_of::<aggregates::Regr>(),
                _ => 0,
            }
    }

    /// Advance over one row, whose expression slots are filled. Returns the
    /// bytes by which the state grew.
    fn advance(&mut self, item: &AggItem, row: &Document) -> PgWireResult<usize> {
        let field = item.field.as_deref().unwrap_or_default();
        match self {
            TransState::CountStar(n) => {
                *n += 1;
                return Ok(0);
            }
            TransState::Sorted(input) => {
                input.add(item, row)?;
                return Ok(0);
            }
            TransState::Values(first, second) => {
                // A stored timestamp's sub-millisecond part is beside it.
                let v = secantus_pgplan::field_value(row, field);
                let mut grew = std::mem::size_of::<Bson>() + stream_join::value_mem_bytes(&v);
                first.push(v);
                if let Some(field2) = item.field2.as_deref() {
                    let v = secantus_pgplan::field_value(row, field2);
                    grew += std::mem::size_of::<Bson>() + stream_join::value_mem_bytes(&v);
                    second.push(v);
                }
                return Ok(grew);
            }
            TransState::Text(text, other) => {
                // `string_agg(text, text)`: a `bpchar` argument reaches it
                // through `rtrim1`, which drops its trailing blanks.
                let v = secantus_pgplan::field_value(row, field);
                let Bson::String(t) = &v else {
                    *other |= v != Bson::Null;
                    return Ok(0);
                };
                let t = if item.source_type.as_deref() == Some("bpchar") {
                    t.trim_end_matches(' ')
                } else {
                    t.as_str()
                };
                let sep = match item.sep.as_ref() {
                    Some(Bson::String(sep)) => sep.as_str(),
                    _ => "",
                };
                return Ok(match text {
                    None => {
                        *text = Some(t.to_string());
                        t.len()
                    }
                    Some(text) => {
                        append(text, sep)?;
                        append(text, t)?;
                        sep.len() + t.len()
                    }
                });
            }
            TransState::JsonText(text) => {
                let v = secantus_pgplan::field_value(row, field);
                let ty = item.source_type.as_deref().unwrap_or("text");
                let part = secantus_pgplan::jsonfn::datum_json_text(&v, ty);
                return Ok(match text {
                    None => {
                        *text = Some(format!("[{part}"));
                        part.len() + 1
                    }
                    Some(text) => {
                        append(text, ", ")?;
                        append(text, &part)?;
                        part.len() + 2
                    }
                });
            }
            TransState::JsonbItems(items) => {
                let v = secantus_pgplan::field_value(row, field);
                let ty = item.source_type.as_deref().unwrap_or("text");
                let grew = std::mem::size_of::<secantus_pgplan::json::Json>()
                    + stream_join::value_mem_bytes(&v);
                items.push(secantus_pgplan::jsonfn::to_json_value(&v, ty));
                return Ok(grew);
            }
            TransState::Datums(d) => {
                let v = secantus_pgplan::field_value(row, field);
                if d.push(&v) {
                    return Ok(d.slot_bytes());
                }
                let grew = std::mem::size_of::<Bson>() + stream_join::value_mem_bytes(&v);
                let TransState::Datums(d) = std::mem::replace(self, TransState::CountStar(0))
                else {
                    unreachable!("matched above")
                };
                let mut values = d.into_values();
                values.push(v);
                *self = TransState::Values(values, Vec::new());
                return Ok(grew);
            }
            TransState::User(fold) => {
                let fold = user_fold(item, fold)?;
                let before = stream_join::value_mem_bytes(fold.state());
                fold.add(row.get(field).unwrap_or(&Bson::Null))
                    .map_err(|e| PgHandler::err(&e))?;
                let after = stream_join::value_mem_bytes(fold.state());
                return Ok(after.saturating_sub(before));
            }
            _ => {}
        }
        // Every other transition function is strict.
        if null_argument(item, row) {
            return Ok(0);
        }
        let Some(value) = row.get(field) else {
            return Ok(0);
        };
        match self {
            TransState::CountStar(_)
            | TransState::Sorted(_)
            | TransState::Values(..)
            | TransState::Datums(_)
            | TransState::Text(..)
            | TransState::JsonText(_)
            | TransState::JsonbItems(_)
            | TransState::User(_) => {}
            TransState::Count(n) => *n += 1,
            TransState::BoolAnd(b) => {
                *b = Some(b.unwrap_or(true) && *value == Bson::Boolean(true));
            }
            TransState::BoolOr(b) => {
                *b = Some(b.unwrap_or(false) || *value == Bson::Boolean(true));
            }
            TransState::Sum(s) => s.add(false, value),
            TransState::Avg(s) => s.add(true, value),
            TransState::VectorSum(total) => {
                let before = total.as_ref().map_or(0, stream_join::value_mem_bytes);
                let next = secantus_pgplan::vector::sum_step(total.take(), value)
                    .map_err(|e| PgHandler::err(&e))?;
                let after = stream_join::value_mem_bytes(&next);
                *total = Some(next);
                return Ok(after.saturating_sub(before));
            }
            TransState::VectorAvg(s) => {
                let before = s.mem_bytes();
                if let Some(v) = secantus_pgplan::vector::data(value) {
                    s.add(v).map_err(|e| PgHandler::err(&e))?;
                }
                return Ok(s.mem_bytes() - before);
            }
            TransState::Money(total) => {
                let cents = secantus_pgplan::money::cents_of(value).ok_or_else(|| {
                    PgHandler::err(&PlanError::Internal(format!("{value:?} is no money")))
                })?;
                *total = Some(match *total {
                    None => cents,
                    Some(t) => t.checked_add(cents).ok_or_else(|| {
                        PgHandler::err(&PlanError::NumericOutOfRange("money out of range".into()))
                    })?,
                });
            }
            TransState::Interval(count, total) => {
                let added = match total.as_ref() {
                    None => secantus_pgplan::interval_aggregate(&[value], false),
                    Some(t) => secantus_pgplan::interval_aggregate(&[t, value], false),
                };
                *total = Some(
                    added
                        .unwrap_or_else(|| {
                            Err(PlanError::Internal(format!("{value:?} is no interval")))
                        })
                        .map_err(|e| PgHandler::err(&e))?,
                );
                *count += 1;
            }
            TransState::FloatVariance(s) => {
                if let Some(v) = aggregates::as_f64(value) {
                    s.add(v)?;
                }
            }
            TransState::NumericVariance(s) => match value {
                Bson::Int32(i) => s.add(&i.to_string()),
                Bson::Int64(i) => s.add(&i.to_string()),
                other => {
                    if let Some(text) = secantus_pgplan::numeric::numeric_text(other) {
                        s.add(&text);
                    }
                }
            },
            TransState::Regr(s) => {
                // `corr(y, x)`: the FIRST argument is the dependent one.
                let x = item.field2.as_deref().and_then(|f| row.get(f));
                if let (Some(y), Some(x)) =
                    (aggregates::as_f64(value), x.and_then(aggregates::as_f64))
                {
                    s.add(y, x)?;
                }
            }
            TransState::Bits(held) => {
                *held = Some(aggregates::bit_step(item.func, held.as_ref(), value)?);
            }
            TransState::RangeIntersect(held) => {
                let values: Vec<Bson> = held.take().into_iter().chain([value.clone()]).collect();
                let ty = item.source_type.as_deref().unwrap_or_default();
                *held = Some(
                    secantus_pgplan::range_ops::range_intersect_agg(&values, ty)
                        .map_err(|e| PgHandler::err(&e))?,
                );
            }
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
    fn value(self, item: &AggItem, interrupts: Interrupts<'_>) -> PgWireResult<Bson> {
        Ok(match self {
            TransState::CountStar(n) | TransState::Count(n) => Bson::Int64(n),
            TransState::BoolAnd(b) | TransState::BoolOr(b) => b.map_or(Bson::Null, Bson::Boolean),
            TransState::Best(v) | TransState::Bits(v) | TransState::RangeIntersect(v) => {
                v.unwrap_or(Bson::Null)
            }
            TransState::Sum(s) => s.sum(item)?,
            TransState::Avg(s) => s.avg()?,
            TransState::VectorSum(total) => total.unwrap_or(Bson::Null),
            TransState::VectorAvg(s) => s.result().map_err(|e| PgHandler::err(&e))?,
            TransState::Money(cents) => cents.map_or(Bson::Null, secantus_pgplan::money::to_bson),
            TransState::Interval(_, None) => Bson::Null,
            TransState::Interval(count, Some(total)) if item.func == AggFunc::Avg => {
                secantus_pgplan::interval_mean(total, count).map_err(|e| PgHandler::err(&e))?
            }
            TransState::Interval(_, Some(total)) => total,
            TransState::FloatVariance(s) => s.result(item.func),
            TransState::NumericVariance(s) => {
                let (sample, stddev) = aggregates::variance_kind(item.func);
                s.result(sample, stddev)
                    .map_or(Bson::Null, |t| aggregates::numeric_bson(&t))
            }
            TransState::Regr(s) => aggregates::regr_final(item.func, &s),
            TransState::User(mut fold) => {
                user_fold(item, &mut fold)?;
                match (fold, item.user.as_ref()) {
                    (Some(fold), Some(agg)) => fold
                        .finish(agg, item.source_type.as_deref())
                        .map_err(|e| PgHandler::err(&e))?,
                    _ => Bson::Null,
                }
            }
            TransState::Values(first, second) => values_aggregate(item, first, second)?,
            TransState::Datums(d) => values_aggregate(item, d.into_values(), Vec::new())?,
            TransState::Text(text, other) => match text {
                Some(text) => Bson::String(text),
                None if other => Bson::String(String::new()),
                None => Bson::Null,
            },
            TransState::JsonText(text) => text.map_or(Bson::Null, |mut text| {
                text.push(']');
                Bson::String(text)
            }),
            TransState::JsonbItems(items) if items.is_empty() => Bson::Null,
            TransState::JsonbItems(items) => Bson::String(secantus_pgplan::json::render_jsonb(
                &secantus_pgplan::json::Json::Array(items),
            )),
            TransState::Sorted(input) => input.value(item, interrupts)?,
        })
    }
}

/// A user aggregate's state, made the first time it is asked for: its
/// initial condition may not be a value of its type.
fn user_fold<'a>(
    item: &AggItem,
    fold: &'a mut Option<Box<secantus_pgplan::user_agg::Fold>>,
) -> PgWireResult<&'a mut secantus_pgplan::user_agg::Fold> {
    if fold.is_none() {
        let agg = item.user.as_ref().ok_or_else(|| {
            PgHandler::err(&PlanError::Internal("a user aggregate undefined".into()))
        })?;
        let new = secantus_pgplan::user_agg::Fold::new(agg, item.source_type.as_deref())
            .map_err(|e| PgHandler::err(&e))?;
        *fold = Some(Box::new(new));
    }
    fold.as_deref_mut()
        .ok_or_else(|| PgHandler::err(&PlanError::Internal("a user aggregate's state".into())))
}

/// Whether an argument of `item` is NULL in `row`.
fn null_argument(item: &AggItem, row: &Document) -> bool {
    [item.field.as_deref(), item.field2.as_deref()]
        .into_iter()
        .flatten()
        .any(|f| matches!(row.get(f), None | Some(Bson::Null)))
}

/// `array_agg` and the other aggregates of [`TransState::Values`], over the
/// values in the order they arrived: FILTER, DISTINCT and ORDER BY are done.
fn values_aggregate(item: &AggItem, first: Vec<Bson>, second: Vec<Bson>) -> PgWireResult<Bson> {
    // `array_agg` of values that are neither padded nor arrays to check:
    // they are its array, and no document is made of each.
    let plain = item.source_type.as_deref().is_some_and(|t| {
        !t.ends_with("[]") && t != "bpchar" && !secantus_pgplan::vectors::is_vector(t)
    });
    if item.func == AggFunc::ArrayAgg && plain {
        return Ok(if first.is_empty() {
            Bson::Null
        } else {
            Bson::Array(first)
        });
    }
    let over = AggItem {
        field: Some("v".into()),
        expr: None,
        field2: item.field2.as_ref().map(|_| "v2".into()),
        expr2: None,
        filter: None,
        filter_field: None,
        filter_expr: None,
        order: Vec::new(),
        distinct: false,
        ..item.clone()
    };
    let mut second = second.into_iter();
    let rows: Vec<Document> = first
        .into_iter()
        .map(|v| {
            let mut d = Document::new();
            d.insert("v", v);
            if let Some(v2) = second.next() {
                d.insert("v2", v2);
            }
            d
        })
        .collect();
    compute_from_rows(&over, &rows)
}

/// The input of one group's DISTINCT, ordered or ordered-set aggregate,
/// being sorted (`AggStatePerTrans.sortstates`): for each row the arguments
/// and the sort's keys alone.
pub(crate) struct SortedInput {
    keys: Vec<OrderKey>,
    runs: crate::external_sort::RunBuilder,
    rows: usize,
    /// The state its rows advance in order; `None` for an ordered-set
    /// aggregate, whose final function reads them.
    state: Option<TransState>,
}

/// The memory a [`SortedInput`] sorts in, past which it is on disk. A row
/// of up to three values takes some 650 bytes decoded
/// (`document_mem_bytes`), so this is about as many of them as PostgreSQL's
/// `work_mem` holds (4 MB, some 90 bytes each): a sort it runs in memory,
/// and so its order of ties, is one run here too.
const SORTED_INPUT_RUN: usize = 32 << 20;

/// The hidden sort key of DISTINCT argument `i`, where the argument's own
/// value does not sort as its equality compares.
fn distinct_key(i: usize) -> String {
    format!("\u{1f}dk{i}")
}

/// An aggregate's arguments: each one's field and type.
fn arguments(item: &AggItem) -> impl Iterator<Item = (usize, &str, &str)> {
    [
        (item.field.as_deref(), item.source_type.as_deref()),
        (item.field2.as_deref(), item.source_type2.as_deref()),
    ]
    .into_iter()
    .enumerate()
    .filter_map(|(i, (f, ty))| Some((i, f?, ty.unwrap_or_default())))
}

impl SortedInput {
    fn new(item: &AggItem, state: Option<TransState>) -> Self {
        let mut keys: Vec<OrderKey> = item
            .order
            .iter()
            .map(|k| OrderKey {
                expr: None,
                ..k.clone()
            })
            .collect();
        if item.distinct {
            // `transformDistinctClause`: every argument, after the ORDER BY.
            keys.extend(arguments(item).map(|(i, field, ty)| OrderKey {
                junk: false,
                field: if secantus_pgplan::blank_insensitive_type(ty) {
                    distinct_key(i)
                } else {
                    field.to_string()
                },
                ascending: true,
                nulls: Nulls::Last,
                jsonb: ty == "jsonb",
                bpchar: false,
                expr: None,
            }));
        }
        SortedInput {
            runs: crate::external_sort::RunBuilder::new(&keys, None, 256)
                .with_run_bytes(SORTED_INPUT_RUN),
            keys,
            rows: 0,
            state,
        }
    }

    /// Add one row's arguments, whose slots are filled. A strict transition
    /// function's NULLs are never sorted, nor are the NULLs of
    /// `percentile_*` and `mode` (`ordered_set_transition`).
    fn add(&mut self, item: &AggItem, row: &Document) -> PgWireResult<()> {
        let strict = match &self.state {
            Some(state) => state.strict(),
            None => matches!(
                item.func,
                AggFunc::PercentileCont | AggFunc::PercentileDisc | AggFunc::Mode
            ),
        };
        if strict && null_argument(item, row) {
            return Ok(());
        }
        let mut out = Document::new();
        // A stored timestamp's sub-millisecond part is beside it.
        let mut copy = |field: &str| {
            let Some(v) = row.get(field) else { return };
            if matches!(v, Bson::DateTime(_)) {
                let companion = secantus_pgplan::companion_field(field);
                if let Some(us) = row.get(&companion) {
                    out.insert(companion, us.clone());
                }
            }
            out.insert(field, v.clone());
        };
        for (_, field, _) in arguments(item) {
            copy(field);
        }
        for key in item.order.iter().filter(|k| k.expr.is_none()) {
            copy(&key.field);
        }
        for key in &item.order {
            if let Some(expr) = &key.expr {
                let v =
                    secantus_pgplan::sort_key_value(expr, row).map_err(|e| PgHandler::err(&e))?;
                out.insert(key.field.clone(), v);
            }
        }
        if item.distinct {
            for (i, field, ty) in arguments(item) {
                if secantus_pgplan::blank_insensitive_type(ty) {
                    let v = secantus_pgplan::field_value(row, field);
                    out.insert(distinct_key(i), secantus_pgplan::trim_bpchar_deep(v));
                }
            }
        }
        let bytes = stream_join::document_mem_bytes(&out);
        self.rows += 1;
        self.runs.push(out, bytes).map_err(sort_error)
    }

    /// `process_ordered_aggregate_single` / `_multi`, and the final function.
    fn value(self, item: &AggItem, interrupts: Interrupts<'_>) -> PgWireResult<Bson> {
        let SortedInput {
            keys,
            runs,
            rows,
            state,
        } = self;
        let mut sorted = runs.finish(0, None, None).map_err(sort_error)?;
        let mut read = 0usize;
        let mut next = || -> PgWireResult<Option<Document>> {
            read += 1;
            if read.is_multiple_of(4096) {
                interrupts()?;
            }
            sorted.next_row().map_err(sort_error)
        };
        let Some(mut state) = state else {
            return aggregates::ordered_set(item, rows, &mut next);
        };
        // The rows equal under the sort, which the equals of a DISTINCT are
        // among: the first of each distinct identity (`typed_ident`)
        // advances the state.
        let mut seen = distinct_set::DistinctSet::<Vec<Option<Bson>>>::new();
        let mut last: Option<Document> = None;
        while let Some(row) = next()? {
            if item.distinct {
                if last
                    .as_ref()
                    .is_some_and(|l| compare_rows(l, &row, &keys) != Ordering::Equal)
                {
                    seen = distinct_set::DistinctSet::new();
                }
                let ident = arguments(item)
                    .map(|(_, field, ty)| {
                        typed_ident(&Some(secantus_pgplan::field_value(&row, field)), ty)
                    })
                    .collect();
                if !seen.insert(ident) {
                    continue;
                }
            }
            state.advance(item, &row)?;
            last = item.distinct.then_some(row);
        }
        state.value(item, interrupts)
    }
}

/// `appendBinaryStringInfo`: the buffer doubles, asking for the memory first,
/// up to the most one allocation may be.
fn append(text: &mut String, more: &str) -> PgWireResult<()> {
    if more.len() > text.capacity() - text.len() {
        if text.len() + more.len() >= secantus_pgplan::cancel::MAX_ALLOC_SIZE {
            let mut info = ErrorInfo::new("ERROR".into(), "54000".into(), "out of memory".into());
            info.detail = Some(format!(
                "Cannot enlarge string buffer containing {} bytes by {} more bytes.",
                text.len(),
                more.len()
            ));
            return Err(PgWireError::UserError(Box::new(info)));
        }
        // The old one is still there while it is copied. Small ones are left
        // to the row's own look.
        let copied = text.len() + more.len();
        if copied >= 1 << 20 {
            secantus_pgplan::cancel::memory_for(copied).map_err(|e| PgHandler::err(&e))?;
        }
    }
    text.push_str(more);
    Ok(())
}

fn sort_error(e: String) -> PgWireError {
    crate::external_sort::error(e)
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

/// Whether every item has a state a hash table may hold one of per group:
/// none sorts its input (`numOrderedAggs`).
fn can_hash(items: &[AggItem]) -> bool {
    items
        .iter()
        .all(|it| TransState::new(it).is_some_and(|s| !matches!(s, TransState::Sorted(_))))
}

/// One aggregate over a group's rows, whose slots are filled; `None` for
/// one without a state.
pub(crate) fn over_rows(item: &AggItem, rows: &[Document]) -> Option<PgWireResult<Bson>> {
    let mut state = TransState::new(item)?;
    let input = AggInput::new(std::slice::from_ref(item));
    let mut run = || -> PgWireResult<()> {
        for row in rows {
            if input.kept(0, row) {
                state.advance(item, row)?;
            }
        }
        Ok(())
    };
    Some(match run() {
        Ok(()) => state.value(item, &|| Ok(())),
        Err(e) => Err(e),
    })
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
    states: Vec<TransState>,
    interrupts: Interrupts<'_>,
) -> PgWireResult<Vec<Bson>> {
    let mut vals = Vec::with_capacity(agg.items.len() + agg.groupings.len());
    for (item, state) in agg.items.iter().zip(states) {
        vals.push(state.value(item, interrupts)?);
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
                        + states.iter().map(TransState::size).sum::<usize>();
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
    fn finish(
        self,
        interrupts: Interrupts<'_>,
    ) -> PgWireResult<(Groups, Vec<crate::grace_join::Spool>)> {
        let agg = self.agg;
        let order = crate::vector_group_order(&self.keys)?;
        let groups = self
            .keys
            .into_iter()
            .zip(self.states)
            .map(|(key, states)| Ok((key, state_values(agg, states, interrupts)?)))
            .collect::<PgWireResult<Vec<_>>>()?;
        let groups = match order {
            Some(order) => crate::in_order(groups, &order),
            None => groups,
        };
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
    /// when an aggregate has no state a hash table may hold (`can_hash`).
    pub(crate) fn hash_aggregate(
        &self,
        agg: &secantus_pgplan::Aggregate,
        feed: BatchFeed<'_>,
    ) -> PgWireResult<Option<HashedGroups>> {
        if !can_hash(&agg.items) {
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
        let (mut groups, spilled) = table.finish(&|| self.check_cancel())?;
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
            let (more, spilled) = table.finish(&|| self.check_cancel())?;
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
            // `array_agg`'s Datums, which a value of another form turns
            // into the values themselves, in order.
            item(AggFunc::ArrayAgg, "int4"),
            item(AggFunc::ArrayAgg, "int8"),
            item(AggFunc::ArrayAgg, "float8"),
            item(AggFunc::ArrayAgg, "bool"),
            item(AggFunc::ArrayAgg, "text"),
            // The text states: `string_agg`'s and `json_agg`'s text,
            // `jsonb_agg`'s elements.
            AggItem {
                sep: Some(Bson::String(", ".into())),
                ..item(AggFunc::StringAgg, "text")
            },
            item(AggFunc::StringAgg, "bpchar"),
            item(AggFunc::JsonAgg, "int4"),
            item(AggFunc::JsonAgg, "text"),
            item(AggFunc::JsonbAgg, "float8"),
            item(AggFunc::JsonbAgg, "text"),
        ];
        for input in &inputs {
            let rows = rows(input);
            for it in &items {
                let mut state = TransState::new(it).expect("it has a state");
                for r in &rows {
                    state.advance(it, r).unwrap();
                }
                let got = state.value(it, &|| Ok(())).unwrap();
                let want = compute_from_rows(it, &rows).unwrap();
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
            assert!(state.value(&it, &|| Ok(())).is_err(), "{ty}");
        }
    }

    /// Only a `sum` or `avg` with arithmetic of its own has no state, and
    /// only a state that sorts its input may not be hashed.
    #[test]
    fn which_aggregates_have_a_state_and_which_hash() {
        assert!(matches!(
            TransState::new(&item(AggFunc::Sum, "money")),
            Some(TransState::Money(None))
        ));
        assert!(TransState::new(&item(AggFunc::Avg, "money")).is_none());
        for (func, ty) in [
            (AggFunc::ArrayAgg, "int4"),
            (AggFunc::StddevSamp, "int4"),
            (AggFunc::Sum, "interval"),
        ] {
            assert!(can_hash(&[item(func, ty)]), "{func:?}");
        }
        let mut distinct = item(AggFunc::Count, "int4");
        distinct.distinct = true;
        let set = item(AggFunc::Mode, "int4");
        for it in [distinct, set] {
            assert!(matches!(TransState::new(&it), Some(TransState::Sorted(_))));
            assert!(!can_hash(&[it]));
        }
    }

    /// A DISTINCT aggregate reads the first of each equal value, sorted,
    /// however many runs its sort was written to; a NULL only where the
    /// transition function is not strict.
    #[test]
    fn a_distinct_aggregate_reads_its_values_sorted() {
        let mut it = item(AggFunc::ArrayAgg, "int4");
        it.distinct = true;
        // 300,000 rows are some 70 MB held: several runs.
        let values: Vec<Bson> = (0..300_000)
            .map(|i| Bson::Int32((i % 1000) * 7919 % 1000))
            .chain([Bson::Null, Bson::Null])
            .collect();
        let want: Vec<Bson> = (0..1000).map(Bson::Int32).chain([Bson::Null]).collect();
        let got = over_rows(&it, &rows(&values)).unwrap().unwrap();
        assert_eq!(got, Bson::Array(want));
        it.func = AggFunc::Count;
        let got = over_rows(&it, &rows(&values)).unwrap().unwrap();
        assert_eq!(got, Bson::Int64(1000));
    }

    /// Equal values whose text is not: a numeric's scale, a zero's sign, a
    /// `bpchar`'s trailing blanks (also in an array, where a control
    /// character sorts between the two spellings), a jsonb number's scale.
    #[test]
    fn a_distinct_aggregate_compares_by_value() {
        let n = |t: &str| parse_numeric(t).unwrap();
        let arr = |t: &str| Bson::Array(vec![t.into()]);
        let cases: Vec<(&str, Vec<Bson>, i64)> = vec![
            ("numeric", vec![n("1.5"), n("2"), n("1.50"), n("2.0")], 2),
            (
                "float8",
                vec![
                    Bson::Double(0.0),
                    Bson::Double(f64::NAN),
                    Bson::Double(-0.0),
                    Bson::Double(f64::NAN),
                ],
                2,
            ),
            ("bpchar", vec!["a".into(), "a\t".into(), "a ".into()], 2),
            ("bpchar[]", vec![arr("a"), arr("a\t"), arr("a ")], 2),
            ("text", vec!["a".into(), "a\t".into(), "a ".into()], 3),
            (
                "jsonb",
                vec!["1".into(), "\"a\"".into(), "1.0".into(), "[1]".into()],
                3,
            ),
        ];
        for (ty, values, want) in cases {
            let mut it = item(AggFunc::Count, ty);
            it.distinct = true;
            let got = over_rows(&it, &rows(&values)).unwrap().unwrap();
            assert_eq!(got, Bson::Int64(want), "{ty}");
        }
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
