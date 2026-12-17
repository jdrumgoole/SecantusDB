//! A `$lookup` on `localField` / `foreignField` mongod 8.2.11 pushes into
//! SBE and runs as a hash join (`EQ_LOOKUP`, strategy `HashJoin`): the
//! stages `buildLookupHashJoin` (`sbe_stage_builder_lookup.cpp`) builds,
//! measured on 8.2.11 and run here over the documents of both collections
//! (RM-683).
//!
//! The outer side is the query's plan with a `project` of the local
//! field's join keys (an `arrayToSet` of the field's value, or of
//! `[null]` for none, and of what a dotted path traverses). The inner side
//! is a scan of the foreign collection with, for each record, a correlated
//! program that yields the keys of its foreign field: one value per
//! component of the path, an `unwind` per component after the first, and a
//! `union` of each element of an array value and the array itself; a
//! `group` collects them into a set. `hash_lookup` builds its table from
//! those and, for each outer row, collects the records that share a key;
//! `(s ?: [])` and a `makeBsonObj` set the result into the document.
//!
//! Slots are taken in the order the builder takes them: the outer key, the
//! foreign record and record id, the keys of each path component, then the
//! union's unwind and its output, the branch's output, the group's spill
//! and output, the lookup's and the result. A frame id is taken twice per
//! path component of the local field before the field's own are, and
//! three more for each component but the last.
//!
//! Built for a foreign collection that exists and has no index on the
//! foreign field, or does not exist (`NonExistentForeignCollection`); a
//! foreign field an index leads is an indexed loop join (`index_join.rs`);
//! the other strategies are not built here (`None`).

use super::expr::{BinOp, Expr, Slot};
use super::find::Under;
use super::group::{Front, Slots};
use super::index_join::{self, ForeignIndex};
use super::stage::{Agg, AggFn, Stage};
use super::Plan;
use bson::{doc, Bson, Document};
use secantus_core::collation::Collation;
use std::collections::BTreeSet;

/// One `$lookup` stage of the pushed pipeline.
pub(crate) struct Join {
    /// The foreign collection's namespace, as `foreignCollection` names it.
    pub namespace: String,
    pub local_field: String,
    pub foreign_field: String,
    pub as_field: String,
    /// The foreign collection's UUID, and its documents in record order;
    /// `None` when it does not exist.
    pub foreign: Option<(String, Vec<Document>)>,
    /// The index the strategy is an indexed loop join over; `None`: no
    /// index qualifies, and the foreign collection is scanned.
    pub index: Option<ForeignIndex>,
    /// No index is seeked and no hash table built: the foreign collection
    /// is scanned for each local row (`NestedLoopJoin`).
    pub nested: bool,
    /// The index's collation is not the query's and no hash join is
    /// possible: the index is seeked for a row whose keys no collation
    /// changes, the collection scanned for any other
    /// (`DynamicIndexedLoopJoin`, RM-840).
    pub dynamic: bool,
}

/// A frame id source: ids are taken in the order the program is built.
struct Frames(u32);

impl Frames {
    fn next(&mut self) -> u32 {
        self.0 += 1;
        self.0
    }
}

fn mv(frame: u32) -> Expr {
    Expr::local(frame, true)
}

/// The levels of a dotted path below the first, printed outermost first:
/// frames `first`, `second` and the lambda's `arg` are taken before the
/// body's own.
fn path_below(read: Expr, rest: &[String], frames: &mut Frames) -> Expr {
    let first = frames.next();
    let second = frames.next();
    let arg = frames.next();
    let traverse = Expr::func(
        "traverseP",
        vec![
            Expr::local(first, false),
            Expr::Lambda {
                frame: arg,
                body: Box::new(if rest.len() == 1 {
                    Expr::func(
                        "getField",
                        vec![mv(arg), Expr::Const(Some(Bson::String(rest[0].clone())))],
                    )
                } else {
                    path_below(
                        Expr::func(
                            "getField",
                            vec![mv(arg), Expr::Const(Some(Bson::String(rest[0].clone())))],
                        ),
                        &rest[1..],
                        frames,
                    )
                }),
            },
            Expr::Const(Some(Bson::Int32(1))),
        ],
    );
    Expr::let_(
        first,
        read,
        Expr::let_(
            second,
            traverse,
            Expr::if_(
                Expr::func("isArray", vec![mv(first)]),
                Expr::func("unwindArray", vec![mv(second)]),
                Expr::func("makeOwn", vec![mv(second)]),
            ),
        ),
    )
}

/// The outer side's join keys: the field's value as a set of keys.
///
/// Under a collation the set is the collator's (`collArrayToSet`), its
/// slot first.
pub(super) fn outer_keys(record: Slot, path: &[String], base: u32, collator: Option<Slot>) -> Expr {
    let n = path.len() as u32;
    // `2n` frame ids are taken before the program's own, the let's the last.
    let frame = base + 2 * n;
    let mut frames = Frames(frame);
    let head = Expr::func(
        "getField",
        vec![
            Expr::Slot(record),
            Expr::Const(Some(Bson::String(path[0].clone()))),
        ],
    );
    let (value, own) = if path.len() == 1 {
        (head, false)
    } else {
        (path_below(head, &path[1..], &mut frames), true)
    };
    let take = |own: bool| {
        if own {
            Expr::func("makeOwn", vec![mv(frame)])
        } else {
            mv(frame)
        }
    };
    let keys = Expr::let_(
        frame,
        value,
        Expr::if_(
            Expr::fill_empty(
                Expr::func("isArray", vec![Expr::local(frame, false)]),
                Expr::Const(Some(Bson::Boolean(false))),
            ),
            Expr::if_(
                Expr::func("isArrayEmpty", vec![Expr::local(frame, false)]),
                Expr::Const(Some(Bson::Array(vec![Bson::Null]))),
                take(own),
            ),
            Expr::func("newArray", vec![Expr::fill_empty(take(own), Expr::null())]),
        ),
    );
    match collator {
        Some(c) => Expr::func("collArrayToSet", vec![Expr::Slot(c), keys]),
        None => Expr::func("arrayToSet", vec![keys]),
    }
}

/// The collator as the plan's environment prints it (`CollatorICU`'s
/// `getSpec`, its fields in mongod's order) with its type tag.
fn collator_text(c: &Collation) -> String {
    let spec = c.spec();
    let order = [
        "locale",
        "caseLevel",
        "caseFirst",
        "strength",
        "numericOrdering",
        "alternate",
        "maxVariable",
        "normalization",
        "backwards",
        "version",
    ];
    let parts: Vec<String> = order
        .iter()
        .filter_map(|k| {
            let v = match spec.get(*k)? {
                Bson::String(s) => format!("\"{s}\""),
                Bson::Boolean(b) => b.to_string(),
                Bson::Int32(n) => n.to_string(),
                Bson::Int64(n) => n.to_string(),
                Bson::Double(d) => format!("{d}"),
                other => other.to_string(),
            };
            Some(format!("\"{k}\" : {v}"))
        })
        .collect();
    format!("Collator({{{}}}) (collator)", parts.join(", "))
}

pub(super) fn limit_one(node: u32) -> Stage {
    Stage::LimitLit {
        node,
        limit: 1,
        input: Box::new(Stage::Coscan { node }),
    }
}

/// The frames a local field of `n` components takes.
/// Whether the query `parsed` compares nothing a collation changes but
/// strings: no symbol, regex, object or array operand at any depth, so its
/// filter is printed as without one, its string comparisons taking the
/// collator (RM-1062, RM-1087).
fn collation_blind(parsed: &Document) -> bool {
    fn value(v: &Bson) -> bool {
        match v {
            // An `$in` of strings and numbers: its `InList` prints as
            // without a collation (measured 8.2.11, RM-1087).
            Bson::Document(d) if d.len() == 1 && d.contains_key("$in") => {
                matches!(d.get("$in"), Some(Bson::Array(a)) if a.iter().all(|e| {
                    matches!(e, Bson::String(_) | Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_))
                }))
            }
            Bson::Document(d) => d.keys().all(|k| k.starts_with('$')) && collation_blind(d),
            Bson::Symbol(_)
            | Bson::RegularExpression(_)
            | Bson::JavaScriptCode(_)
            | Bson::JavaScriptCodeWithScope(_)
            | Bson::Array(_) => false,
            _ => true,
        }
    }
    parsed.iter().all(|(k, v)| match (k.as_str(), v) {
        ("$and" | "$or" | "$nor", Bson::Array(a)) => a
            .iter()
            .all(|e| matches!(e, Bson::Document(d) if collation_blind(d))),
        _ => value(v),
    })
}

pub(super) fn frames_taken(n: usize) -> u32 {
    (5 * n as u32).saturating_sub(3).max(2)
}

/// The plan for the query `front` over the collection whose UUID is
/// `uuid` with each of `joins` over it, in order; `last`: nothing classic
/// follows, so the result is a BSON object. `None` when it is outside what
/// is built here.
///
/// Under `collation` (the query's) the plan's environment holds its
/// collator, in the slot taken after the scan's, and every key set and
/// seek is the collator's; measured over a plain collection scan only.
///
/// `projection`, a `$project` in front, is built as a `find`'s is, its
/// paging and sort with it: the first join reads the projected object
/// (measured 8.2.11, RM-827). `reads`, the fields a `$group` after the
/// joins reads, are what the scan reads under a projection of several
/// fields; a sorted query is not measured with them.
#[allow(clippy::too_many_arguments)]
pub(super) fn build(
    uuid: &str,
    front: &Front,
    joins: &[Join],
    last: bool,
    collation: Option<&Collation>,
    sort: Option<&[(String, bool)]>,
    projection: Option<&Document>,
    reads: Option<&BTreeSet<String>>,
    nothing: bool,
    group: Option<&Document>,
) -> Option<Plan> {
    // The scan reads the fields a `$group` reads that no join sets.
    let as_roots: Vec<&str> = joins
        .iter()
        .filter(|j| !j.as_field.contains('.'))
        .map(|j| j.as_field.as_str())
        .collect();
    let scanned: Option<BTreeSet<String>> = reads.map(|r| {
        r.iter()
            .filter(|f| !as_roots.contains(&f.as_str()))
            .cloned()
            .collect()
    });
    // A sorted query is measured with a group on the first join's local
    // field only.
    let only_local = scanned.as_ref().is_none_or(|r| {
        r.iter()
            .all(|f| joins.first().is_some_and(|j| *f == j.local_field))
    });
    if sort.is_some()
        && !(only_local && joins.len() == 1)
        && scanned.as_ref().is_some_and(|r| !r.is_empty())
    {
        return None;
    }
    // A group on the `as` field is measured over an unsorted query.
    if nothing && sort.is_some() {
        return None;
    }
    // A query an index serves is fetched under the first join as a `find`'s
    // is (measured 8.2.11, RM-827); a `COUNT_SCAN` has no record to join.
    // A projection the index covers is the join's outer side as a `find`'s
    // covered projection is built (`PROJECTION_COVERED`, measured 8.2.11,
    // RM-827); a `COUNT_SCAN` has no record to join.
    let covered = front.seek.as_ref().is_some_and(|s| !s.fetched)
        && projection.is_some()
        && sort.is_none()
        && group.is_none()
        && collation.is_none()
        && reads.is_none()
        && !nothing;
    if joins.is_empty() || (front.seek.as_ref().is_some_and(|s| !s.fetched) && !covered) {
        return None;
    }
    // Under a collation a query is built with a filter, paging and a sort
    // (measured 8.2.11, RM-1062), a string comparison taking the collator
    // (`==[s4]`, RM-1087); an index seek, a projection and a filter on a
    // regex, an object or an array are not built.
    if collation.is_some()
        && (front.seek.is_some()
            || (front.filter.is_some() && !collation_blind(&front.parsed))
            || projection.is_some())
    {
        return None;
    }
    let collated;
    let front = match (&front.filter, collation) {
        (Some(f), Some(_)) => {
            collated = Front {
                range: front.range.clone(),
                parsed: front.parsed.clone(),
                filter: Some(f.under_collation()),
                skip: front.skip,
                limit: front.limit,
                spent: front.spent,
                seek: front.seek.clone(),
            };
            &collated
        }
        _ => front,
    };
    let mut slots = Slots(0);
    // A sort in the query is `buildSort`'s, as a `find` sorts, under the
    // first join (measured 8.2.11, RM-827).
    let Under {
        plan:
            Plan {
                mut root,
                result: record,
                mut env,
                mut query_plan,
                ..
            },
        mut node,
        frames: mut frame_base,
        collator: under_collator,
    } = match (sort, group) {
        (None, None) if covered => {
            let under = super::find::covered_under(uuid, front, projection?)?;
            slots = Slots(
                under
                    .plan
                    .env
                    .iter()
                    .map(|(s, _)| *s)
                    .chain([under.plan.result])
                    .max()
                    .unwrap_or(0),
            );
            under
        }
        // A `$group` in front: the joins read its groups, `newObj`s, from
        // the node after it. Over a plain scan, nothing else in front.
        (None, Some(g)) => {
            if front.filter.is_some()
                || front.skip > 0
                || front.limited()
                || front.seek.is_some()
                || collation.is_some()
                || projection.is_some()
                || (super::group::reads(g).is_none() && !super::group::reads_document(g))
            {
                return None;
            }
            let plan = super::group::build(g, uuid, false, front, None)?;
            let node = u32::try_from(plan.query_plan.get_i32("planNodeId").ok()?).ok()?;
            slots = Slots(plan.result);
            Under {
                plan,
                node,
                frames: 0,
                collator: None,
            }
        }
        (_, Some(_)) => return None,
        (Some(keys), None) => super::find::sorted(
            uuid,
            front,
            keys,
            projection,
            collation.is_some(),
            &mut slots,
        )?,
        (None, None) => super::find::unsorted(
            uuid,
            front,
            projection,
            scanned.as_ref(),
            nothing,
            &mut slots,
        )?,
    };
    // The collator's slot is the first after the query's scan and paging,
    // or the one a sort took for its keys (measured 8.2.11, RM-1062).
    let collator = collation.map(|c| {
        let slot = under_collator.unwrap_or_else(|| slots.next());
        env.push((slot, collator_text(c)));
        (slot, c)
    });
    let mut current = record;
    for (i, join) in joins.iter().enumerate() {
        node += 1;
        let local: Vec<String> = join.local_field.split('.').map(str::to_string).collect();
        let foreign: Vec<String> = join.foreign_field.split('.').map(str::to_string).collect();
        if local.iter().chain(&foreign).any(String::is_empty)
            || join.as_field.split('.').any(str::is_empty)
        {
            return None;
        }
        let object = if last && i + 1 == joins.len() {
            "makeBsonObj"
        } else {
            "makeObj"
        };
        let spec = Expr::SetSpec(vec![join.as_field.clone()]);
        let strategy;
        let result;
        let mut index_fields: Option<&ForeignIndex> = None;
        match &join.foreign {
            None => {
                strategy = "NonExistentForeignCollection";
                let empty = slots.next();
                result = slots.next();
                root = Stage::Project {
                    node,
                    binds: vec![(empty, Expr::Const(Some(Bson::Array(vec![]))))],
                    input: Box::new(root),
                };
                root = Stage::Project {
                    node,
                    binds: vec![(
                        result,
                        Expr::func(object, vec![spec, Expr::Slot(current), Expr::Slot(empty)]),
                    )],
                    input: Box::new(root),
                };
            }
            Some((foreign_uuid, docs))
                if join.dynamic || join.index.as_ref().is_some_and(|ix| ix.seekable) =>
            {
                let index = join.index.as_ref()?;
                strategy = if join.dynamic {
                    "DynamicIndexedLoopJoin"
                } else {
                    "IndexedLoopJoin"
                };
                let joined = index_join::build(
                    index_join::Inputs {
                        node,
                        root,
                        current,
                        local: &local,
                        foreign: &foreign,
                        frame_base,
                        object,
                        spec,
                        uuid: foreign_uuid,
                        docs,
                        collator,
                    },
                    index,
                    join.dynamic,
                    &mut slots,
                    &mut env,
                )?;
                root = joined.root;
                result = joined.result;
                frame_base += joined.frames;
                index_fields = Some(index);
            }
            Some((foreign_uuid, docs)) if join.nested => {
                strategy = "NestedLoopJoin";
                index_fields = join.index.as_ref();
                let joined = index_join::build_nested(
                    index_join::Inputs {
                        node,
                        root,
                        current,
                        local: &local,
                        foreign: &foreign,
                        frame_base,
                        object,
                        spec,
                        uuid: foreign_uuid,
                        docs,
                        collator,
                    },
                    &mut slots,
                );
                root = joined.root;
                result = joined.result;
                frame_base += joined.frames;
            }
            Some((foreign_uuid, docs)) => {
                strategy = "HashJoin";
                index_fields = join.index.as_ref();
                let key = slots.next();
                let rec = slots.next();
                let rid = slots.next();
                // The keys of the foreign field: a value per path component,
                // an `unwind` of the value before it for each after the first.
                let mut value = slots.next();
                let mut left = Stage::Project {
                    node,
                    binds: vec![(
                        value,
                        Expr::fill_empty(
                            Expr::func(
                                "getField",
                                vec![
                                    Expr::Slot(rec),
                                    Expr::Const(Some(Bson::String(foreign[0].clone()))),
                                ],
                            ),
                            Expr::null(),
                        ),
                    )],
                    input: Box::new(limit_one(node)),
                };
                for name in &foreign[1..] {
                    let elem = slots.next();
                    let index = slots.next();
                    let next = slots.next();
                    left = Stage::Unwind {
                        node,
                        input_slot: value,
                        out: elem,
                        index,
                        preserve: true,
                        input: Box::new(left),
                    };
                    let pick = Expr::if_(
                        Expr::bin(
                            BinOp::LogicOr,
                            Expr::func("isObject", vec![Expr::Slot(elem)]),
                            Expr::Not(Box::new(Expr::func("isArray", vec![Expr::Slot(value)]))),
                        ),
                        Expr::fill_empty(
                            Expr::func(
                                "getField",
                                vec![
                                    Expr::Slot(elem),
                                    Expr::Const(Some(Bson::String(name.clone()))),
                                ],
                            ),
                            Expr::null(),
                        ),
                        Expr::nothing(),
                    );
                    left = Stage::Project {
                        node,
                        binds: vec![(next, pick)],
                        input: Box::new(left),
                    };
                    value = next;
                }
                let unwound = slots.next();
                let position = slots.next();
                let union = slots.next();
                let branch = slots.next();
                let spill = slots.next();
                let set = slots.next();
                let joined = slots.next();
                let filled = slots.next();
                result = slots.next();
                let right = Stage::Branch {
                    node,
                    predicate: Expr::func("isArray", vec![Expr::Slot(value)]),
                    then_slots: vec![union],
                    else_slots: vec![value],
                    outputs: vec![branch],
                    then_: Box::new(Stage::Union {
                        node,
                        inputs: vec![
                            (
                                vec![unwound],
                                Stage::Unwind {
                                    node,
                                    input_slot: value,
                                    out: unwound,
                                    index: position,
                                    preserve: true,
                                    input: Box::new(limit_one(node)),
                                },
                            ),
                            (vec![value], limit_one(node)),
                        ],
                        outputs: vec![union],
                    }),
                    else_: Box::new(limit_one(node)),
                };
                let keys = Stage::Group {
                    node,
                    keys: vec![],
                    aggs: vec![Agg {
                        slot: set,
                        func: match collator {
                            Some((c, _)) => AggFn::CollAddToSet(c),
                            None => AggFn::AddToSetUncapped,
                        },
                        arg: Some(Expr::Slot(branch)),
                        spill,
                        merging: match collator {
                            Some((c, _)) => Expr::func(
                                "aggCollSetUnion",
                                vec![Expr::Slot(c), Expr::Slot(spill)],
                            ),
                            None => Expr::func("aggSetUnion", vec![Expr::Slot(spill)]),
                        },
                    }],
                    input: Box::new(Stage::Nlj {
                        node,
                        projects: vec![],
                        correlated: vec![value],
                        outer: Box::new(left),
                        inner: Box::new(right),
                    }),
                };
                let inner = Stage::Nlj {
                    node,
                    projects: vec![rec],
                    correlated: vec![rec],
                    outer: Box::new(Stage::Scan {
                        range: None,
                        node,
                        record: rec,
                        record_id: rid,
                        fields: vec![],
                        uuid: foreign_uuid.clone(),
                    }),
                    inner: Box::new(keys),
                };
                let outer = Stage::Project {
                    node,
                    binds: vec![(
                        key,
                        outer_keys(current, &local, frame_base, collator.map(|c| c.0)),
                    )],
                    input: Box::new(root),
                };
                frame_base += frames_taken(local.len());
                root = Stage::HashLookup {
                    node,
                    outer_key: key,
                    inner_key: set,
                    inner_value: rec,
                    out: joined,
                    outer: Box::new(outer),
                    inner: Box::new(inner),
                    foreign: docs.clone(),
                    collator: collator.map(|c| c.0),
                };
                root = Stage::Project {
                    node,
                    binds: vec![(
                        filled,
                        Expr::fill_empty(
                            Expr::Slot(joined),
                            Expr::Const(Some(Bson::Array(vec![]))),
                        ),
                    )],
                    input: Box::new(root),
                };
                root = Stage::Project {
                    node,
                    binds: vec![(
                        result,
                        Expr::func(object, vec![spec, Expr::Slot(current), Expr::Slot(filled)]),
                    )],
                    input: Box::new(root),
                };
            }
        }
        current = result;
        // A `$group` after the joins reads its fields from each join's
        // object in turn, in one project at the join's node (measured
        // 8.2.11, RM-827); the last join's are the group's own.
        if i + 1 < joins.len() {
            let binds: Vec<(Slot, Expr)> = reads
                .into_iter()
                .flatten()
                .map(|f| {
                    let get = Expr::func(
                        "getField",
                        vec![
                            Expr::Slot(current),
                            Expr::Const(Some(Bson::String(f.clone()))),
                        ],
                    );
                    (slots.next(), get)
                })
                .collect();
            if !binds.is_empty() {
                root = Stage::Project {
                    node,
                    binds,
                    input: Box::new(root),
                };
            }
        }
        let mut eq = doc! {
            "stage": "EQ_LOOKUP",
            "planNodeId": node as i32,
            "foreignCollection": join.namespace.clone(),
            "localField": join.local_field.clone(),
            "foreignField": join.foreign_field.clone(),
            "asField": join.as_field.clone(),
            "strategy": strategy,
        };
        if let Some(ix) = index_fields {
            eq.insert("indexName", ix.name.clone());
            eq.insert("indexKeyPattern", ix.key.clone());
        }
        eq.insert("scanDirection", "forward");
        eq.insert("inputStage", query_plan);
        query_plan = eq;
    }
    env.sort();
    Some(Plan {
        root,
        result: current,
        collation: collation.cloned(),
        env,
        query_plan,
        eof: false,
    })
}

#[cfg(test)]
mod tests {
    use super::{frames_taken, outer_keys, Expr};
    use crate::explain::sbe::expr::set_path;
    use crate::explain::sbe::print::listed;
    use bson::{doc, Bson};

    /// A dotted `as` keeps an object's other fields and replaces an array
    /// (mongod 8.2.11, RM-827), and its spec nests a `MakeObj` a level.
    #[test]
    fn a_dotted_as_is_set_level_by_level() {
        let mut d = doc! { "z": { "w": 1 }, "arr": [{ "p": 1 }] };
        for path in ["z.y", "arr.y", "n.y.x"] {
            set_path(&mut d, path, Bson::Int32(7));
        }
        assert_eq!(
            d,
            doc! { "z": { "w": 1, "y": 7 }, "arr": { "y": 7 }, "n": { "y": { "x": 7 } } }
        );
        assert_eq!(
            listed(&Expr::SetSpec(vec!["z.y.x".to_string()])).trim(),
            "MakeObjSpec([z = MakeObj([y = MakeObj([x = Set(0)], Open, NewObj, 0)], Open, \
             NewObj, 0)], Open, NewObj, 0)"
        );
    }

    /// The `projections` text of the outer key of a `$lookup` on `a`
    /// (mongod 8.2.11, measured 2026-11-26).
    #[test]
    fn a_one_component_local_field_prints_as_mongod_does() {
        let text = listed(&outer_keys(1, &["a".to_string()], 0, None));
        assert_eq!(
            text,
            "arrayToSet(\n    let [\n        l2.0 = getField(s1, \"a\") \n    ] \n    in \n        \
             if (isArray(l2.0) ?: false) \n        then \n            if isArrayEmpty(l2.0) \n            \
             then [null] \n            else move(l2.0) \n        \n        \
             else newArray((move(l2.0) ?: null)) \n) "
        );
    }

    /// A dotted local field of `n` components takes `2n` frame ids before
    /// its own and three for each component after the first (measured: one
    /// join on `a.x` and one on `a` number `l4` and `l9`).
    #[test]
    fn a_dotted_local_field_takes_frames() {
        assert_eq!(
            [1, 2, 3].map(frames_taken),
            [2, 7, 12],
            "frames taken by local fields of one, two and three components"
        );
        let two = listed(&outer_keys(1, &["a".to_string(), "x".to_string()], 0, None));
        assert!(two.contains("l4.0 = \n"), "{two}");
        assert!(two.contains("lambda(l7.0)"), "{two}");
    }
}
