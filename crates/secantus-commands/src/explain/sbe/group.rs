//! `$group` over a collection scan, built as mongod 8.2.11's
//! `SlotBasedStageBuilder::buildGroup` builds it (`gen_group.cpp`, with the
//! accumulators of `gen_accumulator.cpp`).
//!
//! The scan may carry a filter, and a skip and a limit, in front of the
//! group (the query the pipeline's leading stages make; `filter.rs`).
//!
//! Slots come from one counter, in the order the builder takes them: a
//! skip's constant when a limit sits directly over it, the scan's record
//! and record id, its field slots (the group's top-level fields, sorted,
//! then the filter's, sorted), the limit's or lone skip's constant, the
//! dotted path's traversal, the spill slots, the group keys, the
//! accumulators, the finalize projection and the result. An expression that
//! is already a slot takes none, and a projection of nothing but slots is
//! not built at all (`SbBuilder::makeProject`).
//!
//! Built here: an `_id` that is a field path, `$$ROOT`, a constant, or an
//! object of those; accumulator arguments that are field paths or `$$ROOT`
//! (and numeric constants for `$sum`); at most one distinct dotted path,
//! since with two mongod orders their slots by a hash table salted per
//! process. Under a limit, a group that reads top-level fields has its
//! dependency projection between the skip and the limit (not one that
//! reads a dotted path, whose projection is a `PROJECTION_DEFAULT`). Also an `_id` part that is `$mod` of a field by a number, and a
//! `$push` / `$addToSet` of an object of fields (RM-693). Anything else
//! returns `None`.

use super::expr::{BinOp, Expr, Slot, NULLISH_MASK};
use super::filter::Filter;
use super::gen_expression::{finalize, operator_of, Cmp, Gen, Node, Val};
use super::stage::{Agg, AggFn, IndexKeys, Stage};
use super::Plan;
use bson::{doc, Bson, Document};
use std::collections::{BTreeSet, HashMap, HashSet};

/// `internalQueryMaxPushBytes` / `internalQueryMaxAddToSetBytes`.
const CAPPED_BYTES: i32 = 104_857_600;

/// An argument as the builder generates it, before slots are known.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Arg {
    /// `$$ROOT` / `$$CURRENT`: the scan's record slot.
    Root,
    /// A top-level field: its scan slot.
    Field(String),
    /// A dotted path: the traversal's slot.
    Path(Vec<String>),
    /// A constant.
    Const(Bson),
    /// `{$mod: [<field>, <numeric constant>]}` in the `_id` (RM-693).
    Mod(String, Bson),
    /// An object of top-level fields, as a `$push` / `$addToSet` argument:
    /// `newObj` over their scan slots (RM-693).
    Obj(Vec<(String, String)>),
    /// A `$switch` (or the array form of `$cond`) whose cases compare a
    /// field with constants and whose results are constants: what a
    /// `$bucket` is desugared into (RM-071). `default` is `None` when the
    /// stage names none, and mongod's program fails there.
    Switch {
        branches: Vec<(Test, Bson)>,
        default: Option<Bson>,
    },
    /// An expression of arithmetic or `$cond` over top-level fields and
    /// numbers (RM-071): lowered by `gen_expression.rs`, as the `$bucket`'s
    /// `groupBy` is compared with its boundaries, or as an `_id`.
    Expr(Node),
}

/// A case of a [`Arg::Switch`]: a comparison of a field (or path) with a
/// constant, or an `$and` of two or more of them.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Test {
    Compare(Cmp, Box<Arg>, Bson),
    And(Vec<Test>),
}

/// The constants a `$switch` case compares with and results in: numbers and
/// strings, whose constants print as measured.
fn is_comparable(v: &Bson) -> bool {
    matches!(
        v,
        Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) | Bson::String(_)
    )
}

fn test_of(v: &Bson) -> Option<Test> {
    let d = v.as_document().filter(|d| d.len() == 1)?;
    let (op, args) = d.iter().next()?;
    let args = args.as_array()?;
    if op == "$and" {
        let tests: Option<Vec<Test>> = args.iter().map(test_of).collect();
        return tests.filter(|t| t.len() >= 2).map(Test::And);
    }
    let cmp = match op.as_str() {
        "$eq" => Cmp::Eq,
        "$ne" => Cmp::Ne,
        "$gt" => Cmp::Gt,
        "$gte" => Cmp::Gte,
        "$lt" => Cmp::Lt,
        "$lte" => Cmp::Lte,
        _ => return None,
    };
    let [operand, constant] = args.as_slice() else {
        return None;
    };
    let operand = match operator_of(operand)
        .map(Arg::Expr)
        .or_else(|| arg_of(operand))?
    {
        a @ (Arg::Field(_) | Arg::Path(_) | Arg::Expr(_)) => a,
        _ => return None,
    };
    match arg_of(constant)? {
        Arg::Const(c) if is_comparable(&c) => Some(Test::Compare(cmp, Box::new(operand), c)),
        _ => None,
    }
}

/// The result of a `$switch` branch or its default: a constant.
fn result_of(v: &Bson) -> Option<Bson> {
    match arg_of(v)? {
        Arg::Const(c) => Some(c),
        _ => None,
    }
}

/// `{$switch: {branches: [{case, then}, ...], default}}` or
/// `{$cond: [case, then, else]}` as an [`Arg::Switch`].
fn switch_of(d: &Document) -> Option<Arg> {
    if d.len() != 1 {
        return None;
    }
    if let Some(Bson::Array(a)) = d.get("$cond") {
        let [case, then, otherwise] = a.as_slice() else {
            return None;
        };
        return Some(Arg::Switch {
            branches: vec![(test_of(case)?, result_of(then)?)],
            default: Some(result_of(otherwise)?),
        });
    }
    let spec = d.get_document("$switch").ok()?;
    if spec.keys().any(|k| k != "branches" && k != "default") {
        return None;
    }
    let mut branches = Vec::new();
    for b in spec.get_array("branches").ok()? {
        let b = b.as_document().filter(|b| b.len() == 2)?;
        branches.push((test_of(b.get("case")?)?, result_of(b.get("then")?)?));
    }
    if branches.is_empty() {
        return None;
    }
    let default = match spec.get("default") {
        Some(v) => Some(result_of(v)?),
        None => None,
    };
    Some(Arg::Switch { branches, default })
}

/// The fields and paths a [`Test`] reads.
fn test_operands<'a>(t: &'a Test, out: &mut Vec<&'a Arg>) {
    match t {
        Test::Compare(_, operand, _) => out.push(operand),
        Test::And(tests) => tests.iter().for_each(|t| test_operands(t, out)),
    }
}

/// `a` itself, or for a switch the fields and paths its cases read.
fn operands(a: &Arg) -> Vec<&Arg> {
    match a {
        Arg::Switch { branches, .. } => {
            let mut out = Vec::new();
            for (test, _) in branches {
                test_operands(test, &mut out);
            }
            out
        }
        other => vec![other],
    }
}

/// An `_id` part: [`arg_of`], or a `$mod` of a field by a number.
fn id_arg_of(v: &Bson) -> Option<Arg> {
    if let Bson::Document(d) = v {
        if let Some(sw) = switch_of(d) {
            return Some(sw);
        }
    }
    if let Some(node) = operator_of(v) {
        return Some(Arg::Expr(node));
    }
    if let Bson::Document(d) = v {
        if let (1, Some(Bson::Array(a))) = (d.len(), d.get("$mod")) {
            return match (a.as_slice(), a.first().and_then(arg_of)) {
                ([_, Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_)], Some(Arg::Field(f))) => {
                    Some(Arg::Mod(f, a[1].clone()))
                }
                _ => None,
            };
        }
    }
    arg_of(v)
}

/// A `$push` / `$addToSet` argument: [`arg_of`], or an object of fields.
fn collect_arg_of(v: &Bson) -> Option<Arg> {
    match v {
        Bson::Document(d) if !d.is_empty() && !d.keys().any(|k| k.starts_with('$')) => {
            let children: Option<Vec<(String, String)>> = d
                .iter()
                .map(|(k, v)| match arg_of(v)? {
                    Arg::Field(f) => Some((k.clone(), f)),
                    _ => None,
                })
                .collect();
            Some(Arg::Obj(children?))
        }
        other => arg_of(other),
    }
}

pub(super) fn arg_of(v: &Bson) -> Option<Arg> {
    match v {
        Bson::String(s) if s == "$$ROOT" || s == "$$CURRENT" => Some(Arg::Root),
        Bson::String(s) if s.starts_with("$$") => None,
        Bson::String(s) if s.starts_with('$') => {
            let parts: Vec<String> = s[1..].split('.').map(str::to_string).collect();
            if parts.iter().any(String::is_empty) {
                return None;
            }
            Some(if parts.len() == 1 {
                Arg::Field(parts.into_iter().next()?)
            } else {
                Arg::Path(parts)
            })
        }
        // `$const` is how a desugared stage (`$count`) writes a literal.
        Bson::Document(d) if d.len() == 1 => match d.get("$literal").or_else(|| d.get("$const")) {
            Some(lit) if is_scalar(lit) => Some(Arg::Const(lit.clone())),
            _ => None,
        },
        other if is_scalar(other) => Some(Arg::Const(other.clone())),
        _ => None,
    }
}

/// The constants printed and compared here: no containers, no types whose
/// constant text is not reproduced.
fn is_scalar(v: &Bson) -> bool {
    matches!(
        v,
        Bson::Null | Bson::Boolean(_) | Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_)
    ) || matches!(v, Bson::String(s) if !s.starts_with('$') && !s.contains('`'))
}

/// The `_id` of the group.
enum Id {
    One(Arg),
    Object(Vec<(String, Arg)>),
}

/// One accumulator of the spec.
struct Acc {
    name: String,
    op: String,
    arg: Option<Arg>,
}

fn parse(group: &Document) -> Option<(Id, Vec<Acc>)> {
    let id = match group.get("_id")? {
        Bson::Document(d) if !d.keys().any(|k| k.starts_with('$')) => {
            if d.is_empty() {
                return None;
            }
            let children: Option<Vec<(String, Arg)>> = d
                .iter()
                .map(|(k, v)| Some((k.clone(), id_arg_of(v)?)))
                .collect();
            let children = children?;
            // An object of constants is folded into one constant before
            // SBE sees it.
            if children.iter().all(|(_, a)| matches!(a, Arg::Const(_))) {
                return None;
            }
            Id::Object(children)
        }
        other => Id::One(id_arg_of(other)?),
    };
    let mut accs = Vec::new();
    for (name, spec) in group {
        if name == "_id" {
            continue;
        }
        let Bson::Document(spec) = spec else {
            return None;
        };
        let (op, value) = spec.iter().next().filter(|_| spec.len() == 1)?;
        let arg = match op.as_str() {
            "$count" => match value {
                Bson::Document(d) if d.is_empty() => None,
                _ => return None,
            },
            "$sum" | "$avg" | "$first" | "$last" | "$min" | "$max" | "$push" | "$addToSet" => {
                let a = if matches!(op.as_str(), "$push" | "$addToSet") {
                    collect_arg_of(value)?
                } else {
                    arg_of(value)?
                };
                let numeric = matches!(
                    &a,
                    Arg::Const(Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_))
                );
                if matches!(a, Arg::Const(_)) && !(op == "$sum" && numeric) {
                    return None;
                }
                Some(a)
            }
            _ => return None,
        };
        accs.push(Acc {
            name: name.clone(),
            op: op.clone(),
            arg,
        });
    }
    Some((id, accs))
}

/// The slot counter (`IdGenerator`: the first id is 1).
pub(super) struct Slots(pub(super) Slot);

impl Slots {
    pub(super) fn next(&mut self) -> Slot {
        self.0 += 1;
        self.0
    }
}

/// `count()` is `$sum` of the int32 constant 1 (and `{$count: {}}`).
fn is_count(acc: &Acc) -> bool {
    acc.op == "$count" || matches!(acc.arg, Some(Arg::Const(Bson::Int32(1))))
}

/// The query in front of the group: its filter (the `parsedQuery`, and
/// the program built from it) and its paging (0: none).
pub(crate) struct Front {
    pub parsed: Document,
    pub filter: Option<Filter>,
    pub skip: i64,
    pub limit: i64,
    /// A `$skip` took every document the `$limit` ahead of it passed: the
    /// query has a limit, of 0 (`limit` is 0 for none otherwise).
    pub spent: bool,
    /// The query is a `COUNT_SCAN` of an index rather than a collection
    /// scan (RM-072): a group that reads no field over an index scan whose
    /// documents need no fetch.
    pub seek: Option<Seek>,
    /// The query is a `CLUSTERED_IXSCAN` of a clustered collection between
    /// two `_id`s (RM-820): `buildCollScan` bounds the scan by the two
    /// RecordIds, and `parsed` / `filter` are what the range left.
    pub range: Option<crate::explain::node::RidRange>,
}

/// A `COUNT_SCAN` as `buildCountScan` builds it: an `ixseek` between two
/// KeyStrings of a single-field index.
#[derive(Clone)]
pub(crate) struct Seek {
    /// The seek keys, with their discriminators.
    pub low: Vec<u8>,
    pub high: Vec<u8>,
    /// The index's keys and the direction it is read in.
    pub keys: IndexKeys,
    pub index: String,
    /// The index's key pattern, as the plan's environment prints it.
    pub key_pattern: String,
    /// The `COUNT_SCAN` (or, under a fetch or of several points, `IXSCAN`)
    /// node of `queryPlan`,
    /// less its stage and node id.
    pub described: Document,
    /// The filter of the `FETCH` over the index scan, when the documents
    /// are fetched (RM-695): `None` for a `COUNT_SCAN`.
    pub fetch_filter: Option<Document>,
    /// The documents are fetched (a `FETCH` over the `IXSCAN`, with or
    /// without a filter of its own): `false` for a `COUNT_SCAN` and for a
    /// bare `IXSCAN` of several points.
    pub fetched: bool,
    /// For a `find` (RM-543), whether its skip is planned under the
    /// `FETCH`, over the `IXSCAN` (a `FETCH` with no filter); `None` for
    /// a group's query, whose paging is not built over a fetch. A covered
    /// `find`'s, which fetches nothing, is always under its projection.
    pub skip_under: Option<bool>,
    /// Every interval's low and high seek keys, in the index's order:
    /// `low` / `high` alone, or several points (RM-831, RM-862).
    pub intervals: Vec<(Vec<u8>, Vec<u8>)>,
    /// The bounds of an index scan that is not a seek of each interval
    /// (RM-861): `[MaxKey, 1), (1, MinKey]` of `$ne`, an `ixscan_generic`
    /// over them, as `IndexBounds::toString` prints them.
    pub generic: Option<(String, super::bounds_checker::GenericBounds)>,
    /// The query has a collation, the index's (RM-1087): a seek of several
    /// intervals takes the collator's slot with its interval slots.
    pub collated: bool,
}

impl Front {
    /// The query has a limit: a spent one is a limit of 0.
    pub(super) fn limited(&self) -> bool {
        self.limit > 0 || self.spent
    }

    /// How many query solution nodes the query makes: the scan, then a
    /// SKIP and a LIMIT when it has them.
    pub(super) fn nodes(&self) -> u32 {
        let fetched = self.seek.as_ref().is_some_and(|s| s.fetched);
        1 + u32::from(fetched) + u32::from(self.skip > 0) + u32::from(self.limited())
    }
}

/// The query's SBE stages, as `buildCollScan` and `buildLimitSkip` build
/// them: what they are, the slots they took and the query solution they
/// were built from.
pub(super) struct Scanned {
    pub root: Stage,
    /// The scanned document's slot.
    pub record: Slot,
    /// The top-level fields the scan reads into slots.
    pub fields: Vec<(String, Slot)>,
    /// The constants the plan's environment binds: each `$in`'s list, the
    /// skip's and the limit's amounts, as the environment prints them.
    pub env: Vec<(Slot, String)>,
    pub query_plan: Document,
    /// The slot of the collator a string comparison in the filter took
    /// (RM-1087).
    pub collator: Option<Slot>,
}

/// The filter a collection scan holds: the `parsedQuery` without the
/// `$_internalExpr*` twins the optimizer derives from an `$expr`, which only
/// bound an index scan.
fn scan_filter(parsed: &Document) -> Document {
    let Some(Bson::Array(clauses)) = parsed.get("$and").filter(|_| parsed.len() == 1) else {
        return parsed.clone();
    };
    let twin = |c: &Bson| {
        c.as_document()
            .and_then(|d| d.iter().next().filter(|_| d.len() == 1))
            .and_then(|(_, cond)| cond.as_document())
            .and_then(|cond| cond.keys().next())
            .is_some_and(|op| op.starts_with("$_internalExpr"))
    };
    if !clauses.iter().any(twin) {
        return parsed.clone();
    }
    let kept: Vec<Bson> = clauses.iter().filter(|c| !twin(c)).cloned().collect();
    doc! { "$and": kept }
}

/// The collection scan of the collection whose UUID is `uuid`, reading
/// `fields` and then the filter's, with the filter, skip and limit of
/// `front`. Slots come from `slots` in the builder's order: a skip's
/// constant when a limit sits directly over it, the record and record id,
/// the field slots, then the limit's or lone skip's constant.
pub(super) fn scan(
    front: &Front,
    uuid: &str,
    fields: BTreeSet<String>,
    slots: &mut Slots,
) -> Option<Scanned> {
    let (skip, limit) = (front.skip.max(0), front.limit.max(0));
    let limited = front.limited();
    if let Some(seek) = front.seek.as_ref().filter(|s| s.fetched) {
        return fetch_scan(front, seek, uuid, fields, slots);
    }
    if let Some(seek) = &front.seek {
        let paged = skip > 0 || limited;
        // A paged scan of a group that reads no field is a bare `IXSCAN`
        // under its `SKIP` and `LIMIT`, one key per entry (RM-10022; a
        // generic scan and a multikey index are not built paged).
        if front.filter.is_some()
            || (paged
                && (seek.generic.is_some()
                    || seek.keys.multikey
                    // Fields are read from the keys (a covered scan) with
                    // a skip alone, its limit over the projection.
                    || (!fields.is_empty() && limited)))
        {
            return None;
        }
        // Fields an index scan with no fetch gives: the group's
        // dependency projection is a `PROJECTION_COVERED` over it
        // (RM-071); with none, the scan is a `COUNT_SCAN` below.
        if !fields.is_empty() {
            return covered_scan(seek, uuid, fields, slots, skip);
        }
        // A skip with a limit directly over it takes its constant first.
        let merged_skip = (skip > 0 && limited).then(|| slots.next());
        let several = interval_slots(seek, slots);
        let record_id = slots.next();
        // A `COUNT_SCAN` reads one interval; several stay an
        // `IXSCAN` (RM-862), and so does a paged scan, which no
        // `COUNT_SCAN` serves (RM-10022).
        let stage = if several.is_some() || seek.generic.is_some() || paged {
            "IXSCAN"
        } else {
            "COUNT_SCAN"
        };
        let mut query_plan = doc! { "stage": stage, "planNodeId": 1 };
        query_plan.extend(seek.described.clone());
        let mut env = Vec::new();
        let root = index_seeks(seek, uuid, several, record_id, None, vec![], &mut env);
        let (root, query_plan) = if paged {
            let mut query_plan = query_plan;
            if skip > 0 {
                query_plan = doc! {
                    "stage": "SKIP",
                    "planNodeId": 2,
                    "skipAmount": super::number(skip),
                    "inputStage": query_plan,
                };
            }
            if limited {
                query_plan = doc! {
                    "stage": "LIMIT",
                    "planNodeId": front.nodes() as i32,
                    "limitAmount": super::number(limit),
                    "inputStage": query_plan,
                };
            }
            let skip_at = (skip > 0).then(|| (merged_skip.unwrap_or_else(|| slots.next()), skip));
            let limit_at = limited.then(|| (slots.next(), limit));
            env.extend(skip_at.map(|(s, n)| (s, n.to_string())));
            env.extend(limit_at.map(|(s, n)| (s, n.to_string())));
            env.sort();
            let root = Stage::LimitSkip {
                node: front.nodes(),
                limit: limit_at,
                skip: skip_at,
                input: Box::new(root),
            };
            (root, query_plan)
        } else {
            (root, query_plan)
        };
        // A multikey index returns a document once for each of its keys
        // between the ends, counted once (measured 8.2.11, RM-1018).
        let root = if seek.keys.multikey {
            Stage::UniqueRoaring {
                node: 1,
                slot: record_id,
                input: Box::new(root),
            }
        } else {
            root
        };
        return Some(Scanned {
            root,
            // No record is read: nothing may ask for `$$ROOT`.
            record: 0,
            fields: vec![],
            env,
            query_plan,
            collator: None,
        });
    }
    let front_nodes = front.nodes();
    // A clustered range's two RecordId constants take the first slots
    // (measured, mongod 8.2.11, a lone `$skip` too); a skip and a limit
    // together were not measured.
    let bounded = match &front.range {
        Some(r) if skip == 0 || !limited => Some((slots.next(), slots.next(), r)),
        Some(_) => return None,
        None => None,
    };
    let merged_skip = (skip > 0 && limited).then(|| slots.next());
    let record = slots.next();
    let record_id = slots.next();
    let mut names: Vec<String> = fields.into_iter().collect();
    // A ranged scan's filter reads its fields from the record (measured,
    // mongod 8.2.11: `getField(s3, "x")`, no scan field).
    if let Some(f) = front.filter.as_ref().filter(|_| bounded.is_none()) {
        for name in f.fields() {
            if !names.contains(&name) {
                names.push(name);
            }
        }
    }
    let scan_fields: Vec<(String, Slot)> = names.into_iter().map(|f| (f, slots.next())).collect();
    let field_slot = |f: &str| scan_fields.iter().find(|(n, _)| n == f).map(|(_, s)| *s);
    let mut root = Stage::Scan {
        forward: true,
        node: 1,
        record,
        record_id,
        fields: scan_fields.clone(),
        uuid: uuid.to_string(),
        range: bounded.map(|(lo, hi, r)| (lo, hi, r.clone())),
    };
    let mut env: Vec<(Slot, String)> = Vec::new();
    if let Some((lo, hi, r)) = bounded {
        env.push((lo, super::print::record_id(&r.min)?));
        env.push((hi, super::print::record_id(&r.max)?));
    }
    let mut collator = None;
    if let Some(f) = &front.filter {
        let predicate = if bounded.is_some() {
            f.program_from_record(record, &mut || slots.next())?
        } else {
            f.program(Some(record), &field_slot, &mut || slots.next())?
        };
        collator = predicate.collator();
        // Under a collation the filter takes the collator's slot whatever
        // it compares, after its own slots and before a skip's or a
        // limit's constant (measured 8.2.11, RM-1087).
        if f.is_collated() && collator.is_none() {
            collator = Some(slots.next());
        }
        for (slot, values) in predicate.in_lists() {
            env.push((slot, super::print::in_list(&values)?));
        }
        root = Stage::Filter {
            node: 1,
            predicate,
            input: Box::new(root),
        };
    }
    let mut query_plan = doc! {
        "stage": if bounded.is_some() { "CLUSTERED_IXSCAN" } else { "COLLSCAN" },
        "planNodeId": 1,
        "filter": scan_filter(&front.parsed),
        "direction": "forward",
    };
    if let Some((_, _, r)) = bounded {
        query_plan.insert("minRecord", r.keyed.key(&r.min));
        query_plan.insert("maxRecord", r.keyed.key(&r.max));
    }
    if skip > 0 {
        query_plan = doc! {
            "stage": "SKIP",
            "planNodeId": 2,
            "skipAmount": super::number(skip),
            "inputStage": query_plan,
        };
    }
    if limited {
        query_plan = doc! {
            "stage": "LIMIT",
            "planNodeId": front_nodes as i32,
            "limitAmount": super::number(limit),
            "inputStage": query_plan,
        };
    }
    if skip > 0 || limited {
        let skip_slot = (skip > 0).then(|| merged_skip.unwrap_or_else(|| slots.next()));
        let limit_slot = limited.then(|| slots.next());
        let skip_at = skip_slot.map(|s| (s, skip));
        let limit_at = limit_slot.map(|s| (s, limit));
        env.extend(skip_at.map(|(s, n)| (s, n.to_string())));
        env.extend(limit_at.map(|(s, n)| (s, n.to_string())));
        env.sort();
        root = Stage::LimitSkip {
            node: front_nodes,
            limit: limit_at,
            skip: skip_at,
            input: Box::new(root),
        };
    }
    Some(Scanned {
        root,
        record,
        fields: scan_fields,
        env,
        query_plan,
        collator,
    })
}

/// The index scan of `seek` whose keys hold every one of `fields`, under
/// the `PROJECTION_COVERED` a group over them gets from the dependency
/// pushdown (`transformBy` the fields, then `_id: false`): the `ixseek`
/// reads each field's key column into a slot, in the key's order, the
/// record id first (measured 8.2.11, 2026-12-14: `{b: {$gt: 1}}` then
/// `{$group: {_id: "$a"}}` over `{b: 1, a: 1}` is `ixseek ... s1 none none
/// [s2 = 1]`). A filter the scan checks, or a multikey index, is not
/// built.
fn covered_scan(
    seek: &Seek,
    uuid: &str,
    fields: BTreeSet<String>,
    slots: &mut Slots,
    skip: i64,
) -> Option<Scanned> {
    if seek.fetched || seek.keys.multikey || seek.fetch_filter.is_some() || fields.contains("_id") {
        return None;
    }
    if !fields
        .iter()
        .all(|f| seek.keys.fields.iter().any(|(k, _)| k == f))
    {
        return None;
    }
    let several = interval_slots(seek, slots);
    let record_id = slots.next();
    let mut columns = Vec::new();
    let mut scan_fields = Vec::new();
    for (at, (name, _)) in seek.keys.fields.iter().enumerate() {
        if fields.contains(name) {
            let s = slots.next();
            columns.push((at, s));
            scan_fields.push((name.clone(), s));
        }
    }
    let mut env = Vec::new();
    let root = index_seeks(seek, uuid, several, record_id, None, columns, &mut env);
    let mut ixscan = doc! { "stage": "IXSCAN", "planNodeId": 1 };
    ixscan.extend(seek.described.clone());
    let mut transform = Document::new();
    for f in &fields {
        transform.insert(f.clone(), true);
    }
    transform.insert("_id", false);
    // A skip is under the projection, over the scan (RM-10022).
    let (root, ixscan) = if skip > 0 {
        let slot = slots.next();
        env.push((slot, skip.to_string()));
        env.sort();
        let root = Stage::LimitSkip {
            node: 2,
            limit: None,
            skip: Some((slot, skip)),
            input: Box::new(root),
        };
        let plan = doc! {
            "stage": "SKIP",
            "planNodeId": 2,
            "skipAmount": super::number(skip),
            "inputStage": ixscan,
        };
        (root, plan)
    } else {
        (root, ixscan)
    };
    Some(Scanned {
        root,
        record: 0,
        fields: scan_fields,
        env,
        query_plan: doc! {
            "stage": "PROJECTION_COVERED",
            "planNodeId": if skip > 0 { 3 } else { 2 },
            "transformBy": transform,
            "inputStage": ixscan,
        },
        collator: None,
    })
}

/// The slots of several intervals: the array's, the `unwind`'s two and
/// the two ends'.
pub(super) type IntervalSlots = (Slot, Slot, Slot, Slot, Slot);

/// Several intervals (RM-831): `buildIndexScan` puts their seek keys in an
/// environment array that an `unwind` of a `limit 1` `coscan` reads one at
/// a time, the `ixseek` taking each one's ends from slots. The array and
/// the unwind's slots come first; one interval takes none.
pub(super) fn interval_slots(seek: &Seek, slots: &mut Slots) -> Option<IntervalSlots> {
    interval_slots_with(seek, slots).map(|(several, _)| several)
}

/// [`interval_slots`], and the collator's slot when the query is collated:
/// taken right after the unwind's, ahead of the two ends' (measured 8.2.11,
/// RM-1087).
pub(super) fn interval_slots_with(
    seek: &Seek,
    slots: &mut Slots,
) -> Option<(IntervalSlots, Option<Slot>)> {
    (seek.intervals.len() > 1 && seek.generic.is_none()).then(|| {
        let (array, out, index) = (slots.next(), slots.next(), slots.next());
        let collator = seek.collated.then(|| slots.next());
        let (low, high) = (slots.next(), slots.next());
        ((array, out, index, low, high), collator)
    })
}

/// The index scan of `seek`, node 1: an `ixseek` of its one interval, or
/// an `nlj` of one over each of `several`, whose array goes in `env`. It
/// reads each entry into `record_id`, `fetch` (its key, snapshot id and
/// index ident, under a fetch) and `columns` (its key's fields, under a
/// covered projection).
pub(super) fn index_seeks(
    seek: &Seek,
    uuid: &str,
    several: Option<IntervalSlots>,
    record_id: Slot,
    fetch: Option<(Slot, Slot, Slot)>,
    columns: Vec<(usize, Slot)>,
    env: &mut Vec<(Slot, String)>,
) -> Stage {
    if let Some((bounds, checker)) = &seek.generic {
        return Stage::IxScanGeneric {
            node: 1,
            record_id,
            bounds: bounds.clone(),
            keys: seek.keys.clone(),
            checker: std::sync::Arc::new(checker.clone()),
            index: seek.index.clone(),
            uuid: uuid.to_string(),
            fetch,
            columns,
        };
    }
    match several {
        None => Stage::IxSeek {
            node: 1,
            record_id,
            low: seek.low.clone(),
            high: seek.high.clone(),
            keys: seek.keys.clone(),
            index: seek.index.clone(),
            uuid: uuid.to_string(),
            fetch,
            columns,
        },
        Some((array, out, index, low, high)) => {
            env.push((array, super::print::seek_intervals(&seek.intervals)));
            let get = |name: &str| {
                Expr::func(
                    "getField",
                    vec![
                        Expr::Slot(out),
                        Expr::Const(Some(Bson::String(name.into()))),
                    ],
                )
            };
            let bounds = Stage::Project {
                node: 1,
                binds: vec![(low, get("l")), (high, get("h"))],
                input: Box::new(Stage::Unwind {
                    node: 1,
                    input_slot: array,
                    out,
                    index,
                    preserve: false,
                    input: Box::new(Stage::LimitLit {
                        node: 1,
                        limit: 1,
                        input: Box::new(Stage::Coscan { node: 1 }),
                    }),
                }),
            };
            Stage::Nlj {
                node: 1,
                projects: vec![],
                correlated: vec![low, high],
                outer: Box::new(bounds),
                inner: Box::new(Stage::IxSeekBounds {
                    node: 1,
                    low,
                    high,
                    record_id,
                    fetch,
                    columns,
                    index: seek.index.clone(),
                    uuid: uuid.to_string(),
                    local: Some(std::sync::Arc::new(super::stage::LocalSeeks {
                        keys: seek.keys.clone(),
                        intervals: seek.intervals.clone(),
                    })),
                }),
            }
        }
    }
}

/// A `FETCH` with a filter over an `IXSCAN`, as `buildFetch` over
/// `buildIndexScan` builds it for a group that reads no field (RM-695):
/// an `nlj` whose outer `ixseek` reads each entry's record id, key,
/// snapshot id and index ident into slots, correlated into a `limit 1`
/// `seek` of the document that reads the filter's fields, under the
/// `filter`. Slots in the builder's order: record id, index ident, key,
/// snapshot id, the key pattern (an environment constant), then the
/// seek's record and record id and its fields.
fn fetch_scan(
    front: &Front,
    seek: &Seek,
    uuid: &str,
    fields: BTreeSet<String>,
    slots: &mut Slots,
) -> Option<Scanned> {
    // A `FETCH` with no filter of its own (an index-served `find`,
    // RM-543) has no `filter` stage over its `nlj`.
    let f = front.filter.as_ref();
    if f.is_none() && seek.fetch_filter.is_some() {
        return None;
    }
    // Only a `find`'s projection or sort has the seek read fields (RM-543):
    // theirs, in name order, then the filter's (measured 8.2.11,
    // 2026-11-30).
    if !fields.is_empty() && seek.skip_under.is_none() {
        return None;
    }
    // A skip and a limit (RM-543), as `buildLimitSkip` builds them: a skip
    // under the `FETCH` is a `limitskip none` over the index scan, its
    // constant taken after the key pattern's; over it, a skip with a limit
    // directly over it takes the first slot, and a limit or a lone skip the
    // last (measured 8.2.11, 2026-11-29).
    let (skip, limit) = (front.skip.max(0), front.limit.max(0));
    let limited = front.limited();
    if (skip > 0 || limited) && seek.skip_under.is_none() {
        return None;
    }
    let under = seek.skip_under == Some(true) && skip > 0;
    let merged = !under && skip > 0 && limited;
    if merged && seek.intervals.len() > 1 {
        // Not measured.
        return None;
    }
    let merged_skip = merged.then(|| slots.next());
    let (several, collator) = match interval_slots_with(seek, slots) {
        Some((several, collator)) => (Some(several), collator),
        None => (None, None),
    };
    // A seek of several intervals under a collation with a filter of its
    // own is not measured.
    if collator.is_some() && f.is_some() {
        return None;
    }
    let record_id = slots.next();
    let ident = slots.next();
    let key = slots.next();
    let snapshot = slots.next();
    let key_pattern = slots.next();
    let under_skip = under.then(|| slots.next());
    let record = slots.next();
    let fetched_id = slots.next();
    let mut names: Vec<String> = fields.into_iter().collect();
    for name in f.map(|f| f.fields()).unwrap_or_default() {
        if !names.contains(&name) {
            names.push(name);
        }
    }
    let scan_fields: Vec<(String, Slot)> = names.into_iter().map(|n| (n, slots.next())).collect();
    let field_slot = |n: &str| scan_fields.iter().find(|(m, _)| m == n).map(|(_, s)| *s);
    let predicate = match f {
        Some(f) => Some(f.program(None, &field_slot, &mut || slots.next())?),
        None => None,
    };
    // Under a collation the filter's collator slot, or else one taken
    // before the paging's constants (measured 8.2.11, RM-1087).
    let mut collator = collator;
    if let Some(p) = &predicate {
        collator = collator.or_else(|| p.collator());
        if f.is_some_and(Filter::is_collated) && collator.is_none() {
            collator = Some(slots.next());
        }
    }
    let mut env: Vec<(Slot, String)> = vec![(key_pattern, seek.key_pattern.clone())];
    for (slot, values) in predicate.iter().flat_map(|p| p.in_lists()) {
        env.push((slot, super::print::in_list(&values)?));
    }
    let fetch = Some((key, snapshot, ident));
    let outer = index_seeks(seek, uuid, several, record_id, fetch, vec![], &mut env);
    // A multikey index returns a document once for each of its keys
    // between the ends (measured 8.2.11, RM-827).
    let outer = if seek.keys.multikey {
        Stage::UniqueRoaring {
            node: 1,
            slot: record_id,
            input: Box::new(outer),
        }
    } else {
        outer
    };
    let outer = match under_skip {
        Some(slot) => {
            env.push((slot, skip.to_string()));
            Stage::LimitSkip {
                node: 2,
                limit: None,
                skip: Some((slot, skip)),
                input: Box::new(outer),
            }
        }
        None => outer,
    };
    let fetch_node = if under { 3 } else { 2 };
    let inner = Stage::LimitLit {
        node: fetch_node,
        limit: 1,
        input: Box::new(Stage::Seek {
            node: fetch_node,
            seek_record_id: record_id,
            record,
            record_id: fetched_id,
            snapshot,
            ident,
            key,
            key_pattern,
            fields: scan_fields.clone(),
            uuid: uuid.to_string(),
        }),
    };
    let nlj = Stage::Nlj {
        node: fetch_node,
        projects: vec![],
        correlated: vec![record_id, snapshot, ident, key, key_pattern],
        outer: Box::new(outer),
        inner: Box::new(inner),
    };
    let mut root = match predicate {
        Some(predicate) => Stage::Filter {
            node: fetch_node,
            predicate,
            input: Box::new(nlj),
        },
        None => nlj,
    };
    if seek.collated && collator.is_none() && ((skip > 0 && !under) || limited) {
        collator = Some(slots.next());
    }
    let over_skip = (skip > 0 && !under).then(|| merged_skip.unwrap_or_else(|| slots.next()));
    let over_limit = limited.then(|| slots.next());
    let skip_at = over_skip.map(|s| (s, skip));
    let limit_at = over_limit.map(|s| (s, limit));
    env.extend(skip_at.map(|(s, n)| (s, n.to_string())));
    env.extend(limit_at.map(|(s, n)| (s, n.to_string())));
    env.sort();
    if skip_at.is_some() || limit_at.is_some() {
        root = Stage::LimitSkip {
            node: front.nodes(),
            limit: limit_at,
            skip: skip_at,
            input: Box::new(root),
        };
    }
    let mut ixscan = doc! { "stage": "IXSCAN", "planNodeId": 1 };
    ixscan.extend(seek.described.clone());
    if under {
        ixscan = doc! {
            "stage": "SKIP",
            "planNodeId": 2,
            "skipAmount": super::number(skip),
            "inputStage": ixscan,
        };
    }
    let mut query_plan = doc! { "stage": "FETCH", "planNodeId": fetch_node as i32 };
    if let Some(filter) = &seek.fetch_filter {
        query_plan.insert("filter", filter.clone());
    }
    query_plan.insert("inputStage", ixscan);
    if skip > 0 && !under {
        query_plan = doc! {
            "stage": "SKIP",
            "planNodeId": fetch_node as i32 + 1,
            "skipAmount": super::number(skip),
            "inputStage": query_plan,
        };
    }
    if limited {
        query_plan = doc! {
            "stage": "LIMIT",
            "planNodeId": front.nodes() as i32,
            "limitAmount": super::number(limit),
            "inputStage": query_plan,
        };
    }
    Some(Scanned {
        root,
        record,
        fields: scan_fields,
        env,
        query_plan,
        collator,
    })
}

/// The scan under a limit with the group's dependency projection between
/// them (`PROJECTION_SIMPLE` of `fields`, sorted, `_id` excluded): the
/// projection sits over the scan and its skip, and the limit over the
/// projection, so the skip and the limit are two stages, `limitskip none`
/// and `limit`, their constants taken in that order after the scan's field
/// slots. The projection builds no SBE stage: the scan's field slots are
/// what it keeps (measured 8.2.11).
fn projected_scan(
    front: &Front,
    uuid: &str,
    fields: BTreeSet<String>,
    slots: &mut Slots,
) -> Option<Scanned> {
    // Over a fetch of an index scan (RM-10022) the skip is planned under
    // the `FETCH`, and the projection is not a stage of the slot plan
    // either; a covered scan has no fetch to project over.
    if fields.contains("_id") {
        return None;
    }
    // A covered scan has its own `PROJECTION_COVERED` under the limit.
    let covered = front.seek.as_ref().is_some_and(|s| !s.fetched);
    let under = Front {
        range: None,
        parsed: front.parsed.clone(),
        filter: front.filter.clone(),
        skip: front.skip,
        limit: 0,
        spent: false,
        seek: front.seek.clone(),
    };
    let mut transform = Document::new();
    for f in &fields {
        transform.insert(f.clone(), true);
    }
    transform.insert("_id", false);
    let mut scanned = scan(&under, uuid, fields, slots)?;
    let projection_node = under.nodes() + 1;
    let limit_node = projection_node + 1;
    let limit = front.limit;
    let limit_slot = slots.next();
    scanned.env.push((limit_slot, limit.to_string()));
    scanned.env.sort();
    scanned.root = Stage::LimitSkip {
        node: limit_node,
        limit: Some((limit_slot, limit)),
        skip: None,
        input: Box::new(scanned.root),
    };
    let below = if covered {
        scanned.query_plan
    } else {
        doc! {
            "stage": "PROJECTION_SIMPLE",
            "planNodeId": projection_node as i32,
            "transformBy": transform,
            "inputStage": scanned.query_plan,
        }
    };
    scanned.query_plan = doc! {
        "stage": "LIMIT",
        "planNodeId": limit_node as i32,
        "limitAmount": super::number(limit),
        "inputStage": below,
    };
    Some(scanned)
}

/// The plan for `group` over `front`; `sort`: the query sorts on those keys
/// (fields, `true`: descending) and pages the result (RM-10022), a blocking
/// `SORT` the group reads from.
pub(super) fn build(
    group: &Document,
    uuid: &str,
    last: bool,
    front: &Front,
    sort: Option<&[(String, bool)]>,
) -> Option<Plan> {
    build_with(group, uuid, last, front, sort, false, None)
}

/// [`build`], with `nothing`: a join and a `$group` behind this one read a
/// field its groups lack, which the plan asks of them as its shared
/// `Nothing` environment slot, taken just before the groups' object
/// (measured 8.2.11, RM-10084).
/// `covering` is a `$project` in front of the group that an index scan
/// without a fetch covers: the plan is a `PROJECTION_COVERED` of the
/// projection's fields, every one a slot of the scan, and a field the
/// group reads that the projection drops is a `Nothing` slot taken after
/// them (measured 8.2.11, RM-10084).
pub(super) fn build_with(
    group: &Document,
    uuid: &str,
    last: bool,
    front: &Front,
    sort: Option<&[(String, bool)]>,
    nothing: bool,
    covering: Option<&Document>,
) -> Option<Plan> {
    let (id, accs) = parse(group)?;
    let mut args: Vec<&Arg> = match &id {
        Id::One(a) => vec![a],
        Id::Object(children) => children.iter().map(|(_, a)| a).collect(),
    };
    args.extend(accs.iter().filter_map(|a| a.arg.as_ref()));
    let taken: u32 = args.iter().map(|a| builder_frames(a)).sum();
    // A switch reads what its cases compare.
    let args: Vec<&Arg> = args.into_iter().flat_map(operands).collect();
    let paths: HashSet<&Vec<String>> = args
        .iter()
        .filter_map(|a| match a {
            Arg::Path(p) => Some(p),
            _ => None,
        })
        .collect();
    if paths.len() > 1 {
        return None;
    }
    let fields: BTreeSet<String> = args
        .iter()
        .flat_map(|a| match a {
            Arg::Field(f) | Arg::Mod(f, _) => vec![f.clone()],
            Arg::Expr(node) => {
                let mut f = Vec::new();
                node.fields(&mut f);
                f
            }
            Arg::Path(p) => vec![p[0].clone()],
            Arg::Obj(children) => children.iter().map(|(_, f)| f.clone()).collect(),
            _ => vec![],
        })
        .collect();
    let whole_document = args.iter().any(|a| matches!(a, Arg::Root));
    let projected = !fields.is_empty() && !whole_document;
    // Under paging, a dotted path's projection is a `PROJECTION_DEFAULT`
    // that builds a `makeBsonObj` stage, not built here.
    if projected && (front.skip > 0 || front.limited()) && !paths.is_empty() {
        return None;
    }
    // The query's nodes: the scan, then a SKIP, the dependency projection
    // pushdown puts under the group when it needs a finite set of fields,
    // and a LIMIT. The projection of top-level fields builds no SBE stage.
    let mut slots = Slots(0);
    let mut dropped: Option<Slot> = None;
    let (node, scanned) = match (sort, covering) {
        (None, Some(projection)) => {
            let seek = front.seek.as_ref().filter(|s| !s.fetched)?;
            if whole_document
                || !paths.is_empty()
                || front.filter.is_some()
                || front.skip > 0
                || front.limited()
            {
                return None;
            }
            let mut kept = BTreeSet::new();
            for (k, v) in projection {
                if k == "_id" {
                    if !matches!(v, Bson::Boolean(false) | Bson::Int32(0) | Bson::Int64(0)) {
                        return None;
                    }
                } else if matches!(v, Bson::Boolean(true) | Bson::Int32(1) | Bson::Int64(1)) {
                    kept.insert(k.clone());
                } else {
                    return None;
                }
            }
            if kept.is_empty() || fields.contains("_id") {
                return None;
            }
            let mut scanned = covered_scan(seek, uuid, kept.clone(), &mut slots, 0)?;
            if fields.iter().any(|f| !kept.contains(f)) {
                let nothing = slots.next();
                scanned.env.push((nothing, "Nothing (nothing)".to_string()));
                dropped = Some(nothing);
            }
            (front.nodes() + 2, scanned)
        }
        (Some(keys), _) => {
            // A sort whose limit or skip pages it keeps no projection of
            // the group's fields (measured 8.2.11, 2026-12-15); the
            // unpaged one has one under the sort, a node and no stage.
            // A group that reads each document whole and nothing else
            // takes the record through the sort (`sort [s4] [asc] [s1]`),
            // which reads the sort's keys alone (measured 8.2.11,
            // 2026-12-16).
            if (whole_document && !fields.is_empty())
                || !paths.is_empty()
                || fields.contains("_id")
                || front.seek.as_ref().is_some_and(|s| !s.fetched)
                || front.range.is_some()
            {
                return None;
            }
            let (under, scan_fields) = super::find::sorted_for(
                uuid,
                front,
                keys,
                None,
                false,
                &mut slots,
                (!whole_document).then_some(&fields),
            )?;
            // The unpaged sort's projection is a node of the sort's plan.
            let kept = super::find::projects_under_sort(front, keys, &fields);
            let node = under.node + 1 + u32::from(projected && !kept);
            (
                node,
                Scanned {
                    root: under.plan.root,
                    // The slot the sort carries: the record, when the group
                    // reads it whole.
                    record: if whole_document { under.plan.result } else { 0 },
                    fields: scan_fields,
                    env: under.plan.env,
                    query_plan: under.plan.query_plan,
                    collator: None,
                },
            )
        }
        (None, None) => {
            let node: u32 = front.nodes() + 1 + u32::from(projected);
            let scanned = if projected && front.limited() {
                projected_scan(front, uuid, fields, &mut slots)?
            } else {
                scan(front, uuid, fields, &mut slots)?
            };
            (node, scanned)
        }
    };
    let Scanned {
        mut root,
        record,
        fields: scan_fields,
        mut env,
        query_plan,
        ..
    } = scanned;
    let slot_of: HashMap<&str, Slot> = scan_fields
        .iter()
        .rev()
        .map(|(n, s)| (n.as_str(), *s))
        .collect();
    let field_slot = |f: &str| slot_of.get(f).copied().or(dropped);

    // The dotted path: `traverseP` over its top-level field, one lambda per
    // level, framed from 1 + (levels - 1) since generating it took those.
    let mut path_slot = None;
    if let Some(path) = paths.iter().next() {
        let top = field_slot(&path[0])?;
        let first_frame = path.len() as u32 + front.filter.as_ref().map_or(0, Filter::frames);
        let traversal = traverse(Expr::Slot(top), &path[1..], first_frame);
        let s = slots.next();
        path_slot = Some(s);
        root = Stage::Project {
            node,
            binds: vec![(s, traversal)],
            input: Box::new(root),
        };
    }
    let field_expr = |f: &str| field_slot(f).map(Expr::Slot);
    let leaf = |a: &Arg| -> Option<Expr> {
        Some(match a {
            Arg::Switch { .. } => return None,
            Arg::Expr(_) => return None,
            Arg::Root => Expr::Slot(record),
            Arg::Field(f) => Expr::Slot(field_slot(f)?),
            Arg::Path(_) => Expr::Slot(path_slot?),
            Arg::Const(c) => Expr::Const(Some(c.clone())),
            // `$mod`'s program (`ExpressionMod` in `sbe_stage_builder_expression.cpp`).
            Arg::Mod(f, divisor) => {
                let x = Expr::Slot(field_slot(f)?);
                Expr::if_(
                    Expr::fill_empty(
                        Expr::TypeMatch(Box::new(x.clone()), NULLISH_MASK),
                        Expr::Const(Some(Bson::Boolean(true))),
                    ),
                    Expr::null(),
                    Expr::if_(
                        Expr::func("isNumber", vec![x.clone()]),
                        Expr::func("mod", vec![x, Expr::Const(Some(divisor.clone()))]),
                        Expr::func(
                            "fail",
                            vec![
                                Expr::Const(Some(Bson::Int32(7157718))),
                                Expr::Const(Some(Bson::String(
                                    "$mod only supports numeric types".into(),
                                ))),
                            ],
                        ),
                    ),
                )
            }
            Arg::Obj(children) => {
                let mut args = Vec::new();
                for (name, f) in children {
                    args.push(Expr::Const(Some(Bson::String(name.clone()))));
                    args.push(Expr::Slot(field_slot(f)?));
                }
                Expr::func("newObj", args)
            }
        })
    };

    // `ExpressionAdd` and `ExpressionCompare` each take a frame id while the
    // builder walks the expression; the lets that remain after the
    // optimizer are numbered afterwards, from the next (measured 8.2.11:
    // a `$bucket` of two boundaries over a `$add` of a field and a number
    // takes 1 to 8 for its two adds and four comparisons, and its four
    // lets are `l9` to `l12`).
    if taken > 0 && front.filter.is_some() {
        return None;
    }
    let lowered = std::cell::Cell::new(taken + 1);
    let gen = |a: &Arg| compile(a, &leaf, &field_expr, &lowered);
    let mut nothing_slot = None;
    let (root, result) = finish(
        &id,
        &accs,
        &gen,
        root,
        &mut slots,
        node,
        last,
        // The plan has one `Nothing` slot: a covered projection that
        // dropped a field has taken it already.
        (nothing && dropped.is_none()).then_some(&mut nothing_slot),
    )?;
    if let Some(slot) = nothing_slot {
        env.push((slot, "Nothing (nothing)".to_string()));
    }
    Some(Plan {
        root,
        result,
        env,
        query_plan: doc! {
            "stage": "GROUP",
            "planNodeId": node as i32,
            "inputStage": query_plan,
        },
        eof: false,
        collation: None,
    })
}

/// The frame ids a join behind `group` over `front` finds taken: the ones
/// the query's filter and the group's expressions took building the plan
/// (measured 8.2.11, RM-10084).
pub(super) fn frames_taken(group: &Document, front: &Front) -> Option<u32> {
    let (id, accs) = parse(group)?;
    let mut args: Vec<&Arg> = match &id {
        Id::One(a) => vec![a],
        Id::Object(children) => children.iter().map(|(_, a)| a).collect(),
    };
    args.extend(accs.iter().filter_map(|a| a.arg.as_ref()));
    let taken: u32 = args.iter().map(|a| builder_frames(a)).sum();
    // Each `$avg` takes one, for the count it divides by.
    let avgs = accs.iter().filter(|a| a.op == "$avg").count() as u32;
    Some(taken + avgs + front.filter.as_ref().map_or(0, Filter::frames))
}

/// Whether `group` reads each document whole (`$$ROOT` or `$$CURRENT`): the
/// plan then has no dependency projection, and fetches the documents.
pub(super) fn reads_document(group: &Document) -> bool {
    let Some((id, accs)) = parse(group) else {
        return false;
    };
    let mut args: Vec<&Arg> = match &id {
        Id::One(a) => vec![a],
        Id::Object(children) => children.iter().map(|(_, a)| a).collect(),
    };
    args.extend(accs.iter().filter_map(|a| a.arg.as_ref()));
    args.into_iter()
        .flat_map(operands)
        .any(|a| matches!(a, Arg::Root))
}

/// The top-level fields `group` reads, in the order mongod's scan and
/// its `getField`s list them (sorted); `None` when an argument is not a
/// field or a constant, or a field is a path.
pub(super) fn reads(group: &Document) -> Option<BTreeSet<String>> {
    let (id, accs) = parse(group)?;
    let mut args: Vec<&Arg> = match &id {
        Id::One(a) => vec![a],
        Id::Object(children) => children.iter().map(|(_, a)| a).collect(),
    };
    args.extend(accs.iter().filter_map(|a| a.arg.as_ref()));
    let mut fields = BTreeSet::new();
    for a in args {
        match a {
            Arg::Field(f) if !f.contains('.') => {
                fields.insert(f.clone());
            }
            Arg::Const(_) => {}
            _ => return None,
        }
    }
    Some(fields)
}

/// `group` over `plan`, the `$lookup`s it follows (RM-827): the fields
/// the group reads are `getField`s of the joined object, in one project
/// at the last join's node and in sorted order, then the group at the
/// next (measured 8.2.11 for a group on the local field, on other
/// top-level fields and for `$count`; one on the `as` field numbers its
/// slots otherwise and is declined by the caller).
pub(super) fn after(plan: Plan, group: &Document, last: bool) -> Option<Plan> {
    let (id, accs) = parse(group)?;
    let fields = reads(group)?;
    let join = u32::try_from(plan.query_plan.get_i32("planNodeId").ok()?).ok()?;
    let mut slots = Slots(plan.result);
    let mut root = plan.root;
    let mut read: Vec<(String, Slot)> = Vec::new();
    let mut binds = Vec::new();
    for f in fields {
        let s = slots.next();
        binds.push((
            s,
            Expr::func(
                "getField",
                vec![
                    Expr::Slot(plan.result),
                    Expr::Const(Some(Bson::String(f.clone()))),
                ],
            ),
        ));
        read.push((f, s));
    }
    if !binds.is_empty() {
        root = Stage::Project {
            node: join,
            binds,
            input: Box::new(root),
        };
    }
    let by_name: HashMap<&str, Slot> = read.iter().rev().map(|(n, s)| (n.as_str(), *s)).collect();
    let gen = |a: &Arg| -> Option<Expr> {
        match a {
            Arg::Field(f) => by_name.get(f.as_str()).map(|s| Expr::Slot(*s)),
            Arg::Const(c) => Some(Expr::Const(Some(c.clone()))),
            _ => None,
        }
    };
    let node = join + 1;
    let (root, result) = finish(&id, &accs, &gen, root, &mut slots, node, last, None)?;
    Some(Plan {
        root,
        result,
        env: plan.env,
        query_plan: doc! {
            "stage": "GROUP",
            "planNodeId": node as i32,
            "inputStage": plan.query_plan,
        },
        eof: false,
        collation: plan.collation,
    })
}

/// `makeFillEmptyNull`: `e ?: null`, left off an expression that cannot be
/// Nothing (a constant, or a conditional whose every result is one).
fn fill_null(e: Expr) -> Expr {
    if can_be_nothing(&e) {
        Expr::fill_empty(e, Expr::null())
    } else {
        e
    }
}

fn can_be_nothing(e: &Expr) -> bool {
    match e {
        Expr::Const(v) => v.is_none(),
        Expr::Int64(_) => false,
        Expr::If(_, then, otherwise) => can_be_nothing(then) || can_be_nothing(otherwise),
        _ => true,
    }
}

/// The frame ids the builder takes for an argument while it walks it:
/// one for each `ExpressionCompare`, and what the expression of an
/// operand takes (`Node::frames`).
fn builder_frames(a: &Arg) -> u32 {
    fn of_test(t: &Test) -> u32 {
        match t {
            Test::Compare(_, operand, _) => {
                1 + match &**operand {
                    Arg::Expr(n) => n.frames(),
                    _ => 0,
                }
            }
            Test::And(tests) => tests.iter().map(of_test).sum(),
        }
    }
    match a {
        Arg::Switch { branches, .. } => branches.iter().map(|(t, _)| of_test(t)).sum(),
        Arg::Expr(n) => n.frames(),
        _ => 0,
    }
}

/// `generateExpression` for an argument: a switch as the conditional chain
/// mongod's `ExpressionSwitch` visitor builds, an expression by
/// `gen_expression.rs`, anything else by `leaf`. `lowered` is the next
/// frame id of a `let` that stays in the program.
fn compile(
    a: &Arg,
    leaf: &dyn Fn(&Arg) -> Option<Expr>,
    field: &dyn Fn(&str) -> Option<Expr>,
    lowered: &std::cell::Cell<u32>,
) -> Option<Expr> {
    let gen = Gen::new(field);
    let program = match a {
        Arg::Expr(node) => gen.node(node)?.expr,
        Arg::Switch { branches, default } => {
            // The last `else`: the default, or the failure of a `$switch`
            // with none.
            let mut chain = match default {
                Some(d) => Expr::Const(Some(d.clone())),
                None => Expr::func(
                    "fail",
                    vec![
                        Expr::Const(Some(Bson::Int32(7158303))),
                        Expr::Const(Some(Bson::String(
                            "$switch could not find a matching branch for an input, and no default was specified."
                                .into(),
                        ))),
                    ],
                ),
            };
            let mut tests = Vec::with_capacity(branches.len());
            for (test, _) in branches {
                tests.push(compile_test(test, leaf, &gen)?);
            }
            for ((_, then), test) in branches.iter().zip(tests).rev() {
                chain = Expr::if_(test, Expr::Const(Some(then.clone())), chain);
            }
            chain
        }
        other => return leaf(other),
    };
    let (program, next) = finalize(program, lowered.get());
    lowered.set(next);
    Some(program)
}

/// A case: `ExpressionCompare` of a field, a path or an expression with
/// the constant (`Gen::compare`). `$and` is `&&` nested to the right.
fn compile_test(t: &Test, leaf: &dyn Fn(&Arg) -> Option<Expr>, gen: &Gen) -> Option<Expr> {
    match t {
        Test::Compare(cmp, operand, constant) => {
            let x = match &**operand {
                Arg::Expr(node) => gen.node(node)?,
                other => Val::slot(leaf(other)?),
            };
            Some(gen.compare(*cmp, x, constant))
        }
        Test::And(tests) => {
            let mut compiled = Vec::with_capacity(tests.len());
            for t in tests {
                compiled.push(compile_test(t, leaf, gen)?);
            }
            let mut parts = compiled.into_iter().rev();
            let mut chain = parts.next()?;
            for t in parts {
                chain = Expr::bin(BinOp::LogicAnd, t, chain);
            }
            Some(chain)
        }
    }
}

/// The group's accumulators, keys and output object over `root`, each
/// argument generated by `gen`; the stage and the slot of its result.
#[allow(clippy::too_many_arguments)]
fn finish(
    id: &Id,
    accs: &[Acc],
    gen: &dyn Fn(&Arg) -> Option<Expr>,
    mut root: Stage,
    slots: &mut Slots,
    node: u32,
    last: bool,
    nothing: Option<&mut Option<Slot>>,
) -> Option<(Stage, Slot)> {
    // Spill slots, per accumulator in order ($avg takes two).
    let spills: Vec<Vec<Slot>> = accs
        .iter()
        .map(|a| {
            let n = if a.op == "$avg" { 2 } else { 1 };
            (0..n).map(|_| slots.next()).collect()
        })
        .collect();

    // The group keys, and what `_id` is after the group.
    enum IdOut {
        Constant(Expr),
        Key(Slot),
        Object(Vec<(String, Slot)>),
    }
    let mut key_binds: Vec<(Slot, Expr)> = Vec::new();
    let mut keys: Vec<Slot> = Vec::new();
    let id_out = match id {
        Id::One(Arg::Const(c)) => IdOut::Constant(Expr::Const(Some(c.clone()))),
        Id::One(a) => {
            let s = slots.next();
            key_binds.push((s, fill_null(gen(a)?)));
            keys.push(s);
            IdOut::Key(s)
        }
        Id::Object(children) if children.len() == 1 => {
            let (name, a) = &children[0];
            let s = slots.next();
            let e = match a {
                Arg::Const(c) => Expr::Const(Some(c.clone())),
                other => fill_null(gen(other)?),
            };
            key_binds.push((s, e));
            keys.push(s);
            IdOut::Object(vec![(name.clone(), s)])
        }
        Id::Object(children) => {
            let mut out = Vec::new();
            let mut taken = HashSet::new();
            for (name, a) in children {
                let s = match gen(a)? {
                    Expr::Slot(s) => s,
                    constant => {
                        let s = slots.next();
                        key_binds.push((s, constant));
                        s
                    }
                };
                if taken.insert(s) {
                    keys.push(s);
                }
                out.push((name.clone(), s));
            }
            IdOut::Object(out)
        }
    };
    if !key_binds.is_empty() {
        root = Stage::Project {
            node,
            binds: key_binds,
            input: Box::new(root),
        };
    }

    // The accumulators' slots, their programs and merging expressions.
    let mut aggs: Vec<Agg> = Vec::new();
    let mut outputs: Vec<Vec<Slot>> = Vec::new();
    for (acc, spill) in accs.iter().zip(&spills) {
        let x = match &acc.arg {
            Some(a) => Some(gen(a)?),
            None => None,
        };
        let mut mine = Vec::new();
        let mut push = |func: AggFn, arg: Option<Expr>, spill: Slot, merging: Expr| {
            let slot = slots.next();
            mine.push(slot);
            aggs.push(Agg {
                slot,
                func,
                arg,
                spill,
                merging,
            });
        };
        let p = |i: usize| Expr::Slot(spill[i]);
        if is_count(acc) {
            push(AggFn::Count, None, spill[0], Expr::func("sum", vec![p(0)]));
        } else {
            let x = x?;
            match acc.op.as_str() {
                "$sum" => push(
                    AggFn::DoubleDoubleSum,
                    Some(x),
                    spill[0],
                    Expr::func("aggMergeDoubleDoubleSums", vec![p(0)]),
                ),
                "$avg" => {
                    push(
                        AggFn::DoubleDoubleSum,
                        Some(x.clone()),
                        spill[0],
                        Expr::func("aggMergeDoubleDoubleSums", vec![p(0)]),
                    );
                    let not_counted = Expr::bin(
                        BinOp::LogicOr,
                        Expr::fill_empty(
                            Expr::TypeMatch(Box::new(x.clone()), NULLISH_MASK),
                            Expr::Const(Some(Bson::Boolean(true))),
                        ),
                        Expr::Not(Box::new(Expr::func("isNumber", vec![x]))),
                    );
                    let one = Expr::if_(not_counted, Expr::Int64(0), Expr::Int64(1));
                    push(
                        AggFn::Sum,
                        Some(one),
                        spill[1],
                        Expr::func("sum", vec![p(1)]),
                    );
                }
                "$first" | "$last" => {
                    let func = if acc.op == "$first" {
                        AggFn::First
                    } else {
                        AggFn::Last
                    };
                    let name = func.name();
                    push(
                        func,
                        Some(Expr::fill_empty(x, Expr::null())),
                        spill[0],
                        Expr::func(name, vec![Expr::fill_empty(p(0), Expr::null())]),
                    );
                }
                "$min" | "$max" => {
                    let func = if acc.op == "$min" {
                        AggFn::Min
                    } else {
                        AggFn::Max
                    };
                    let name = func.name();
                    let fill = |e: Expr| {
                        Expr::func(
                            "fillType",
                            vec![
                                e,
                                Expr::Const(Some(Bson::Int32(NULLISH_MASK as i32))),
                                Expr::nothing(),
                            ],
                        )
                    };
                    push(
                        func,
                        Some(fill(x)),
                        spill[0],
                        Expr::func(name, vec![fill(p(0))]),
                    );
                }
                "$push" | "$addToSet" => {
                    let (func, merge) = if acc.op == "$push" {
                        (AggFn::AddToArray(CAPPED_BYTES), "aggConcatArraysCapped")
                    } else {
                        (AggFn::AddToSet(CAPPED_BYTES), "aggSetUnionCapped")
                    };
                    push(
                        func,
                        Some(x),
                        spill[0],
                        Expr::func(
                            merge,
                            vec![p(0), Expr::Const(Some(Bson::Int32(CAPPED_BYTES)))],
                        ),
                    );
                }
                _ => return None,
            }
        }
        outputs.push(mine);
    }
    root = Stage::Group {
        node,
        keys,
        aggs,
        input: Box::new(root),
    };

    // The finalize projection: `_id` first, where it is not a key slot,
    // then each accumulator that has a finalize step.
    let mut final_binds: Vec<(Slot, Expr)> = Vec::new();
    let id_slot = match id_out {
        IdOut::Key(s) => s,
        IdOut::Constant(c) => {
            let s = slots.next();
            final_binds.push((s, c));
            s
        }
        IdOut::Object(children) => {
            let mut args = Vec::new();
            for (name, s) in children {
                args.push(Expr::Const(Some(Bson::String(name))));
                args.push(Expr::Slot(s));
            }
            let s = slots.next();
            final_binds.push((s, Expr::func("newObj", args)));
            s
        }
    };
    let mut result_args = vec![
        Expr::Const(Some(Bson::String("_id".into()))),
        Expr::Slot(id_slot),
    ];
    for (acc, out) in accs.iter().zip(&outputs) {
        let a = Expr::Slot(out[0]);
        let finalized = if is_count(acc) {
            Some(Expr::fill_empty(Expr::ConvertInt32(Box::new(a.clone())), a))
        } else {
            match acc.op.as_str() {
                "$sum" => Some(Expr::func("doubleDoubleSumFinalize", vec![a])),
                "$avg" => {
                    let count = Expr::Slot(out[1]);
                    Some(Expr::if_(
                        Expr::bin(BinOp::Eq, count.clone(), Expr::Int64(0)),
                        Expr::null(),
                        Expr::bin(
                            BinOp::Div,
                            Expr::func("doubleDoubleSumFinalize", vec![a]),
                            count,
                        ),
                    ))
                }
                "$min" | "$max" => Some(Expr::fill_empty(a, Expr::null())),
                "$push" | "$addToSet" => Some(Expr::func(
                    "getElement",
                    vec![a, Expr::Const(Some(Bson::Int32(0)))],
                )),
                _ => None,
            }
        };
        let value = match finalized {
            Some(e) => {
                let s = slots.next();
                final_binds.push((s, e));
                s
            }
            None => out[0],
        };
        result_args.push(Expr::Const(Some(Bson::String(acc.name.clone()))));
        result_args.push(Expr::Slot(value));
    }
    if !final_binds.is_empty() {
        root = Stage::Project {
            node,
            binds: final_binds,
            input: Box::new(root),
        };
    }
    if let Some(n) = nothing {
        *n = Some(slots.next());
    }
    let result = slots.next();
    let make = if last { "newBsonObj" } else { "newObj" };
    root = Stage::Project {
        node,
        binds: vec![(result, Expr::func(make, result_args))],
        input: Box::new(root),
    };
    Some((root, result))
}

/// `traverseP` down `rest` from `input`, the lambda of each level in frame
/// `frame`, `frame + 1`, ... outermost first.
fn traverse(input: Expr, rest: &[String], frame: u32) -> Expr {
    let local = Expr::Local { frame, moved: true };
    let field = Expr::func(
        "getField",
        vec![local, Expr::Const(Some(Bson::String(rest[0].clone())))],
    );
    let body = if rest.len() == 1 {
        field
    } else {
        traverse(field, &rest[1..], frame + 1)
    };
    Expr::func(
        "traverseP",
        vec![
            input,
            Expr::Lambda {
                frame,
                body: Box::new(body),
            },
            Expr::Const(Some(Bson::Int32(1))),
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan_text(group: Document) -> String {
        let front = Front {
            parsed: doc! {},
            filter: None,
            skip: 0,
            limit: 0,
            spent: false,
            seek: None,
            range: None,
        };
        let plan = build(&group, "u", false, &front, None).expect("built");
        let wp = plan.winning_plan(false);
        wp.get_document("slotBasedPlan")
            .unwrap()
            .get_str("stages")
            .unwrap()
            .to_string()
    }

    /// A `$switch` group key as mongod 8.2.11 prints it (measured
    /// 2026-12-13): each case a three-way comparison read against 0 with a
    /// fallback for a missing field, nested to the right in `$and`, `fail`
    /// when no default is named (and `?: null` after it, which a constant
    /// default leaves off).
    #[test]
    fn a_switch_key_is_mongods() {
        let case = |lo: i32, hi: i32| {
            doc! { "$and": [
                { "$gte": ["$b", lo] },
                { "$lt": ["$b", hi] },
            ] }
        };
        let switch = |default: Option<&str>| {
            let mut spec = doc! { "branches": [
                { "case": case(0, 5), "then": 0 },
                { "case": case(5, 10), "then": 5 },
            ] };
            if let Some(d) = default {
                spec.insert("default", d);
            }
            doc! { "_id": { "$switch": spec }, "count": { "$sum": 1 } }
        };
        let both = |lo: i32, hi: i32| {
            let c = |s: &str, op: &str, k: i32| {
                format!("(((s3 <=> {k}) {op} 0) ?: ((exists(s3) && typeMatch(s3, -65)) {op} true))")
                    .replace('s', s)
            };
            format!("({} && {})", c("s", ">=", lo), c("s", "<", hi))
        };
        let with_default = plan_text(switch(Some("o")));
        assert!(with_default.contains(&format!(
            "[3] project [s5 = \n    if {} \n    then 0 \n    else \n        if {} \n        then 5 \n        else \"o\" \n] \n",
            both(0, 5),
            both(5, 10),
        )));
        let failing = plan_text(switch(None));
        assert!(failing.contains(
            "else fail(7158303, \"$switch could not find a matching branch for an input, and no default was specified.\") \n?: null)] \n"
        ));
        assert!(failing.contains("[3] project [s5 = (\n    if "));
    }
}
