//! A `find` mongod 8.2.11 runs in SBE: under `queryFramework: "sbe"` a
//! query setting puts its framework control at `trySbeEngine`, and a
//! `find` whose filter and projection SBE compiles runs there rather than
//! in the classic engine (RM-418).
//!
//! Built here: the collection scan, its filter (`filter.rs`), skip and
//! limit, as `buildCollScan` and `buildLimitSkip` build them, and a simple
//! projection over them (`buildProjectionSimple`, RM-543): an inclusion or
//! exclusion of top-level fields. The plan's result is the scanned record,
//! or the projected one. A sort on top-level fields is built, with a
//! simple projection under or over it (`build_sorted`, RM-543). A
//! projection of paths is a `PROJECTION_DEFAULT`, its levels nested
//! `MakeObj` specs. An index-served `find` is the `nlj` of a `FETCH` over
//! an `IXSCAN` (`group.rs`'s `fetch_scan`, RM-543), under its skip and
//! limit, or under the same projections and blocking sort, whose fields
//! the `seek` reads. A projection the index covers reads its fields from
//! the keys (`build_covered`). A projection of a `$` operator is not built (`None`). An unsorted projection that computes
//! top-level fields, beside any it keeps, each from a top-level field, a
//! constant or an `$add` of fields and numbers, is built (`computed`,
//! RM-543); any other computed one is not.
//!
//! The same plan is what mongod runs for a `distinct`, and for an
//! `aggregate` whose stages it takes into the query, under
//! `queryFramework: "sbe"` (RM-542); the `$addFields` / `$set` stages of
//! constants and top-level field paths after the query are built as the
//! `PROJECTION_DEFAULT`s they become: a `project` binding each constant to
//! a slot, then `makeBsonObj` over the record (measured 8.2.11,
//! 2026-11-14).

use super::expr::{BinOp, Expr, Slot, SpecField, NULLISH_MASK};
use super::group::{arg_of, index_seeks, interval_slots, scan, Arg, Front, Scanned, Slots};
use super::stage::Stage;
use super::Plan;
use bson::{doc, Bson, Document};
use std::collections::{BTreeSet, HashMap};

/// The dotted paths of the leaves of a spec tree, each level's own below
/// the levels under it first, as `buildMakeObjSpecImpl` numbers a spec's
/// args (RM-10076).
fn numbered_leaves(fields: &[SpecField]) -> Vec<String> {
    fn walk(fields: &[SpecField], prefix: &str, out: &mut Vec<String>) {
        for f in fields {
            if let Some(sub) = &f.sub {
                walk(sub, &format!("{prefix}{}.", f.name), out);
            }
        }
        for f in fields.iter().filter(|f| f.sub.is_none()) {
            out.push(format!("{prefix}{}", f.name));
        }
    }
    let mut out = Vec::new();
    walk(fields, "", &mut out);
    out
}

/// The dotted paths of the leaves of a spec tree, in the spec's order.
fn leaf_paths(fields: &[SpecField]) -> Vec<String> {
    fn walk(fields: &[SpecField], prefix: &str, out: &mut Vec<String>) {
        for f in fields {
            match &f.sub {
                Some(sub) => walk(sub, &format!("{prefix}{}.", f.name), out),
                None => out.push(format!("{prefix}{}", f.name)),
            }
        }
    }
    let mut out = Vec::new();
    walk(fields, "", &mut out);
    out
}

/// A projection of fields and paths, as the planner keeps it.
struct Projection {
    /// The top-level fields kept (an inclusion) or dropped (an exclusion),
    /// in the projection's order, a path's inner levels under its first
    /// component; an inclusion keeps `_id` last unless it names it.
    fields: Vec<SpecField>,
    inclusion: bool,
    /// The projection node's `transformBy`, a path's levels nested.
    transform_by: Document,
}

fn truth(v: &Bson) -> Option<bool> {
    Some(match v {
        Bson::Boolean(b) => *b,
        Bson::Int32(n) => *n != 0,
        Bson::Int64(n) => *n != 0,
        Bson::Double(d) if !d.is_nan() => *d != 0.0,
        _ => return None,
    })
}

/// The slot of each of a scan's fields, by its name.
fn slots_by_name(fields: &[(String, Slot)]) -> HashMap<&str, Slot> {
    fields.iter().rev().map(|(n, s)| (n.as_str(), *s)).collect()
}

/// A projection's fields as they are put in, each level found by name.
#[derive(Default)]
struct Tree {
    fields: Vec<(String, Option<Tree>)>,
    at: HashMap<String, usize>,
}

impl Tree {
    /// Puts `parts` in, a path's levels under its first component; `None`
    /// for a path collision (`{d: 1, "d.e": 1}`), which mongod refuses
    /// before it plans.
    fn insert(&mut self, parts: &[&str]) -> Option<()> {
        let (first, rest) = parts.split_first()?;
        if let Some(&at) = self.at.get(*first) {
            // A field already projected: only a path's level takes more.
            return match (&mut self.fields[at].1, rest.is_empty()) {
                (Some(sub), false) => sub.insert(rest),
                _ => None,
            };
        }
        let mut sub = None;
        if !rest.is_empty() {
            sub.insert(Tree::default()).insert(rest)?;
        }
        self.at.insert(first.to_string(), self.fields.len());
        self.fields.push((first.to_string(), sub));
        Some(())
    }

    fn has(&self, name: &str) -> bool {
        self.at.contains_key(name)
    }

    fn into_fields(self) -> Vec<SpecField> {
        let field = |(name, sub): (String, Option<Tree>)| SpecField {
            name,
            sub: sub.map(Tree::into_fields),
        };
        self.fields.into_iter().map(field).collect()
    }
}

/// The `transformBy` of `tree`, each leaf `value`.
fn transform(tree: &[SpecField], value: bool) -> Document {
    tree.iter()
        .map(|f| {
            let v = match &f.sub {
                None => Bson::Boolean(value),
                Some(sub) => Bson::Document(transform(sub, value)),
            };
            (f.name.clone(), v)
        })
        .collect()
}

fn projection(spec: &Document) -> Option<Projection> {
    let mut named: Vec<(Vec<&str>, bool)> = Vec::new();
    for (k, v) in spec {
        let parts: Vec<&str> = k.split('.').collect();
        if parts.iter().any(|p| p.is_empty() || p.starts_with('$')) {
            return None;
        }
        named.push((parts, truth(v)?));
    }
    let is_id = |parts: &[&str]| parts == ["_id"];
    let id = named.iter().find(|(k, _)| is_id(k)).map(|(_, b)| *b);
    let others: Vec<bool> = named
        .iter()
        .filter(|(k, _)| !is_id(k))
        .map(|(_, b)| *b)
        .collect();
    let inclusion = match (others.first(), id) {
        (Some(&first), _) => {
            if others.iter().any(|b| *b != first) {
                return None;
            }
            first
        }
        (None, Some(b)) => b,
        (None, None) => return None,
    };
    // An exclusion that keeps `_id` by name: not measured.
    if !inclusion && id == Some(true) {
        return None;
    }
    // `_id` dropped from an inclusion: it is in `transformBy`, not in the
    // spec's fields.
    let mut fields = Tree::default();
    let mut transform_by = Document::new();
    for (parts, b) in &named {
        if *b == inclusion {
            fields.insert(parts)?;
        }
    }
    let mut fields = fields.into_fields();
    // `transformBy` in the projection's order, `_id` with its own value.
    let mut by_order = Tree::default();
    for (parts, _) in &named {
        by_order.insert(parts)?;
    }
    let by_order = by_order.into_fields();
    for f in &by_order {
        let v = match &f.sub {
            Some(sub) => Bson::Document(transform(sub, inclusion)),
            None if f.name == "_id" => Bson::Boolean(id.unwrap_or(inclusion)),
            None => Bson::Boolean(inclusion),
        };
        transform_by.insert(f.name.clone(), v);
    }
    if inclusion && fields.iter().all(|f| f.name != "_id") && id.is_none() {
        transform_by.insert("_id", true);
        fields.push(SpecField {
            name: "_id".into(),
            sub: None,
        });
    }
    Some(Projection {
        fields,
        inclusion,
        transform_by,
    })
}

impl Projection {
    /// The one field an inclusion keeps, `_id` dropped.
    fn single(&self) -> Option<&SpecField> {
        (self.inclusion && self.fields.len() == 1).then(|| &self.fields[0])
    }

    /// Whether a field is projected by a path (`PROJECTION_DEFAULT`, not
    /// `PROJECTION_SIMPLE`).
    fn nested(&self) -> bool {
        self.fields.iter().any(|f| f.sub.is_some())
    }

    /// Whether every one of `keys` survives the projection.
    fn keeps(&self, keys: &[(String, bool)]) -> bool {
        // A path projection keeps a key exactly when one of its leaves is
        // the key or a prefix of it: `{d.e: 1}` keeps `d.e`, not `d`
        // (`isFieldRetainedExactly`, RM-10076).
        if self.inclusion && self.nested() {
            let leaves = leaf_paths(&self.fields);
            return keys.iter().all(|(k, _)| {
                leaves
                    .iter()
                    .any(|l| k == l || k.starts_with(&format!("{l}.")))
            });
        }
        keys.iter()
            .all(|(k, _)| self.fields.iter().any(|f| f.name == path_root(k)) == self.inclusion)
    }

    /// The top-level fields the projection builds a level for (`d = MakeObj`).
    fn nested_roots(&self) -> BTreeSet<&str> {
        self.fields
            .iter()
            .filter(|f| f.sub.is_some())
            .map(|f| f.name.as_str())
            .collect()
    }

    /// The `project` stage(s) of node `node` over `input` and the slot of
    /// their object, and the plan node over `plan`. One field kept is
    /// `newBsonObj` of the field the scan read (its slot in `fields`),
    /// under it, for a path, a `makeBsonObj` of the path's inner levels
    /// over that slot, both stages the one node's; otherwise `makeBsonObj`
    /// over `record` (measured 8.2.11, 2026-11-28).
    fn stage(
        &self,
        fields: &[(String, Slot)],
        record: Slot,
        node: u32,
        slots: &mut Slots,
        input: Stage,
        plan: Document,
    ) -> Option<(Stage, Slot, Document)> {
        let (root, result) = match self.single() {
            Some(field) => {
                let slot = fields.iter().find(|(n, _)| *n == field.name)?.1;
                let (input, slot) = match &field.sub {
                    None => (input, slot),
                    Some(sub) => {
                        let inner = slots.next();
                        let value = Expr::func(
                            "makeBsonObj",
                            vec![
                                Expr::ObjSpec {
                                    fields: sub.clone(),
                                    open: false,
                                    top: false,
                                },
                                Expr::Slot(slot),
                            ],
                        );
                        let stage = Stage::Project {
                            node,
                            binds: vec![(inner, value)],
                            input: Box::new(input),
                        };
                        (stage, inner)
                    }
                };
                let result = slots.next();
                let value = Expr::func(
                    "newBsonObj",
                    vec![
                        Expr::Const(Some(Bson::String(field.name.clone()))),
                        Expr::Slot(slot),
                    ],
                );
                let stage = Stage::Project {
                    node,
                    binds: vec![(result, value)],
                    input: Box::new(input),
                };
                (stage, result)
            }
            None => {
                let result = slots.next();
                let value = Expr::func(
                    "makeBsonObj",
                    vec![
                        Expr::ObjSpec {
                            fields: self.fields.clone(),
                            open: !self.inclusion,
                            top: true,
                        },
                        Expr::Slot(record),
                    ],
                );
                let stage = Stage::Project {
                    node,
                    binds: vec![(result, value)],
                    input: Box::new(input),
                };
                (stage, result)
            }
        };
        let name = if self.nested() {
            "PROJECTION_DEFAULT"
        } else {
            "PROJECTION_SIMPLE"
        };
        let plan = doc! {
            "stage": name,
            "planNodeId": node as i32,
            "transformBy": self.transform_by.clone(),
            "inputStage": plan,
        };
        Some((root, result, plan))
    }
}

/// A computed field's value.
enum Computed {
    /// A top-level field or a constant.
    Arg(Arg),
    /// `$add` of top-level fields and numbers, at least one a field.
    Add(Vec<Arg>),
    /// `$multiply` of top-level fields and numbers, at least one a field.
    Mul(Vec<Arg>),
}

/// A projection that computes fields, and may keep others.
struct ComputedProjection {
    /// The computed fields, in the projection's order.
    fields: Vec<(String, Computed)>,
    /// The fields and paths kept, `_id` included.
    kept: Vec<SpecField>,
    /// Both, in the projection's order, `_id` last unless it is named.
    order: Vec<SpecField>,
    /// The projection node's `transformBy`.
    transform_by: Document,
}

/// An argument's text in `transformBy`.
fn described(arg: &Arg) -> Option<Bson> {
    match arg {
        Arg::Field(f) => Some(Bson::String(format!("${f}"))),
        Arg::Const(c) => Some(Bson::Document(doc! { "$const": c.clone() })),
        _ => None,
    }
}

/// `spec` as a projection that computes fields, beside any it keeps.
/// `None` for one that computes `_id` or a path, or computes anything but a
/// field, a constant or an `$add` of fields and numbers. mongod folds an
/// `$add` of constants alone, and prints a null or an operator in one
/// differently: not built.
fn computed(spec: &Document) -> Option<ComputedProjection> {
    let mut fields = Vec::new();
    let mut kept = Tree::default();
    let mut order = Tree::default();
    let mut texts = Document::new();
    // The order of `transformBy`, where a dropped `_id` keeps its place.
    let mut by_order = Tree::default();
    for (name, v) in spec {
        let parts: Vec<&str> = name.split('.').collect();
        if parts.iter().any(|p| p.is_empty() || p.starts_with('$')) {
            return None;
        }
        by_order.insert(&parts)?;
        match truth(v) {
            Some(true) => {
                kept.insert(&parts)?;
                order.insert(&parts)?;
                continue;
            }
            Some(false) if name == "_id" => {
                texts.insert("_id", false);
                continue;
            }
            Some(false) => return None,
            None if name == "_id" || parts.len() > 1 => return None,
            None => {}
        }
        let (value, text) = computed_value(v)?;
        order.insert(&parts)?;
        texts.insert(name.clone(), text);
        fields.push((name.clone(), value));
    }
    if fields.is_empty() {
        return None;
    }
    if !by_order.has("_id") {
        for tree in [&mut kept, &mut order, &mut by_order] {
            tree.insert(&["_id"])?;
        }
    }
    let (kept, order) = (kept.into_fields(), order.into_fields());
    let by_order = by_order.into_fields();
    let transform_by = by_order
        .iter()
        .map(|f| {
            let v = match (&f.sub, texts.get(&f.name)) {
                (Some(sub), _) => Bson::Document(transform(sub, true)),
                (None, Some(text)) => text.clone(),
                (None, None) => Bson::Boolean(true),
            };
            (f.name.clone(), v)
        })
        .collect();
    Some(ComputedProjection {
        fields,
        kept,
        order,
        transform_by,
    })
}

/// A computed field's value and its text in `transformBy`.
fn computed_value(v: &Bson) -> Option<(Computed, Bson)> {
    let op = match v {
        Bson::Document(d) if d.len() == 1 => {
            let (k, items) = d.iter().next()?;
            match k.as_str() {
                "$add" | "$multiply" => Some((k.as_str(), items)),
                _ => None,
            }
        }
        // A bare null is not an expression here.
        Bson::Document(_) | Bson::String(_) => None,
        _ => return None,
    };
    match op {
        Some((op, Bson::Array(items))) => {
            let args: Vec<Arg> = items.iter().map(arg_of).collect::<Option<_>>()?;
            let number = |c: &Bson| match c {
                Bson::Int32(_) | Bson::Int64(_) => true,
                Bson::Double(d) => d.is_finite(),
                _ => false,
            };
            let known = args.iter().all(|a| match a {
                Arg::Field(_) => true,
                Arg::Const(c) => number(c),
                _ => false,
            });
            if !known || !args.iter().any(|a| matches!(a, Arg::Field(_))) {
                return None;
            }
            let text: Vec<Bson> = args.iter().map(described).collect::<Option<_>>()?;
            let value = match op {
                "$add" => Computed::Add(args),
                _ => Computed::Mul(args),
            };
            Some((value, Bson::Document(doc! { op: text })))
        }
        Some(_) => None,
        None => {
            let arg = arg_of(v)?;
            let text = described(&arg)?;
            Some((Computed::Arg(arg), text))
        }
    }
}

/// `exprs` joined by `||` as mongod's balanced tree: the first half, then
/// the rest (three: `a || (b || c)`).
fn balanced_or(exprs: &[Expr]) -> Option<Expr> {
    balanced(exprs, BinOp::LogicOr)
}

/// `exprs` joined by `op` as mongod's balanced tree.
fn balanced(exprs: &[Expr], op: BinOp) -> Option<Expr> {
    match exprs {
        [] => None,
        [one] => Some(one.clone()),
        _ => {
            let (l, r) = exprs.split_at(exprs.len() / 2);
            Some(Expr::bin(op, balanced(l, op)?, balanced(r, op)?))
        }
    }
}

/// `$add`'s program: null when a field is null or missing, else the sum,
/// once every field is a number or a date and at most one is a date.
fn add_program(args: &[Arg], slot: &dyn Fn(&str) -> Option<Slot>) -> Option<Expr> {
    let fail = |code: i32, text: &str| {
        Expr::func(
            "fail",
            vec![
                Expr::Const(Some(Bson::Int32(code))),
                Expr::Const(Some(Bson::String(text.into()))),
            ],
        )
    };
    let int = |n: i32| Expr::Const(Some(Bson::Int32(n)));
    let mut nullish = Vec::new();
    let mut dates = Vec::new();
    let mut values = Vec::new();
    for arg in args {
        match arg {
            Arg::Field(f) => {
                let x = Expr::Slot(slot(f)?);
                nullish.push(Expr::fill_empty(
                    Expr::TypeMatch(Box::new(x.clone()), NULLISH_MASK),
                    Expr::Const(Some(Bson::Boolean(true))),
                ));
                dates.push(Expr::if_(
                    Expr::func("isNumber", vec![x.clone()]),
                    int(0),
                    Expr::if_(
                        Expr::func("isDate", vec![x.clone()]),
                        int(1),
                        fail(
                            7157723,
                            "only numbers and dates are allowed in an $add expression",
                        ),
                    ),
                ));
                values.push(x);
            }
            Arg::Const(c) => {
                dates.push(int(0));
                values.push(Expr::Const(Some(c.clone())));
            }
            _ => return None,
        }
    }
    let sum = |v: Vec<Expr>| v.into_iter().reduce(|l, r| Expr::bin(BinOp::Add, l, r));
    Some(Expr::if_(
        balanced_or(&nullish)?,
        Expr::null(),
        Expr::if_(
            Expr::bin(BinOp::Gt, sum(dates)?, int(1)),
            fail(7157722, "only one date allowed in an $add expression"),
            sum(values)?,
        ),
    ))
}

/// `$multiply`'s program: null when a field is null or missing, else the
/// product, once every field is a number (measured 8.2.11, 2026-12-07:
/// the checks are balanced trees, the product folds left in argument
/// order, constants in place).
fn mul_program(args: &[Arg], slot: &dyn Fn(&str) -> Option<Slot>) -> Option<Expr> {
    let mut nullish = Vec::new();
    let mut numbers = Vec::new();
    let mut values = Vec::new();
    for arg in args {
        match arg {
            Arg::Field(f) => {
                let x = Expr::Slot(slot(f)?);
                nullish.push(Expr::fill_empty(
                    Expr::TypeMatch(Box::new(x.clone()), NULLISH_MASK),
                    Expr::Const(Some(Bson::Boolean(true))),
                ));
                numbers.push(Expr::func("isNumber", vec![x.clone()]));
                values.push(x);
            }
            Arg::Const(c) => values.push(Expr::Const(Some(c.clone()))),
            _ => return None,
        }
    }
    let and = balanced(&numbers, BinOp::LogicAnd)?;
    let product = values
        .into_iter()
        .reduce(|l, r| Expr::bin(BinOp::Mul, l, r))?;
    Some(Expr::if_(
        balanced_or(&nullish)?,
        Expr::null(),
        Expr::if_(
            and,
            product,
            Expr::func(
                "fail",
                vec![
                    Expr::Const(Some(Bson::Int32(7157721))),
                    Expr::Const(Some(Bson::String(
                        "only numbers are allowed in an $multiply expression".into(),
                    ))),
                ],
            ),
        ),
    ))
}

impl ComputedProjection {
    /// The one field kept, if only one is: the scan reads it. With more,
    /// `makeBsonObj` takes them from the record.
    fn single(&self) -> Option<&SpecField> {
        match self.kept.as_slice() {
            [one] => Some(one),
            _ => None,
        }
    }

    /// The top-level fields the scan reads for it.
    fn reads(&self) -> BTreeSet<String> {
        let mut out: BTreeSet<String> = self.single().map(|f| f.name.clone()).into_iter().collect();
        for (_, value) in &self.fields {
            let args = match value {
                Computed::Arg(a) => std::slice::from_ref(a),
                Computed::Add(args) | Computed::Mul(args) => args.as_slice(),
            };
            out.extend(args.iter().filter_map(|a| match a {
                Arg::Field(f) => Some(f.clone()),
                _ => None,
            }));
        }
        out
    }

    /// As [`Projection::stage`]: a `project` binding each constant and
    /// `$add` (none when every value is a field's slot), then one of the
    /// object, all the one node's. With one field kept or none the object
    /// is a `newBsonObj`, the kept field first wherever the projection
    /// names it, a path's inner levels made by a `project` between the
    /// two; with more it is a `makeBsonObj` over `record`, each computed
    /// field an `Add` in its place (measured 8.2.11, 2026-11-29 and
    /// 2026-11-30).
    fn stage(
        &self,
        fields: &[(String, Slot)],
        record: Slot,
        node: u32,
        slots: &mut Slots,
        input: Stage,
        plan: Document,
    ) -> Option<(Stage, Slot, Document)> {
        let by_name = slots_by_name(fields);
        let slot = |f: &str| by_name.get(f).copied();
        let project = |binds: Vec<(Slot, Expr)>, input: Stage| Stage::Project {
            node,
            binds,
            input: Box::new(input),
        };
        let mut binds = Vec::new();
        let mut values = Vec::new();
        for (name, value) in &self.fields {
            let value = match value {
                Computed::Arg(Arg::Field(f)) => {
                    values.push((name, slot(f)?));
                    continue;
                }
                Computed::Arg(Arg::Const(c)) => Expr::Const(Some(c.clone())),
                Computed::Arg(_) => return None,
                Computed::Add(args) => add_program(args, &slot)?,
                Computed::Mul(args) => mul_program(args, &slot)?,
            };
            let s = slots.next();
            binds.push((s, value));
            values.push((name, s));
        }
        let mut input = if binds.is_empty() {
            input
        } else {
            project(binds, input)
        };
        let object = if self.kept.len() > 1 {
            let spec = Expr::AddSpec {
                fields: self.order.clone(),
                added: self.fields.iter().map(|(n, _)| n.clone()).collect(),
            };
            let mut args = vec![spec, Expr::Slot(record)];
            args.extend(values.iter().map(|(_, s)| Expr::Slot(*s)));
            Expr::func("makeBsonObj", args)
        } else {
            if let Some(field) = self.single() {
                let mut s = slot(&field.name)?;
                if let Some(sub) = &field.sub {
                    let spec = Expr::ObjSpec {
                        fields: sub.clone(),
                        open: false,
                        top: false,
                    };
                    let inner = slots.next();
                    let value = Expr::func("makeBsonObj", vec![spec, Expr::Slot(s)]);
                    input = project(vec![(inner, value)], input);
                    s = inner;
                }
                values.insert(0, (&field.name, s));
            }
            let args = values
                .iter()
                .flat_map(|(name, s)| {
                    [
                        Expr::Const(Some(Bson::String(name.to_string()))),
                        Expr::Slot(*s),
                    ]
                })
                .collect();
            Expr::func("newBsonObj", args)
        };
        let result = slots.next();
        let root = project(vec![(result, object)], input);
        let plan = doc! {
            "stage": "PROJECTION_DEFAULT",
            "planNodeId": node as i32,
            "transformBy": self.transform_by.clone(),
            "inputStage": plan,
        };
        Some((root, result, plan))
    }
}

/// The plan for the `find` whose query is `front` and whose projection is
/// `spec` (`None` or empty: none), over the collection whose UUID is `uuid`.
pub(super) fn build(uuid: &str, front: &Front, spec: Option<&Document>) -> Option<Plan> {
    unsorted(uuid, front, spec, None, false, false, &mut Slots(0)).map(|on| on.plan)
}

/// A query's plan, as a `$lookup` builds on it (RM-827).
pub(super) struct Under {
    pub plan: Plan,
    /// The node id of its top stage.
    pub node: u32,
    /// The frame ids it took: the filter's, one per `$add` a projection
    /// computes, a path sort key's, and two for the `let` of a sort's skip
    /// and limit (measured 8.2.11, 2026-11-30).
    pub frames: u32,
    /// The query's collator's slot, when the sort under the query took it
    /// for its keys (`collComparisonKey`).
    pub collator: Option<Slot>,
}

/// [`build`], its slots taken from `slots`.
pub(super) fn unsorted(
    uuid: &str,
    front: &Front,
    spec: Option<&Document>,
    reads: Option<&BTreeSet<String>>,
    nothing: bool,
    collated: bool,
    slots: &mut Slots,
) -> Option<Under> {
    let filter_frames = front.filter.as_ref().map_or(0, |f| f.frames());
    let Some(spec) = spec.filter(|p| !p.is_empty()) else {
        let Scanned {
            root,
            record,
            env,
            query_plan,
            collator,
            ..
        } = scan(front, uuid, Default::default(), slots)?;
        return Some(Under {
            plan: Plan {
                root,
                result: record,
                env,
                query_plan,
                eof: false,
                collation: None,
            },
            node: front.nodes(),
            frames: filter_frames,
            collator,
        });
    };
    let p = projection(spec);
    let c = match &p {
        Some(_) => None,
        None => Some(computed(spec)?),
    };
    // One field kept: `newBsonObj` of the field the scan reads. Under a
    // join a `$group` reads several: the scan reads those (RM-827).
    let several = p.as_ref().is_some_and(|p| p.single().is_none());
    let read: BTreeSet<String> = match &c {
        None if several && reads.is_some() => reads?.clone(),
        Some(c) => c.reads(),
        None => p
            .as_ref()?
            .single()
            .map(|f| f.name.clone())
            .into_iter()
            .collect(),
    };
    // The projection sits over the skip and under the limit: the scan
    // builds the skip, the limit goes on top here, so with both the skip
    // takes the first slot, the projection the next and the limit the
    // last (measured 8.2.11, 2026-11-28).
    let under = Front {
        range: None,
        parsed: front.parsed.clone(),
        filter: front.filter.clone(),
        skip: front.skip,
        limit: 0,
        spent: false,
        seek: front.seek.clone(),
    };
    let Scanned {
        root,
        record,
        fields,
        mut env,
        query_plan,
        collator,
    } = scan(&under, uuid, read, slots)?;
    // Under a collation its slot is the first after the scan's and its
    // paging's, ahead of the projection's (measured 8.2.11, RM-1087).
    let collator = collator.or_else(|| collated.then(|| slots.next()));
    let node = under.nodes() + 1;
    // A field the parent asks of the projection that it does not keep (the
    // `as` field of a join a `$group` reads) is the plan's shared Nothing
    // slot, an environment slot taken after the child's and before the
    // projection's own (measured 8.2.11, RM-827).
    if nothing {
        env.push((slots.next(), "Nothing (nothing)".to_string()));
    }
    let (mut root, result, mut query_plan) = match &c {
        Some(c) => c.stage(&fields, record, node, slots, root, query_plan)?,
        None => p?.stage(&fields, record, node, slots, root, query_plan)?,
    };
    let adds = c.as_ref().map_or(0, |c| {
        let adds = c
            .fields
            .iter()
            .filter(|(_, v)| matches!(v, Computed::Add(_) | Computed::Mul(_)));
        adds.count() as u32
    });
    if front.limit > 0 {
        let limit = slots.next();
        let at = (limit, front.limit);
        env.push((limit, front.limit.to_string()));
        root = Stage::LimitSkip {
            node: node + 1,
            limit: Some(at),
            skip: None,
            input: Box::new(root),
        };
        query_plan = doc! {
            "stage": "LIMIT",
            "planNodeId": (node + 1) as i32,
            "limitAmount": super::number(front.limit),
            "inputStage": query_plan,
        };
    }
    Some(Under {
        plan: Plan {
            root,
            result,
            env,
            query_plan,
            eof: false,
            collation: None,
        },
        node: node + u32::from(front.limit > 0),
        frames: filter_frames + adds,
        collator,
    })
}

/// [`build_covered`] as a `$lookup` builds on it (RM-827): the join's
/// outer side is the covered projection, whose node is the last of the
/// plan's. Nothing but the index scan and its projection is measured under
/// a join: no skip, limit, key filter or computed field.
pub(super) fn covered_under(
    uuid: &str,
    front: &Front,
    spec: &Document,
    nothing: bool,
) -> Option<Under> {
    let seek = front.seek.as_ref()?;
    if seek.fetch_filter.is_some() || projection(spec).is_none() {
        return None;
    }
    let plan = covered(uuid, front, spec, nothing)?;
    let node = u32::try_from(plan.query_plan.get_i32("planNodeId").ok()?).ok()?;
    Some(Under {
        plan,
        node,
        frames: 0,
        collator: None,
    })
}

/// The plan for the `find` whose query `front` an index scan answers and
/// whose projection `spec` it covers (`PROJECTION_COVERED`): the `ixseek`
/// reads each key field the projection keeps into a slot, none of the
/// fetch's, and `makeBsonObj` over null adds them, in the key's order
/// whatever the projection's. The skip is planned over the index scan,
/// its constant's slot after the fields', and the limit over the
/// projection, its slot the last (measured 8.2.11, 2026-11-30).
///
/// A projection that computes fields, each a key field (`{_id: 0, z:
/// "$x"}`), is a `PROJECTION_DEFAULT` over the `IXSCAN`: `newBsonObj` of
/// the fields kept, in the key's order, then the computed ones in the
/// projection's, each the slot of the key field it names (measured
/// 8.2.11, 2026-12-07).
pub(super) fn build_covered(uuid: &str, front: &Front, spec: &Document) -> Option<Plan> {
    covered(uuid, front, spec, false)
}

/// [`build_covered`], with `nothing`: a `$group` after a `$lookup` reads a
/// field the projection drops, which the plan asks of it as its shared
/// `Nothing` environment slot, taken after the key fields' and before the
/// projection's own (measured 8.2.11, RM-10085).
fn covered(uuid: &str, front: &Front, spec: &Document, nothing: bool) -> Option<Plan> {
    let seek = front.seek.as_ref()?;
    if seek.fetched || seek.keys.multikey {
        return None;
    }
    // The projection: what it keeps (by name) and computes (name, field).
    let (kept, made, transform_by, plain) = match projection(spec) {
        Some(p) => {
            if !p.inclusion {
                return None;
            }
            // A path's leaves are the key fields it reads, by their dotted
            // names (RM-10076).
            let names = leaf_paths(&p.fields);
            (names, Vec::new(), p.transform_by, Some(p.fields))
        }
        None => {
            let c = computed(spec)?;
            let mut made = Vec::new();
            for (name, value) in &c.fields {
                match value {
                    Computed::Arg(Arg::Field(f)) => made.push((name.clone(), f.clone())),
                    _ => return None,
                }
            }
            if c.kept.iter().any(|f| f.sub.is_some()) {
                return None;
            }
            let kept: Vec<String> = c.kept.iter().map(|f| f.name.clone()).collect();
            (kept, made, c.transform_by, None)
        }
    };
    let mut slots = Slots(0);
    let several = interval_slots(seek, &mut slots);
    let record_id = slots.next();
    let mut fields = Tree::default();
    let mut columns = Vec::new();
    let mut by_key: Vec<(&str, Slot)> = Vec::new();
    let mut kept_keys = 0;
    // The fields the key filter reads: the `ixseek` reads their columns
    // beside the projection's, in key order, though the projection keeps
    // none of them (RM-10078).
    let filtered: Vec<String> = match (&seek.fetch_filter, &front.filter) {
        (Some(_), Some(filter)) => filter.fields().into_iter().collect(),
        _ => Vec::new(),
    };
    for (at, (name, _)) in seek.keys.fields.iter().enumerate() {
        let is_kept = kept.iter().any(|k| k == name);
        if is_kept || made.iter().any(|(_, f)| f == name) || filtered.contains(name) {
            let s = slots.next();
            columns.push((at, s));
            by_key.push((name.as_str(), s));
            if is_kept {
                // The spec's fields are in the index's key order, a path's
                // levels under its first component.
                let parts: Vec<&str> = name.split('.').collect();
                fields.insert(&parts)?;
                kept_keys += 1;
            }
        }
    }
    if kept_keys != kept.len() {
        return None;
    }
    let fields = fields.into_fields();
    let slot_of = |f: &str| by_key.iter().find(|(n, _)| *n == f).map(|(_, s)| *s);
    let mut made_slots = Vec::new();
    for (name, f) in &made {
        made_slots.push((name.clone(), slot_of(f)?));
    }
    // The values in the order `buildMakeObjSpecImpl` numbers them: a
    // path's levels before the fields beside it.
    let leaves = numbered_leaves(&fields);
    let values: Vec<Slot> = leaves.iter().filter_map(|l| slot_of(l)).collect();
    // What the index left of the query is checked on the keys' slots, a
    // `filter` of the `IXSCAN`'s own node; one on a field the projection
    // does not read is unmeasured.
    let predicate = match (&seek.fetch_filter, &front.filter) {
        (None, _) => None,
        (Some(_), Some(filter)) => Some(filter.key_program(&slot_of)?),
        (Some(_), None) => return None,
    };
    let mut env = Vec::new();
    let mut root = index_seeks(seek, uuid, several, record_id, None, columns, &mut env);
    if let Some(predicate) = predicate {
        root = Stage::Filter {
            node: 1,
            predicate,
            input: Box::new(root),
        };
    }
    let mut query_plan = doc! { "stage": "IXSCAN", "planNodeId": 1 };
    query_plan.extend(seek.described.clone());
    let mut node = 1;
    if front.skip > 0 {
        node += 1;
        let skip = slots.next();
        env.push((skip, front.skip.to_string()));
        root = Stage::LimitSkip {
            node,
            limit: None,
            skip: Some((skip, front.skip)),
            input: Box::new(root),
        };
        query_plan = doc! {
            "stage": "SKIP",
            "planNodeId": node as i32,
            "skipAmount": super::number(front.skip),
            "inputStage": query_plan,
        };
    }
    node += 1;
    if nothing {
        env.push((slots.next(), "Nothing (nothing)".to_string()));
    }
    let result = slots.next();
    let (object, stage) = if plain.is_some() {
        let spec = Expr::AddSpec {
            added: leaves,
            fields,
        };
        let mut args = vec![spec, Expr::Const(Some(Bson::Null))];
        args.extend(values.into_iter().map(Expr::Slot));
        (
            Expr::func("makeBsonObj", args),
            if kept.iter().any(|k| k.contains('.')) {
                "PROJECTION_DEFAULT"
            } else {
                "PROJECTION_COVERED"
            },
        )
    } else {
        let named = fields
            .iter()
            .map(|f| f.name.clone())
            .zip(values)
            .chain(made_slots);
        let args = named
            .flat_map(|(name, s)| [Expr::Const(Some(Bson::String(name))), Expr::Slot(s)])
            .collect();
        (Expr::func("newBsonObj", args), "PROJECTION_DEFAULT")
    };
    root = Stage::Project {
        node,
        binds: vec![(result, object)],
        input: Box::new(root),
    };
    query_plan = doc! {
        "stage": stage,
        "planNodeId": node as i32,
        "transformBy": transform_by,
        "inputStage": query_plan,
    };
    if front.limit > 0 {
        node += 1;
        let limit = slots.next();
        env.push((limit, front.limit.to_string()));
        root = Stage::LimitSkip {
            node,
            limit: Some((limit, front.limit)),
            skip: None,
            input: Box::new(root),
        };
        query_plan = doc! {
            "stage": "LIMIT",
            "planNodeId": node as i32,
            "limitAmount": super::number(front.limit),
            "inputStage": query_plan,
        };
    }
    Some(Plan {
        root,
        result,
        env,
        query_plan,
        eof: false,
        collation: None,
    })
}

/// The plan for the `find` whose query is `front`, sorted on `keys`
/// (fields, or paths of `traverseP`s (`path_key`), each `true` when descending), with `limit` (0: none)
/// as the sort's top-k: `buildSort` puts a `project` of each key's
/// `getSortKeyAsc` / `getSortKeyDesc` and a `sort` over the scan, both the
/// `SORT` node's, the scan reading the keys' fields (in name order) before
/// the filter's. Two keys or more add the parallel-arrays check, the
/// project's last slot: an `||` of two `isArray`s for two keys, a sum of
/// `<=>`s for more (measured 8.2.11, 2026-11-28). A skip alone is a
/// `limitskip none` over the sort, its own `SKIP` node, its constant in
/// the slot after the sort's (measured 8.2.11, 2026-11-28). A skip and a
/// limit both make the sort's top-k `skip + limit`, printed as a `let` of
/// the two slots (the limit's, then the skip's) guarded by `typeMatch`,
/// its frame the one after the filter's, and the skip a `limitskip none`
/// over the sort on the skip's slot, with no limit stage (measured 8.2.11,
/// 2026-11-28). The skip's slot comes before the limit's, as on x86-64. Over a
/// `FETCH` of an `IXSCAN`, its `seek` reads the fields (measured 8.2.11,
/// 2026-11-30); `None` over a `seek` that is no `find`'s.
///
/// A projection `spec` of top-level fields goes where mongod's planner
/// puts it (measured 8.2.11, 2026-11-28): under the sort, its node the
/// scan's next and its object what the sort carries, when the sort has no
/// limit and the projection keeps every key; otherwise over the sort and
/// its skip, the sort carrying the record (or, for one field kept, that
/// field's slot, the scan reading it with the keys).
pub(super) fn build_sorted(
    uuid: &str,
    front: &Front,
    keys: &[(String, bool)],
    spec: Option<&Document>,
) -> Option<Plan> {
    sorted(uuid, front, keys, spec, false, &mut Slots(0)).map(|on| on.plan)
}

/// [`build_sorted`], its slots taken from `slots`: what a `$lookup` over
/// the sort builds on (RM-827).
pub(super) fn sorted(
    uuid: &str,
    front: &Front,
    keys: &[(String, bool)],
    spec: Option<&Document>,
    collated: bool,
    slots: &mut Slots,
) -> Option<Under> {
    sorted_for(uuid, front, keys, spec, collated, slots, None).map(|(under, _)| under)
}

/// [`sorted`] under a `$group` that reads `group`'s fields (RM-10022): no
/// projection, the scan reads the keys' fields and the group's in name
/// order, and the sort carries the group's fields' slots, which come back
/// with the plan.
pub(super) fn sorted_for(
    uuid: &str,
    front: &Front,
    keys: &[(String, bool)],
    spec: Option<&Document>,
    collated: bool,
    slots: &mut Slots,
    group: Option<&BTreeSet<String>>,
) -> Option<(Under, Vec<(String, Slot)>)> {
    // A projection that computes fields sits over the sort, which orders by
    // the documents' own fields (RM-10077).
    let (p, cp) = match spec.filter(|p| !p.is_empty()) {
        Some(spec) => match projection(spec) {
            Some(p) => (Some(p), None),
            None => (None, Some(computed(spec)?)),
        },
        None => (None, None),
    };
    if cp.is_some() && (collated || group.is_some() || (front.skip > 0 && front.limited())) {
        return None;
    }
    if front.seek.as_ref().is_some_and(|s| s.skip_under.is_none())
        || keys.is_empty()
        || keys
            .iter()
            .any(|(f, _)| f.split('.').any(str::is_empty) || f.starts_with('$'))
    {
        return None;
    }
    let paths = keys.iter().filter(|(f, _)| f.contains('.')).count() as u32;
    // A path's parallel-arrays check is measured only for two levels.
    if keys.len() > 1 && keys.iter().any(|(f, _)| f.split('.').count() > 2) {
        return None;
    }
    let under = Front {
        range: None,
        parsed: front.parsed.clone(),
        filter: front.filter.clone(),
        skip: 0,
        limit: 0,
        spent: false,
        seek: front.seek.clone(),
    };
    let mut read: BTreeSet<String> = keys.iter().map(|(f, _)| path_root(f).to_string()).collect();
    // Two keys under one root field (`d.e`, `d.f`): `makeSortKeysPlan`
    // calls `generateSortKey` (or, under a limit, `generateCheapSortKey`)
    // on the whole object instead of traversing the fields, and the scan
    // reads none of the keys' fields (RM-10075).
    let generated = read.len() != keys.len();
    if generated {
        if collated || group.is_some() || (front.skip > 0 && front.limited()) {
            return None;
        }
        read.clear();
    }
    let before = p.as_ref().filter(|p| front.limit <= 0 && p.keeps(keys));
    let after = p.as_ref().filter(|_| before.is_none());
    // Under the sort, a path projection builds the keys' first levels anew:
    // a key under one of them is read back from the projection's object
    // (`getField`), not from the scan, which then does not read it. A
    // projection of one path under the sort is not measured.
    let rebuilt: BTreeSet<&str> = match before {
        Some(p) if p.nested() => p.nested_roots(),
        _ => BTreeSet::new(),
    };
    if !rebuilt.is_empty() && (before.is_some_and(|p| p.single().is_some())) {
        return None;
    }
    for root in &rebuilt {
        if keys.iter().all(|(k, _)| path_root(k) != *root) {
            continue;
        }
        read.remove(*root);
    }
    if let Some(cp) = &cp {
        read.extend(cp.reads());
    }
    if let Some(field) = p.as_ref().and_then(Projection::single) {
        read.insert(field.name.clone());
    }
    if let Some(reads) = group {
        if p.is_some() || reads.iter().any(|f| f.contains('.')) {
            return None;
        }
        read.extend(reads.iter().cloned());
    }
    let Scanned {
        root,
        record,
        fields,
        mut env,
        query_plan,
        collator: filter_collator,
    } = scan(&under, uuid, read, slots)?;
    // Under a collation the collator's slot is the first after the scan's
    // (measured 8.2.11, RM-1062: `[s3 = a, s4 = b]`, then `s5`).
    // A string comparison in the filter took it already (RM-1087).
    let collator = collated.then(|| filter_collator.unwrap_or_else(|| slots.next()));
    let mut node = under.nodes() + 1;
    // A group's dependency projection under an unpaged sort that keeps the
    // sort's keys: a node of the plan, no stage of the slot plan (the scan
    // reads those fields), as a paged sort has none (measured 8.2.11,
    // 2026-12-16).
    let query_plan = match group {
        Some(reads) if projects_under_sort(front, keys, reads) => {
            let mut transform = Document::new();
            for f in reads {
                transform.insert(f.clone(), true);
            }
            transform.insert("_id", false);
            let plan = doc! {
                "stage": "PROJECTION_SIMPLE",
                "planNodeId": node as i32,
                "transformBy": transform,
                "inputStage": query_plan,
            };
            node += 1;
            plan
        }
        _ => query_plan,
    };
    // The projection under the sort: its object is what the sort carries.
    let (root, carried, query_plan) = match before {
        Some(p) => {
            let (root, result, plan) = p.stage(&fields, record, node, slots, root, query_plan)?;
            node += 1;
            (root, result, plan)
        }
        None => {
            // One field kept over the sort: the sort carries its slot.
            let carried = match after.and_then(Projection::single) {
                Some(f) => fields.iter().find(|(n, _)| *n == f.name)?.1,
                None => record,
            };
            (root, carried, query_plan)
        }
    };
    let mut root = root;
    let mut sources = Vec::new();
    if !generated {
        // The slot each key is read from: the scan's, or for a first level
        // the projection rebuilt, a `getField` of its object, the
        // projection's own node's `project` (measured 8.2.11, 2026-12-18).
        let mut again: Vec<(&str, Slot)> = Vec::new();
        let mut binds = Vec::new();
        for (field, _) in keys {
            let top = path_root(field);
            if rebuilt.contains(top) {
                if !again.iter().any(|(n, _)| *n == top) {
                    let slot = slots.next();
                    binds.push((
                        slot,
                        Expr::func(
                            "getField",
                            vec![
                                Expr::Slot(carried),
                                Expr::Const(Some(Bson::String(top.to_string()))),
                            ],
                        ),
                    ));
                    again.push((top, slot));
                }
                sources.push(again.iter().find(|(n, _)| *n == top)?.1);
            } else {
                sources.push(fields.iter().find(|(n, _)| n == top)?.1);
            }
        }
        if !binds.is_empty() {
            root = Stage::Project {
                node: node - 1,
                binds,
                input: Box::new(root),
            };
        }
    }
    // The frames after the filter's. mongod spends some on each path key
    // before the ones it prints: two per level below the root, and, with
    // two keys or more, two per path less one; and one after them
    // (measured 8.2.11, 2026-11-29: `{d.e}`, `{d.e.f}`, `{d.e.f.g}`,
    // `{x, d.e}`, `{d.e, x, y}`, `{d.e, f.g}`, with filters of one to
    // three predicates).
    let first = 2 + under.filter.as_ref().map_or(0, |f| f.frames());
    let mut frames = first
        + keys
            .iter()
            .map(|(f, _)| 2 * (f.split('.').count() as u32 - 1))
            .sum::<u32>();
    if keys.len() > 1 && paths > 0 {
        frames += 2 * paths - 1;
    }
    let mut binds = Vec::new();
    let mut sort_keys = Vec::new();
    let mut root = root;
    if generated {
        // The object the key is read from: the projection's under the
        // sort, else the record.
        let object = if before.is_some() { carried } else { record };
        let spec = || Expr::SortSpec(keys.to_vec());
        let full = slots.next();
        if front.limited() {
            // The cheap key, an array, and a slot for each component.
            root = Stage::Project {
                node,
                binds: vec![(
                    full,
                    Expr::func("generateCheapSortKey", vec![spec(), Expr::Slot(object)]),
                )],
                input: Box::new(root),
            };
            for (at, (_, desc)) in keys.iter().enumerate() {
                let key = slots.next();
                binds.push((
                    key,
                    Expr::func(
                        "sortKeyComponentVectorGetElement",
                        vec![Expr::Slot(full), Expr::Const(Some(Bson::Int32(at as i32)))],
                    ),
                ));
                sort_keys.push((key, *desc));
            }
        } else {
            // The whole key, a KeyString that carries the directions.
            binds.push((
                full,
                Expr::func("generateSortKey", vec![spec(), Expr::Slot(object)]),
            ));
            sort_keys.push((full, false));
        }
    }
    for ((field, desc), source) in keys.iter().zip(&sources) {
        let key = slots.next();
        let get = if *desc {
            "getSortKeyDesc"
        } else {
            "getSortKeyAsc"
        };
        let rest: Vec<&str> = field.split('.').skip(1).collect();
        let value = if rest.is_empty() {
            match collator {
                // `collComparisonKey(getSortKeyDesc(s3, s4), s4)`.
                Some(c) => Expr::func(
                    "collComparisonKey",
                    vec![
                        Expr::func(get, vec![Expr::Slot(*source), Expr::Slot(c)]),
                        Expr::Slot(c),
                    ],
                ),
                None => Expr::func(get, vec![Expr::Slot(*source)]),
            }
        } else {
            let key = path_key(
                Expr::Slot(*source),
                Expr::Slot(*source),
                &rest,
                *desc,
                collator,
                &mut frames,
            );
            match collator {
                // The whole path key under `collComparisonKey` too
                // (measured 8.2.11, RM-1087).
                Some(c) => Expr::func("collComparisonKey", vec![key, Expr::Slot(c)]),
                None => key,
            }
        };
        binds.push((key, value));
        sort_keys.push((key, *desc));
    }
    let let_frame = if paths > 0 { frames + 1 } else { first };
    if sources.len() > 1 {
        let is_array = |i: usize| {
            let s = Expr::Slot(sources[i]);
            let any = match keys[i].0.split_once('.') {
                None => Expr::func("isArray", vec![s]),
                Some((_, rest)) => Expr::bin(
                    BinOp::LogicOr,
                    Expr::func("isArray", vec![s.clone()]),
                    Expr::func(
                        "isArray",
                        vec![Expr::func(
                            "getField",
                            vec![s, Expr::Const(Some(Bson::String(rest.to_string())))],
                        )],
                    ),
                ),
            };
            Expr::fill_empty(any, Expr::Const(Some(Bson::Boolean(false))))
        };
        let fail = Expr::func(
            "fail",
            vec![
                Expr::Const(Some(Bson::Int32(2))),
                Expr::Const(Some(Bson::String(
                    "cannot sort with keys that are parallel arrays".into(),
                ))),
            ],
        );
        let ok = if sources.len() == 2 {
            Expr::bin(
                BinOp::LogicOr,
                Expr::Not(Box::new(is_array(0))),
                Expr::Not(Box::new(is_array(1))),
            )
        } else {
            let count = (0..sources.len())
                .map(|s| {
                    Expr::bin(
                        BinOp::Cmp3w,
                        is_array(s),
                        Expr::Const(Some(Bson::Boolean(false))),
                    )
                })
                .reduce(|l, r| Expr::bin(BinOp::Add, l, r))?;
            Expr::bin(BinOp::Lte, count, Expr::Const(Some(Bson::Int32(1))))
        };
        binds.push((slots.next(), Expr::bin(BinOp::LogicOr, ok, fail)));
    }
    let project = Stage::Project {
        node,
        binds,
        input: Box::new(root),
    };
    // The skip's slot before the limit's, as x86-64 mongod numbers them
    // (8.2.11 and 8.2.12 on Linux x86-64, the exemplar build: `env: { s6 =
    // <skip>, s7 = <limit> }`); arm64's 8.2.11 numbers the limit's first,
    // on macOS (measured 2026-11-28, PR #3151) and on Linux (2026-11-30).
    let skip = (front.skip > 0).then(|| {
        let s = slots.next();
        env.push((s, front.skip.to_string()));
        (s, front.skip)
    });
    // A spent limit is a limit of 0, which the sort's top-k still counts.
    let limit = front.limited().then(|| {
        let s = slots.next();
        env.push((s, front.limit.to_string()));
        (s, front.limit)
    });
    let (limit, limit_expr) = match (limit, skip) {
        (Some((l, n)), Some((s, k))) => {
            let frame = let_frame;
            let sum = Expr::bin(BinOp::Add, Expr::Slot(l), Expr::Slot(s));
            let guarded = Expr::if_(
                Expr::TypeMatch(Box::new(Expr::local(frame, false)), 262_144),
                Expr::func("makeOwn", vec![Expr::local(frame, true)]),
                Expr::Int64(i64::MAX),
            );
            (
                Some((l, n.saturating_add(k))),
                Some(Expr::let_(frame, sum, guarded)),
            )
        }
        (limit, _) => (limit, None),
    };
    let by_name = slots_by_name(&fields);
    let outputs: Vec<Slot> = match (group, &cp) {
        (Some(reads), _) => reads
            .iter()
            .map(|f| by_name.get(f.as_str()).copied())
            .collect::<Option<_>>()?,
        // What the computing projection reads after the sort: the record,
        // or the one field it keeps, and each field it computes from, in
        // slot order (measured 8.2.11, 2026-12-18).
        (None, Some(cp)) => {
            let mut out = BTreeSet::new();
            match (cp.kept.len(), cp.single()) {
                (_, Some(field)) => {
                    out.insert(fields.iter().find(|(n, _)| *n == field.name)?.1);
                }
                (0, None) => {}
                _ => {
                    out.insert(record);
                }
            }
            for name in cp.reads() {
                out.insert(*by_name.get(&*name)?);
            }
            out.into_iter().collect()
        }
        (None, None) => vec![carried],
    };
    let root = Stage::Sort {
        node,
        keys: sort_keys,
        outputs,
        limit,
        limit_expr,
        input: Box::new(project),
    };
    let mut pattern = Document::new();
    for (field, desc) in keys {
        pattern.insert(field.clone(), if *desc { -1 } else { 1 });
    }
    let mut sort = doc! {
        "stage": "SORT",
        "planNodeId": node as i32,
        "sortPattern": pattern,
        "memLimit": super::super::node::mem_limit(),
    };
    if let Some((_, n)) = limit {
        sort.insert("limitAmount", super::number(n));
    }
    sort.insert("type", "simple");
    sort.insert("inputStage", query_plan);
    let (root, query_plan) = if let Some((s, _)) = skip {
        let root = Stage::LimitSkip {
            node: node + 1,
            limit: None,
            skip: Some((s, front.skip)),
            input: Box::new(root),
        };
        let plan = doc! {
            "stage": "SKIP",
            "planNodeId": (node + 1) as i32,
            "skipAmount": super::number(front.skip),
            "inputStage": sort,
        };
        (root, plan)
    } else {
        (root, sort)
    };
    let top = node + u32::from(skip.is_some());
    let (root, result, query_plan) = match (after, &cp) {
        (Some(p), _) => p.stage(&fields, record, top + 1, slots, root, query_plan)?,
        (None, Some(cp)) => cp.stage(&fields, record, top + 1, slots, root, query_plan)?,
        (None, None) => (root, carried, query_plan),
    };
    let top = top + u32::from(after.is_some() || cp.is_some());
    // `let_frame` is the second frame after those taken so far.
    let paged = front.skip > 0 && front.limited();
    Some((
        Under {
            plan: Plan {
                root,
                result,
                env,
                query_plan,
                eof: false,
                collation: None,
            },
            node: top,
            frames: let_frame - 2 + if paged { 2 } else { 0 },
            collator,
        },
        fields,
    ))
}

/// Whether the dependency projection of a group's fields is under its
/// sort (a `PROJECTION_SIMPLE` of the plan, no stage of the slot plan):
/// the sort is unpaged and the fields keep its keys. Otherwise the
/// projection is over the sort, which carries only the fields the group
/// reads (measured 8.2.11, 2026-12-16).
pub(super) fn projects_under_sort(
    front: &Front,
    keys: &[(String, bool)],
    reads: &BTreeSet<String>,
) -> bool {
    !front.limited() && !reads.is_empty() && keys.iter().all(|(k, _)| reads.contains(path_root(k)))
}

/// The plan for the `find` whose query is `front`, an index scan that
/// covers its plain inclusion `spec` (`PROJECTION_COVERED`), sorted on
/// `keys`, all fields of the key (RM-543).
///
/// With the keys kept and no limit mongod's `buildSort` takes the generic
/// path: the projection under the sort, so `makeBsonObj` of the fields the
/// `ixseek` read, then the sort's `project` of each key's `getSortKeyAsc` /
/// `getSortKeyDesc` of the key field's slot (and the parallel-arrays check
/// for two or more), both the `SORT` node's, the result the slot the sort
/// carries. A skip is a `limitskip none` over the sort, its slot after the
/// keys' (measured 8.2.11, 2026-12-14).
///
/// With a limit, or a key the projection drops, the projection is over the
/// sort and `buildSortCovered` builds it: the `ixseek` reads every field of
/// the key the projection or the sort needs, the sort's `project` is each
/// key's slot `?: null`, and the sort carries all the slots read (its
/// limit's slot after the keys', then a skip's `limitskip`, then the
/// projection's). A skip with a limit is not built: its two slots' order
/// differs between mongod's platforms.
pub(super) fn build_sorted_covered(
    uuid: &str,
    front: &Front,
    keys: &[(String, bool)],
    spec: &Document,
) -> Option<Plan> {
    let seek = front.seek.as_ref()?;
    if seek.fetched || seek.keys.multikey || keys.is_empty() {
        return None;
    }
    let p = projection(spec)?;
    if !p.inclusion
        || p.nested()
        || keys
            .iter()
            .any(|(f, _)| f.is_empty() || f.contains('.') || f.starts_with('$'))
    {
        return None;
    }
    let distinct: BTreeSet<&str> = keys.iter().map(|(f, _)| f.as_str()).collect();
    if distinct.len() != keys.len() {
        return None;
    }
    let under = front.limit <= 0 && p.keeps(keys);
    if !under && front.skip > 0 && front.limit > 0 {
        return None;
    }
    let kept: Vec<String> = p.fields.iter().map(|f| f.name.clone()).collect();
    let mut slots = Slots(0);
    let several = interval_slots(seek, &mut slots);
    let record_id = slots.next();
    let mut fields = Vec::new();
    let mut columns = Vec::new();
    let mut by_key: Vec<(&str, Slot)> = Vec::new();
    for (at, (name, _)) in seek.keys.fields.iter().enumerate() {
        let is_kept = kept.iter().any(|k| k == name);
        if is_kept || keys.iter().any(|(f, _)| f == name) {
            let s = slots.next();
            columns.push((at, s));
            by_key.push((name.as_str(), s));
            if is_kept {
                fields.push(SpecField {
                    name: name.clone(),
                    sub: None,
                });
            }
        }
    }
    if fields.len() != kept.len() {
        return None;
    }
    let slot_of = |f: &str| by_key.iter().find(|(n, _)| *n == f).map(|(_, s)| *s);
    let values: Vec<Slot> = fields.iter().filter_map(|f| slot_of(&f.name)).collect();
    let sources: Vec<Slot> = keys
        .iter()
        .map(|(f, _)| slot_of(f))
        .collect::<Option<_>>()?;
    let carried: Vec<Slot> = by_key.iter().map(|(_, s)| *s).collect();
    let predicate = match (&seek.fetch_filter, &front.filter) {
        (None, _) => None,
        (Some(_), Some(filter)) => Some(filter.key_program(&slot_of)?),
        (Some(_), None) => return None,
    };
    let mut env = Vec::new();
    let mut root = index_seeks(seek, uuid, several, record_id, None, columns, &mut env);
    if let Some(predicate) = predicate {
        root = Stage::Filter {
            node: 1,
            predicate,
            input: Box::new(root),
        };
    }
    let mut query_plan = doc! { "stage": "IXSCAN", "planNodeId": 1 };
    query_plan.extend(seek.described.clone());
    let mut pattern = Document::new();
    for (field, desc) in keys {
        pattern.insert(field.clone(), if *desc { -1 } else { 1 });
    }
    let sort_plan = |limit: Option<i64>, node: u32, input: Document| {
        let mut sort = doc! {
            "stage": "SORT",
            "planNodeId": node as i32,
            "sortPattern": pattern.clone(),
            "memLimit": super::super::node::mem_limit(),
        };
        if let Some(n) = limit {
            sort.insert("limitAmount", super::number(n));
        }
        sort.insert("type", "default");
        sort.insert("inputStage", input);
        sort
    };
    let skip_plan = |node: u32, input: Document| {
        doc! {
            "stage": "SKIP",
            "planNodeId": node as i32,
            "skipAmount": super::number(front.skip),
            "inputStage": input,
        }
    };
    let object = |slots: &mut Slots| {
        let result = slots.next();
        let spec_expr = Expr::AddSpec {
            added: fields.iter().map(|f| f.name.clone()).collect(),
            fields: fields.clone(),
        };
        let mut args = vec![spec_expr, Expr::Const(Some(Bson::Null))];
        args.extend(values.iter().copied().map(Expr::Slot));
        (result, Expr::func("makeBsonObj", args))
    };
    let result;
    if under {
        // The projection, node 2, under the sort, node 3.
        let (r, built) = object(&mut slots);
        result = r;
        root = Stage::Project {
            node: 2,
            binds: vec![(result, built)],
            input: Box::new(root),
        };
        query_plan = doc! {
            "stage": "PROJECTION_COVERED",
            "planNodeId": 2,
            "transformBy": p.transform_by.clone(),
            "inputStage": query_plan,
        };
        let mut binds = Vec::new();
        let mut sort_keys = Vec::new();
        for ((_, desc), source) in keys.iter().zip(&sources) {
            let key = slots.next();
            let get = if *desc {
                "getSortKeyDesc"
            } else {
                "getSortKeyAsc"
            };
            binds.push((key, Expr::func(get, vec![Expr::Slot(*source)])));
            sort_keys.push((key, *desc));
        }
        if sources.len() > 1 {
            let is_array = |i: usize| {
                Expr::fill_empty(
                    Expr::func("isArray", vec![Expr::Slot(sources[i])]),
                    Expr::Const(Some(Bson::Boolean(false))),
                )
            };
            let fail = Expr::func(
                "fail",
                vec![
                    Expr::Const(Some(Bson::Int32(2))),
                    Expr::Const(Some(Bson::String(
                        "cannot sort with keys that are parallel arrays".into(),
                    ))),
                ],
            );
            let ok = if sources.len() == 2 {
                Expr::bin(
                    BinOp::LogicOr,
                    Expr::Not(Box::new(is_array(0))),
                    Expr::Not(Box::new(is_array(1))),
                )
            } else {
                let count = (0..sources.len())
                    .map(|s| {
                        Expr::bin(
                            BinOp::Cmp3w,
                            is_array(s),
                            Expr::Const(Some(Bson::Boolean(false))),
                        )
                    })
                    .reduce(|l, r| Expr::bin(BinOp::Add, l, r))?;
                Expr::bin(BinOp::Lte, count, Expr::Const(Some(Bson::Int32(1))))
            };
            binds.push((slots.next(), Expr::bin(BinOp::LogicOr, ok, fail)));
        }
        root = Stage::Project {
            node: 3,
            binds,
            input: Box::new(root),
        };
        root = Stage::Sort {
            node: 3,
            keys: sort_keys,
            outputs: vec![result],
            limit: None,
            limit_expr: None,
            input: Box::new(root),
        };
        query_plan = sort_plan(None, 3, query_plan);
        if front.skip > 0 {
            let skip = slots.next();
            env.push((skip, front.skip.to_string()));
            root = Stage::LimitSkip {
                node: 4,
                limit: None,
                skip: Some((skip, front.skip)),
                input: Box::new(root),
            };
            query_plan = skip_plan(4, query_plan);
        }
    } else {
        // The sort, node 2, over the key's slots; the projection over it.
        let mut binds = Vec::new();
        let mut sort_keys = Vec::new();
        for ((_, desc), source) in keys.iter().zip(&sources) {
            let key = slots.next();
            binds.push((
                key,
                Expr::fill_empty(Expr::Slot(*source), Expr::Const(Some(Bson::Null))),
            ));
            sort_keys.push((key, *desc));
        }
        let limit = (front.limit > 0).then(|| {
            let s = slots.next();
            env.push((s, front.limit.to_string()));
            (s, front.limit)
        });
        let skip = (front.skip > 0).then(|| {
            let s = slots.next();
            env.push((s, front.skip.to_string()));
            (s, front.skip)
        });
        root = Stage::Project {
            node: 2,
            binds,
            input: Box::new(root),
        };
        root = Stage::Sort {
            node: 2,
            keys: sort_keys,
            outputs: carried,
            limit,
            limit_expr: None,
            input: Box::new(root),
        };
        query_plan = sort_plan(limit.map(|(_, n)| n), 2, query_plan);
        let mut node = 2;
        if let Some((s, _)) = skip {
            node += 1;
            root = Stage::LimitSkip {
                node,
                limit: None,
                skip: Some((s, front.skip)),
                input: Box::new(root),
            };
            query_plan = skip_plan(node, query_plan);
        }
        node += 1;
        let (r, built) = object(&mut slots);
        result = r;
        root = Stage::Project {
            node,
            binds: vec![(result, built)],
            input: Box::new(root),
        };
        query_plan = doc! {
            "stage": "PROJECTION_COVERED",
            "planNodeId": node as i32,
            "transformBy": p.transform_by.clone(),
            "inputStage": query_plan,
        };
    }
    Some(Plan {
        root,
        result,
        env,
        query_plan,
        eof: false,
        collation: None,
    })
}

/// A blocking sort of index keys below the `FETCH` (RM-10074): mongod's
/// planner puts the `SORT` under the fetch when the index holds every sort
/// key, and `buildSort` over `buildIndexScan` reads the keys' fields from
/// the entries (`ixseek`'s columns), sorts their `?: null` and carries the
/// record id, the columns and the entry's ident, key and snapshot id into
/// the `nlj` whose `limit 1` `seek` fetches the document. Slots in the
/// builder's order (measured 8.2.11, 2026-12-18): the record id, the
/// columns, the ident, the key, the snapshot id, the key pattern, the sort
/// keys, the limit's or the skip's constant, the seek's record and record
/// id, then the field a one-field projection reads and the projection's
/// result. A skip with a limit takes its two slots in an order mongod
/// numbers by platform, and is not built.
pub(super) fn build_sorted_below(
    uuid: &str,
    front: &Front,
    keys: &[(String, bool)],
    spec: Option<&Document>,
) -> Option<Plan> {
    let seek = front.seek.as_ref()?;
    let (skip, limit) = (front.skip.max(0), front.limit.max(0));
    if !seek.fetched
        || seek.fetch_filter.is_some()
        || front.filter.is_some()
        || seek.keys.multikey
        || seek.collated
        || keys.is_empty()
        || (skip > 0 && limit > 0)
        || front.spent
        || keys
            .iter()
            .any(|(f, _)| f.is_empty() || f.contains('.') || f.starts_with('$'))
    {
        return None;
    }
    let distinct: BTreeSet<&str> = keys.iter().map(|(f, _)| f.as_str()).collect();
    if distinct.len() != keys.len() {
        return None;
    }
    let (p, cp) = match spec.filter(|p| !p.is_empty()) {
        Some(spec) => match projection(spec) {
            Some(p) => (Some(p), None),
            None => (None, Some(computed(spec)?)),
        },
        None => (None, None),
    };
    if p.as_ref().is_some_and(Projection::nested) {
        return None;
    }
    let mut slots = Slots(0);
    let several = interval_slots(seek, &mut slots);
    let record_id = slots.next();
    let mut columns = Vec::new();
    let mut by_key: Vec<(&str, Slot)> = Vec::new();
    for (at, (name, _)) in seek.keys.fields.iter().enumerate() {
        if keys.iter().any(|(f, _)| f == name) {
            let s = slots.next();
            columns.push((at, s));
            by_key.push((name.as_str(), s));
        }
    }
    if by_key.len() != keys.len() {
        return None;
    }
    let ident = slots.next();
    let key = slots.next();
    let snapshot = slots.next();
    let key_pattern = slots.next();
    let mut env: Vec<(Slot, String)> = vec![(key_pattern, seek.key_pattern.clone())];
    let mut binds = Vec::new();
    let mut sort_keys = Vec::new();
    for (field, desc) in keys {
        let source = by_key.iter().find(|(n, _)| n == field)?.1;
        let slot = slots.next();
        binds.push((
            slot,
            Expr::fill_empty(Expr::Slot(source), Expr::Const(Some(Bson::Null))),
        ));
        sort_keys.push((slot, *desc));
    }
    let limit_at = (limit > 0).then(|| {
        let s = slots.next();
        env.push((s, limit.to_string()));
        (s, limit)
    });
    let skip_at = (skip > 0).then(|| {
        let s = slots.next();
        env.push((s, skip.to_string()));
        (s, skip)
    });
    let record = slots.next();
    let fetched_id = slots.next();
    let mut scan_fields = Vec::new();
    if let Some(field) = p.as_ref().and_then(Projection::single) {
        scan_fields.push((field.name.clone(), slots.next()));
    }
    if let Some(cp) = &cp {
        for name in cp.reads() {
            scan_fields.push((name, slots.next()));
        }
    }
    let mut outputs: Vec<Slot> = vec![record_id, ident, key, snapshot];
    outputs.extend(columns.iter().map(|(_, s)| *s));
    outputs.sort_unstable();
    let ixseek = index_seeks(
        seek,
        uuid,
        several,
        record_id,
        Some((key, snapshot, ident)),
        columns,
        &mut env,
    );
    let projected = Stage::Project {
        node: 2,
        binds,
        input: Box::new(ixseek),
    };
    let mut outer = Stage::Sort {
        node: 2,
        keys: sort_keys,
        outputs,
        limit: limit_at,
        limit_expr: None,
        input: Box::new(projected),
    };
    let mut pattern = Document::new();
    for (field, desc) in keys {
        pattern.insert(field.clone(), if *desc { -1 } else { 1 });
    }
    let mut ixscan = doc! { "stage": "IXSCAN", "planNodeId": 1 };
    ixscan.extend(seek.described.clone());
    let mut sort = doc! {
        "stage": "SORT",
        "planNodeId": 2,
        "sortPattern": pattern,
        "memLimit": super::super::node::mem_limit(),
    };
    if let Some((_, n)) = limit_at {
        sort.insert("limitAmount", super::number(n));
    }
    sort.insert("type", "default");
    sort.insert("inputStage", ixscan);
    let mut query_plan = sort;
    let mut fetch_node = 3;
    if let Some((s, n)) = skip_at {
        outer = Stage::LimitSkip {
            node: 3,
            limit: None,
            skip: Some((s, n)),
            input: Box::new(outer),
        };
        query_plan = doc! {
            "stage": "SKIP",
            "planNodeId": 3,
            "skipAmount": super::number(n),
            "inputStage": query_plan,
        };
        fetch_node = 4;
    }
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
    let mut root = Stage::Nlj {
        node: fetch_node,
        projects: vec![],
        correlated: vec![record_id, snapshot, ident, key, key_pattern],
        outer: Box::new(outer),
        inner: Box::new(inner),
    };
    query_plan = doc! {
        "stage": "FETCH",
        "planNodeId": fetch_node as i32,
        "inputStage": query_plan,
    };
    let mut result = record;
    if let Some(p) = &p {
        let (r, out, plan) = p.stage(
            &scan_fields,
            record,
            fetch_node + 1,
            &mut slots,
            root,
            query_plan,
        )?;
        root = r;
        result = out;
        query_plan = plan;
    }
    if let Some(cp) = &cp {
        let (r, out, plan) = cp.stage(
            &scan_fields,
            record,
            fetch_node + 1,
            &mut slots,
            root,
            query_plan,
        )?;
        root = r;
        result = out;
        query_plan = plan;
    }
    env.sort();
    Some(Plan {
        root,
        result,
        env,
        query_plan,
        eof: false,
        collation: None,
    })
}

/// A blocking sort the index gives over the points of an `$in` (RM-543):
/// mongod's `SORT_MERGE` of an `IXSCAN` per point, which SBE builds as an
/// `smerge` of `ixseek`s.
pub(crate) struct Merge {
    /// The seeks of the scans, one point each, in the order the plan
    /// merges them.
    pub seeks: Vec<super::group::Seek>,
    /// The sort's field and whether it is descending.
    pub sort: (String, bool),
    pub skip: i64,
    pub limit: i64,
}

/// The plan for a `find` over [`Merge`]: its scans' `ixseek`s read the key
/// fields the projection keeps and the sort's, the `smerge` hands over
/// each one's values and its sort key, and a `PROJECTION_DEFAULT` of the
/// kept fields (`makeBsonObj`) sits over it, under the skip's and limit's
/// stages as a covered projection's are. Measured 8.2.11, 2026-12-14: the
/// scans' slots in turn (record id, then the key fields' in key order),
/// the merge's outputs, the skip's constant, the projection's result, the
/// limit's constant.
pub(super) fn build_merged(uuid: &str, merge: &Merge, spec: &Document) -> Option<Plan> {
    let first = merge.seeks.first()?;
    if merge
        .seeks
        .iter()
        .any(|s| s.fetched || s.keys.multikey || s.intervals.len() != 1 || s.generic.is_some())
    {
        return None;
    }
    let p = projection(spec)?;
    if !p.inclusion || p.nested() || p.fields.iter().any(|f| f.name == "_id") {
        return None;
    }
    let names: Vec<&str> = first.keys.fields.iter().map(|(n, _)| n.as_str()).collect();
    let at_of = |name: &str| names.iter().position(|n| *n == name);
    let sort_at = at_of(&merge.sort.0)?;
    let mut kept_at = Vec::new();
    for f in &p.fields {
        kept_at.push((at_of(&f.name)?, f.name.clone()));
    }
    kept_at.sort();
    let mut needed: Vec<usize> = kept_at.iter().map(|(a, _)| *a).collect();
    if !needed.contains(&sort_at) {
        needed.push(sort_at);
        needed.sort_unstable();
    }
    let mut slots = Slots(0);
    let mut inputs = Vec::new();
    let mut children = Vec::new();
    let mut slots_of: Vec<Vec<(usize, Slot)>> = Vec::new();
    for (i, seek) in merge.seeks.iter().enumerate() {
        let record_id = slots.next();
        let columns: Vec<(usize, Slot)> = needed.iter().map(|at| (*at, slots.next())).collect();
        let column = |at: usize| columns.iter().find(|(a, _)| *a == at).map(|(_, s)| *s);
        let mut vals: Vec<Slot> = kept_at.iter().filter_map(|(at, _)| column(*at)).collect();
        let key = column(sort_at)?;
        vals.push(key);
        let (low, high) = seek.intervals.first()?.clone();
        let node = i as u32 + 1;
        inputs.push(super::stage::MergeInput {
            keys: vec![key],
            vals,
            input: Stage::IxSeek {
                node,
                record_id,
                low,
                high,
                keys: seek.keys.clone(),
                index: seek.index.clone(),
                uuid: uuid.to_string(),
                fetch: None,
                columns: columns.clone(),
            },
        });
        let mut scan = doc! { "stage": "IXSCAN", "planNodeId": node as i32 };
        scan.extend(seek.described.clone());
        children.push(Bson::Document(scan));
        slots_of.push(columns);
    }
    let width = kept_at.len() + 1;
    let outputs: Vec<Slot> = (0..width).map(|_| slots.next()).collect();
    let mut node = merge.seeks.len() as u32 + 1;
    let mut env = Vec::new();
    let mut root = Stage::SMerge {
        node,
        desc: vec![merge.sort.1],
        outputs: outputs.clone(),
        inputs,
    };
    let mut query_plan = doc! {
        "stage": "SORT_MERGE",
        "planNodeId": node as i32,
        "sortPattern": { merge.sort.0.clone(): if merge.sort.1 { -1_i32 } else { 1_i32 } },
        "inputStages": children,
    };
    if merge.skip > 0 {
        node += 1;
        let skip = slots.next();
        env.push((skip, merge.skip.to_string()));
        root = Stage::LimitSkip {
            node,
            limit: None,
            skip: Some((skip, merge.skip)),
            input: Box::new(root),
        };
        query_plan = doc! {
            "stage": "SKIP",
            "planNodeId": node as i32,
            "skipAmount": super::number(merge.skip),
            "inputStage": query_plan,
        };
    }
    node += 1;
    let result = slots.next();
    let fields: Vec<SpecField> = kept_at
        .iter()
        .map(|(_, name)| SpecField {
            name: name.clone(),
            sub: None,
        })
        .collect();
    let mut args = vec![
        Expr::AddSpec {
            added: fields.iter().map(|f| f.name.clone()).collect(),
            fields,
        },
        Expr::Const(Some(Bson::Null)),
    ];
    args.extend(outputs[..kept_at.len()].iter().map(|s| Expr::Slot(*s)));
    root = Stage::Project {
        node,
        binds: vec![(result, Expr::func("makeBsonObj", args))],
        input: Box::new(root),
    };
    query_plan = doc! {
        "stage": "PROJECTION_DEFAULT",
        "planNodeId": node as i32,
        "transformBy": p.transform_by,
        "inputStage": query_plan,
    };
    if merge.limit > 0 {
        node += 1;
        let limit = slots.next();
        env.push((limit, merge.limit.to_string()));
        root = Stage::LimitSkip {
            node,
            limit: Some((limit, merge.limit)),
            skip: None,
            input: Box::new(root),
        };
        query_plan = doc! {
            "stage": "LIMIT",
            "planNodeId": node as i32,
            "limitAmount": super::number(merge.limit),
            "inputStage": query_plan,
        };
    }
    Some(Plan {
        root,
        result,
        env,
        query_plan,
        eof: false,
        collation: None,
    })
}

/// The first component of a dotted path.
fn path_root(path: &str) -> &str {
    path.split('.').next().unwrap_or(path)
}

/// The sort key of a path's levels `rest` below `input`, as mongod's
/// `buildSortKeys` prints it (measured 8.2.11, 2026-11-29): a `let` of a
/// `traverseP` over the input, whose lambda reads the next level, taking
/// `getNonLeafSortKey*` of what it gives when the input is an array. A
/// level below the next is a `let` of its `getField` and the same again
/// over it. Each `let` and lambda takes the next of `frames`.
fn path_key(
    traverse: Expr,
    test: Expr,
    rest: &[&str],
    desc: bool,
    collator: Option<Slot>,
    frames: &mut u32,
) -> Expr {
    // Under a collation the sort-key functions take the collator last.
    let with = |mut args: Vec<Expr>| {
        args.extend(collator.map(Expr::Slot));
        args
    };
    let mut next = || {
        let f = *frames;
        *frames += 1;
        f
    };
    let outer = next();
    let lambda = next();
    let field = |name: &str| {
        Expr::func(
            "getField",
            vec![
                Expr::local(lambda, true),
                Expr::Const(Some(Bson::String(name.to_string()))),
            ],
        )
    };
    let body = if let [last] = rest {
        let get = if desc {
            "getSortKeyDesc"
        } else {
            "getSortKeyAsc"
        };
        Expr::func(get, with(vec![field(last)]))
    } else {
        let level = next();
        let bind = field(rest[0]);
        let inner = path_key(
            Expr::local(level, false),
            Expr::local(level, true),
            &rest[1..],
            desc,
            collator,
            frames,
        );
        Expr::let_(level, bind, inner)
    };
    let traversal = Expr::func(
        "traverseP",
        vec![
            traverse,
            Expr::Lambda {
                frame: lambda,
                body: Box::new(body),
            },
            Expr::Const(Some(Bson::Int32(1))),
        ],
    );
    let non_leaf = if desc {
        "getNonLeafSortKeyDesc"
    } else {
        "getNonLeafSortKeyAsc"
    };
    Expr::let_(
        outer,
        traversal,
        Expr::if_(
            Expr::fill_empty(
                Expr::func("isArray", vec![test]),
                Expr::Const(Some(Bson::Boolean(false))),
            ),
            Expr::func(non_leaf, with(vec![Expr::local(outer, true)])),
            Expr::fill_empty(
                Expr::func("makeOwn", vec![Expr::local(outer, true)]),
                Expr::null(),
            ),
        ),
    )
}

/// The plan for a query with `adds` (`$addFields` specs, in order) over
/// it. Each stage is its own `PROJECTION_DEFAULT` node, binding its
/// constants there; the last makes the one object they all set. `None`
/// when a field is not a new top-level name, or a value not a scalar
/// constant or a top-level field path of the scanned document.
pub(super) fn build_added(uuid: &str, front: &Front, adds: &[Document]) -> Option<Plan> {
    let mut stages: Vec<Vec<(String, Computed, Bson)>> = Vec::new();
    let mut names: Vec<String> = Vec::new();
    for add in adds {
        if add.is_empty() {
            return None;
        }
        let mut args = Vec::new();
        for (name, v) in add {
            if name == "_id" || name.starts_with('$') || name.contains('.') || names.contains(name)
            {
                return None;
            }
            // A field, a constant, or an `$add` / `$multiply` of fields and
            // numbers (measured 8.2.11, RM-543).
            let (value, text) = match arg_of(v) {
                Some(a @ (Arg::Const(_) | Arg::Field(_))) => {
                    let text = described(&a)?;
                    (Computed::Arg(a), text)
                }
                _ => computed_value(v)?,
            };
            let reads: Vec<&Arg> = match &value {
                Computed::Arg(a @ (Arg::Const(_) | Arg::Field(_))) => vec![a],
                Computed::Add(xs) | Computed::Mul(xs) => xs.iter().collect(),
                Computed::Arg(_) => return None,
            };
            // A field an earlier stage set is not the scan's.
            if reads
                .iter()
                .any(|a| matches!(a, Arg::Field(f) if names.contains(f)))
            {
                return None;
            }
            args.push((name.clone(), value, text));
        }
        names.extend(args.iter().map(|(n, _, _)| n.clone()));
        stages.push(args);
    }
    if stages.is_empty() {
        return None;
    }
    // The scan reads them in name order (measured 8.2.11: `[s3 = a, s4 = b]`
    // for an `$add` of `$a` and `$b`).
    let fields: BTreeSet<String> = stages
        .iter()
        .flatten()
        .flat_map(|(_, v, _)| match v {
            Computed::Arg(a) => std::slice::from_ref(a),
            Computed::Add(xs) | Computed::Mul(xs) => xs.as_slice(),
        })
        .filter_map(|a| match a {
            Arg::Field(f) => Some(f.clone()),
            _ => None,
        })
        .collect();
    let mut slots = Slots(0);
    let Scanned {
        mut root,
        record,
        fields: scan_fields,
        env,
        mut query_plan,
        ..
    } = scan(front, uuid, fields, &mut slots)?;
    let by_name = slots_by_name(&scan_fields);
    let slot = |f: &str| by_name.get(f).copied();
    let mut node = front.nodes();
    let mut values = Vec::new();
    for args in &stages {
        node += 1;
        let mut binds = Vec::new();
        let mut transform = Document::new();
        for (name, value, text) in args {
            let bound = match value {
                Computed::Arg(Arg::Field(f)) => {
                    values.push(Expr::Slot(slot(f)?));
                    transform.insert(name.clone(), Bson::String(format!("${f}")));
                    continue;
                }
                Computed::Arg(Arg::Const(c)) => {
                    transform.insert(name.clone(), doc! { "$const": c.clone() });
                    Expr::Const(Some(c.clone()))
                }
                Computed::Arg(_) => return None,
                Computed::Add(xs) => {
                    transform.insert(name.clone(), text.clone());
                    add_program(xs, &slot)?
                }
                Computed::Mul(xs) => {
                    transform.insert(name.clone(), text.clone());
                    mul_program(xs, &slot)?
                }
            };
            let s = slots.next();
            binds.push((s, bound));
            values.push(Expr::Slot(s));
        }
        if !binds.is_empty() {
            root = Stage::Project {
                node,
                binds,
                input: Box::new(root),
            };
        }
        query_plan = doc! {
            "stage": "PROJECTION_DEFAULT",
            "planNodeId": node as i32,
            "transformBy": transform,
            "inputStage": query_plan,
        };
    }
    let result = slots.next();
    let mut make = vec![Expr::SetSpec(names), Expr::Slot(record)];
    make.extend(values);
    root = Stage::Project {
        node,
        binds: vec![(result, Expr::func("makeBsonObj", make))],
        input: Box::new(root),
    };
    Some(Plan {
        root,
        result,
        env,
        query_plan,
        eof: false,
        collation: None,
    })
}

#[cfg(test)]
mod tests {
    use super::{build, build_covered, build_sorted_covered};
    use crate::explain::sbe::{Filter, Front, IndexKeys, Seek};
    use bson::{doc, Document};

    fn front(parsed: Document, skip: i64, limit: i64) -> Front {
        Front {
            range: None,
            filter: Filter::parse(&parsed),
            parsed,
            skip,
            limit,
            spent: false,
            seek: None,
        }
    }

    fn slot_based(f: &Front) -> (String, String) {
        projected(f, None)
    }

    fn projected(f: &Front, p: Option<Document>) -> (String, String) {
        let plan = build("u", f, p.as_ref()).expect("built");
        let sbp = plan.winning_plan(false);
        let sbp = sbp.get_document("slotBasedPlan").unwrap();
        (
            sbp.get_str("slots").unwrap().to_string(),
            sbp.get_str("stages").unwrap().to_string(),
        )
    }

    /// A blocking sort over a covered projection, measured on mongod
    /// 8.2.11 2026-12-14: the projection under the sort when it keeps the
    /// keys and there is no limit, over it otherwise.
    #[test]
    fn sorted_covered_plans_are_mongods() {
        let (low, high) = (vec![0x2B, 0x02, 0xF0, 254], vec![0x33, 0xFF, 0xF0, 254]);
        let paged = |skip: i64, limit: i64| {
            let mut f = front(doc! {}, skip, limit);
            f.seek = Some(Seek {
                low: low.clone(),
                high: high.clone(),
                keys: IndexKeys {
                    fields: vec![("x".into(), false), ("y".into(), false)],
                    backward: false,
                    multikey: false,
                },
                index: "x_1_y_1".into(),
                key_pattern: String::new(),
                described: doc! {},
                fetch_filter: None,
                fetched: false,
                skip_under: None,
                generic: None,
                collated: false,
                intervals: vec![(low.clone(), high.clone())],
            });
            f
        };
        let f = paged(0, 0);
        let stages = |f: &Front, keys: &[(String, bool)], spec: &Document| {
            let plan = build_sorted_covered("u", f, keys, spec)?;
            let plan = plan.winning_plan(false);
            let sbp = plan.get_document("slotBasedPlan").unwrap();
            Some(sbp.get_str("stages").unwrap().trim_end().to_string())
        };
        let y = [("y".to_string(), false)];
        let both = doc! { "_id": 0, "x": 1, "y": 1 };
        assert_eq!(
            stages(&f, &y, &both).unwrap(),
            "[3] sort [s5] [asc] [s4] \n\
             [3] project [s5 = getSortKeyAsc(s3)] \n\
             [2] project [s4 = makeBsonObj(MakeObjSpec([x = Add(0), y = Add(1)], Closed, NewObj, 0), null, s2, s3)] \n\
             [1] ixseek KS(2B02F0FE) KS(33FFF0FE) none s1 none none [s2 = 0, s3 = 1] @\"u\" @\"x_1_y_1\" true"
        );
        // A key the projection drops: the projection over the sort, which
        // carries every slot the scan read.
        assert_eq!(
            stages(&f, &y, &doc! { "_id": 0, "x": 1 }).unwrap(),
            "[3] project [s5 = makeBsonObj(MakeObjSpec([x = Add(0)], Closed, NewObj, 0), null, s2)] \n\
             [2] sort [s4] [asc] [s2, s3] \n\
             [2] project [s4 = (s3 ?: null)] \n\
             [1] ixseek KS(2B02F0FE) KS(33FFF0FE) none s1 none none [s2 = 0, s3 = 1] @\"u\" @\"x_1_y_1\" true"
        );
        // A limit puts it over the sort too, in the sort's top-k slot.
        assert!(stages(&paged(0, 2), &y, &both)
            .unwrap()
            .contains("[2] sort [s4] [asc] [s2, s3] s5 \n"));
        // A skip with a limit orders its two slots by platform: not built.
        assert!(stages(&paged(1, 2), &y, &both).is_none());
        // A path, or a field the key lacks, is not built.
        assert!(stages(&f, &[("d.e".to_string(), false)], &both).is_none());
        assert!(stages(&f, &[("z".to_string(), false)], &both).is_none());
    }

    /// A covered projection, measured on mongod 8.2.11 2026-11-30: the key
    /// fields in the key's order, its skip under it and its limit over it.
    #[test]
    fn covered_plans_are_mongods() {
        let (low, high) = (vec![0x2B, 0x02, 0x0A, 1], vec![0x2B, 0x02, 0xF0, 254]);
        let mut f = front(doc! {}, 1, 2);
        f.seek = Some(Seek {
            low: low.clone(),
            high: high.clone(),
            keys: IndexKeys {
                fields: vec![("x".into(), false), ("y".into(), false)],
                backward: false,
                multikey: false,
            },
            index: "x_1_y_1".into(),
            key_pattern: String::new(),
            described: doc! {},
            fetch_filter: None,
            fetched: false,
            skip_under: None,
            generic: None,
            collated: false,
            intervals: vec![(low, high)],
        });
        let spec = doc! { "_id": 0, "y": 1, "x": 1 };
        let plan = build_covered("u", &f, &spec).expect("built");
        let plan = plan.winning_plan(false);
        let sbp = plan.get_document("slotBasedPlan").unwrap();
        assert_eq!(
            sbp.get_str("slots").unwrap(),
            "$$RESULT=s5 env: { s4 = 1, s6 = 2 }"
        );
        assert_eq!(
            sbp.get_str("stages").unwrap().trim_end(),
            "[4] limit s6 \n\
             [3] project [s5 = makeBsonObj(MakeObjSpec([x = Add(0), y = Add(1)], Closed, NewObj, 0), null, s2, s3)] \n\
             [2] limitskip none s4 \n\
             [1] ixseek KS(2B020A01) KS(2B02F0FE) none s1 none none [s2 = 0, s3 = 1] @\"u\" @\"x_1_y_1\" true"
        );
        // A field the key lacks is not covered.
        assert!(build_covered("u", &f, &doc! { "x": 1 }).is_none());
        // A computed projection of key fields, measured 2026-12-07: the
        // kept fields first, in the key's order.
        let spec = doc! { "_id": 0, "z": "$y", "x": 1 };
        let plan = build_covered("u", &f, &spec).expect("built");
        let plan = plan.winning_plan(false);
        let sbp = plan.get_document("slotBasedPlan").unwrap();
        assert!(sbp
            .get_str("stages")
            .unwrap()
            .contains("[3] project [s5 = newBsonObj(\"x\", s2, \"z\", s3)] \n"));
        // One that keeps `_id`, or computes from a field the key lacks, is not.
        assert!(build_covered("u", &f, &doc! { "z": "$x" }).is_none());
        assert!(build_covered("u", &f, &doc! { "_id": 0, "z": "$w" }).is_none());
    }

    /// Computed projections, measured on mongod 8.2.11 2026-11-29.
    #[test]
    fn computed_projection_plans_are_mongods() {
        let f = front(doc! {}, 0, 0);
        let (slots, stages) = projected(&f, Some(doc! { "b": "$a", "a": "$b" }));
        assert_eq!(slots, "$$RESULT=s6 env: {  }");
        assert_eq!(
            stages,
            "[2] project [s6 = newBsonObj(\"_id\", s3, \"b\", s4, \"a\", s5)] \n\
             [1] scan s1 s2 none none none none none none \
             [s3 = _id, s4 = a, s5 = b] @\"u\" true false "
        );
        let (slots, stages) = projected(
            &f,
            Some(doc! { "z": { "$add": ["$x", "$y", "$w"] }, "_id": 0 }),
        );
        assert_eq!(slots, "$$RESULT=s7 env: {  }");
        assert!(stages.contains(
            "if ((typeMatch(s4, 1088) ?: true) || \
             ((typeMatch(s5, 1088) ?: true) || (typeMatch(s3, 1088) ?: true))) \n"
        ));
        assert!(stages.contains("else ((s4 + s5) + s3) \n"));
        // `$multiply`, measured on mongod 8.2.11 2026-12-07.
        let (_, stages) = projected(
            &f,
            Some(doc! { "_id": 0, "z": { "$multiply": ["$x", "$y", "$w", "$v"] } }),
        );
        assert!(stages
            .contains("if ((isNumber(s5) && isNumber(s6)) && (isNumber(s4) && isNumber(s3))) \n"));
        assert!(stages.contains("then (((s5 * s6) * s4) * s3) \n"));
        assert!(stages.contains(
            "else fail(7157721, \"only numbers are allowed in an $multiply expression\")"
        ));
        // Shapes mongod prints in ways not built here.
        for p in [
            doc! { "y": 1, "z": { "$add": [1, 2] } },
            doc! { "z": { "$add": [1, 2] } },
            doc! { "y": 0, "z": "$x" },
            doc! { "d": "$x", "d.e": 1 },
            doc! { "z": { "$add": ["$x", null] } },
            doc! { "z": { "$add": ["$x", { "$add": ["$y", 1] }] } },
            doc! { "z": "$x.y" },
        ] {
            assert!(build("u", &f, Some(&p)).is_none(), "{p}");
        }
    }

    /// Computed fields beside kept ones, measured on mongod 8.2.11
    /// 2026-11-30.
    #[test]
    fn computed_beside_kept_plans_are_mongods() {
        let f = front(doc! {}, 0, 0);
        for (spec, result, program) in [
            (
                doc! { "z": "$x", "d.e": 1, "y": 1 },
                4,
                "[2] project [s4 = makeBsonObj(MakeObjSpec([z = Add(0), \
                 d = MakeObj([e], Closed, RetNothing), y, _id], Closed, NewObj, 0), s1, s3)] \n\
                 [1] scan s1 s2 none none none none none none [s3 = x] @\"u\" true false ",
            ),
            (
                doc! { "_id": 0, "z": { "$literal": 1 }, "y": 1 },
                5,
                "[2] project [s5 = newBsonObj(\"y\", s3, \"z\", s4)] \n\
                 [2] project [s4 = 1] \n\
                 [1] scan s1 s2 none none none none none none [s3 = y] @\"u\" true false ",
            ),
            (
                doc! { "_id": 0, "d.e": 1, "z": { "$literal": 1 } },
                6,
                "[2] project [s6 = newBsonObj(\"d\", s5, \"z\", s4)] \n\
                 [2] project [s5 = makeBsonObj(MakeObjSpec([e], Closed, RetNothing), s3)] \n\
                 [2] project [s4 = 1] \n\
                 [1] scan s1 s2 none none none none none none [s3 = d] @\"u\" true false ",
            ),
        ] {
            assert_eq!(
                projected(&f, Some(spec.clone())),
                (
                    format!("$$RESULT=s{result} env: {{  }}"),
                    program.to_string()
                ),
                "{spec}"
            );
        }
    }

    /// The slot programs mongod 8.2.11 runs a `find` with under
    /// `queryFramework: "sbe"`, measured 2026-11-10.
    #[test]
    fn find_plans_are_mongods() {
        let gt0 = || doc! { "x": { "$gt": 0 } };
        let filter =
            "[1] filter {traverseF(s3, lambda(l2.0) { ((move(l2.0) > 0) ?: false) }, false)} \n";
        let scan = "[1] scan s1 s2 none none none none none none [s3 = x] @\"u\" true false ";
        assert_eq!(
            slot_based(&front(doc! {}, 0, 0)),
            (
                "$$RESULT=s1 env: {  }".to_string(),
                "[1] scan s1 s2 none none none none none none [] @\"u\" true false ".to_string()
            )
        );
        assert_eq!(
            slot_based(&front(gt0(), 0, 2)),
            (
                "$$RESULT=s1 env: { s4 = 2 }".to_string(),
                format!("[2] limit s4 \n{filter}{scan}")
            )
        );
        assert_eq!(
            slot_based(&front(gt0(), 1, 0)),
            (
                "$$RESULT=s1 env: { s4 = 1 }".to_string(),
                format!("[2] limitskip none s4 \n{filter}{scan}")
            )
        );
        // A skip under a limit takes its slot first.
        assert_eq!(
            slot_based(&front(gt0(), 1, 2)),
            (
                "$$RESULT=s2 env: { s1 = 1, s5 = 2 }".to_string(),
                "[3] limitskip s5 s1 \n\
                 [1] filter {traverseF(s4, lambda(l2.0) { ((move(l2.0) > 0) ?: false) }, false)} \n\
                 [1] scan s2 s3 none none none none none none [s4 = x] @\"u\" true false "
                    .to_string()
            )
        );
    }

    /// A limit stops the filter and the scan short of EOF; the limit itself
    /// is at EOF (measured 8.2.11: five documents, `{x: {$gt: 0}}`, limit 2).
    #[test]
    fn a_limit_stops_what_is_under_it() {
        let docs: Vec<Document> = (0..5).map(|i| doc! { "x": i }).collect();
        let plan = build("u", &front(doc! { "x": { "$gt": 0 } }, 0, 2), None).unwrap();
        let (stats, n) = plan.execution_stats(&docs, crate::explain::sbe::Pull::Find, false);
        assert_eq!(n, 2);
        let top = stats.get_document("executionStages").unwrap();
        assert_eq!(top.get_i32("isEOF"), Ok(1));
        let filter = top.get_document("inputStage").unwrap();
        assert_eq!(filter.get_i32("nReturned"), Ok(2));
        assert_eq!(filter.get_i32("numTested"), Ok(3));
        assert_eq!(filter.get_i32("isEOF"), Ok(0));
        let scan = filter.get_document("inputStage").unwrap();
        assert_eq!(scan.get_i32("numReads"), Ok(3));
        assert_eq!(scan.get_i32("isEOF"), Ok(0));
        assert_eq!(stats.get_i32("totalDocsExamined"), Ok(3));
    }

    fn find(raw: Document, parsed: Document, skip: i64, limit: i64) -> Front {
        Front {
            range: None,
            filter: crate::explain::sbe::Filter::parse_find(&parsed, &raw, None),
            parsed,
            skip,
            limit,
            spent: false,
            seek: None,
        }
    }

    const SCAN_X: &str = "[1] scan s1 s2 none none none none none none [s3 = x] @\"u\" true false ";

    /// An `$in`'s `InList`, bound after the scan's fields and before a
    /// limit, in the command's order (measured 8.2.11, 2026-11-14).
    #[test]
    fn in_plans_are_mongods() {
        let member = |l: u32, s: u32, list: u32| {
            format!("traverseF(s{s}, lambda(l{l}.0) {{ isMember(move(l{l}.0), s{list}) }}, false)")
        };
        assert_eq!(
            slot_based(&find(
                doc! { "x": { "$in": [2, 1, 1] } },
                doc! { "x": { "$in": [1, 2] } },
                0,
                0
            )),
            (
                "$$RESULT=s1 env: { s4 = InList(2 1 1) }".to_string(),
                format!("[1] filter {{{}}} \n{SCAN_X}", member(2, 3, 4))
            )
        );
        assert_eq!(
            slot_based(&find(
                doc! { "x": { "$in": [2.0, 1.5, 3_i64, -0.0, 1e20, "a b", true] } },
                doc! { "x": { "$in": [1.5, 2.0, 3_i64, -0.0, 1e20, "a b", true] } },
                0,
                2
            ))
            .0,
            "$$RESULT=s1 env: { s4 = InList(2.0 1.5 3 -0.0 1e+20 \"a b\" true), s5 = 2 }"
        );
        let both = slot_based(&find(
            doc! { "x": { "$in": [1, 2] }, "y": { "$in": [3, 4] } },
            doc! { "$and": [{ "x": { "$in": [1, 2] } }, { "y": { "$in": [3, 4] } }] },
            0,
            0,
        ));
        assert_eq!(
            both.0,
            "$$RESULT=s1 env: { s5 = InList(1 2), s6 = InList(3 4) }"
        );
        assert!(both.1.starts_with(&format!(
            "[1] filter {{({} && {})}}",
            member(3, 3, 5),
            member(4, 4, 6)
        )));
        // A merged skip and limit: the skip's slot first, the list's next.
        assert_eq!(
            slot_based(&find(
                doc! { "x": { "$in": [1, 2] } },
                doc! { "x": { "$in": [1, 2] } },
                1,
                2
            ))
            .0,
            "$$RESULT=s2 env: { s1 = 1, s5 = InList(1 2), s6 = 2 }"
        );
        // A null in the list folds the value to null, and is built
        // (RM-071, measured 2026-11-27); on a dotted path too, guarding
        // each level as a dotted null test does (measured 2026-11-28).
        assert!(crate::explain::sbe::Filter::parse_find(
            &doc! { "x": { "$in": [null, 1] } },
            &doc! { "x": { "$in": [null, 1] } },
            None
        )
        .is_some());
        assert!(crate::explain::sbe::Filter::parse_find(
            &doc! { "x.y": { "$in": [null, 1] } },
            &doc! { "x.y": { "$in": [null, 1] } },
            None
        )
        .is_some());
    }

    /// The projections mongod 8.2.11 builds over the scan (2026-11-14).
    #[test]
    fn projection_plans_are_mongods() {
        let x1 = || find(doc! { "x": 1 }, doc! { "x": { "$eq": 1 } }, 0, 0);
        let filter_at = |s: u32| {
            format!("[1] filter {{traverseF(s{s}, lambda(l2.0) {{ ((move(l2.0) == 1) ?: false) }}, false)}} \n")
        };
        let filter = filter_at(3);
        for (spec, program) in [
            (
                doc! { "y": 1 },
                "makeBsonObj(MakeObjSpec([y, _id], Closed, RetNothing, 0), s1)",
            ),
            (
                doc! { "_id": 1, "z": 1, "y": 1 },
                "makeBsonObj(MakeObjSpec([_id, z, y], Closed, RetNothing, 0), s1)",
            ),
            (
                doc! { "_id": 0, "z": 1, "y": 1 },
                "makeBsonObj(MakeObjSpec([z, y], Closed, RetNothing, 0), s1)",
            ),
            (
                doc! { "y": 0, "_id": 0 },
                "makeBsonObj(MakeObjSpec([y, _id], Open, RetInput, 0), s1)",
            ),
            (
                doc! { "_id": 0 },
                "makeBsonObj(MakeObjSpec([_id], Open, RetInput, 0), s1)",
            ),
            (doc! { "_id": 0, "x": 1 }, "newBsonObj(\"x\", s3)"),
        ] {
            assert_eq!(
                projected(&x1(), Some(spec.clone())),
                (
                    "$$RESULT=s4 env: {  }".to_string(),
                    format!("[2] project [s4 = {program}] \n{filter}{SCAN_X}")
                ),
                "{spec}"
            );
        }
        // One field of its own: the scan reads it before the filter's.
        assert_eq!(
            projected(&x1(), Some(doc! { "_id": 0, "y": 1 })),
            (
                "$$RESULT=s5 env: {  }".to_string(),
                format!(
                    "[2] project [s5 = newBsonObj(\"y\", s3)] \n{}\
                     [1] scan s1 s2 none none none none none none [s3 = y, s4 = x] @\"u\" true false ",
                    filter_at(4)
                )
            )
        );
        let closed = "makeBsonObj(MakeObjSpec([y, _id], Closed, RetNothing, 0), s1)";
        // Under a limit, over a skip.
        let limited = find(doc! { "x": 1 }, doc! { "x": { "$eq": 1 } }, 0, 2);
        assert_eq!(
            projected(&limited, Some(doc! { "y": 1 })),
            (
                "$$RESULT=s4 env: { s5 = 2 }".to_string(),
                format!("[3] limit s5 \n[2] project [s4 = {closed}] \n{filter}{SCAN_X}")
            )
        );
        let skipped = find(doc! { "x": 1 }, doc! { "x": { "$eq": 1 } }, 1, 0);
        assert_eq!(
            projected(&skipped, Some(doc! { "y": 1 })),
            (
                "$$RESULT=s5 env: { s4 = 1 }".to_string(),
                format!("[3] project [s5 = {closed}] \n[2] limitskip none s4 \n{filter}{SCAN_X}")
            )
        );
        let both = find(doc! { "x": 1 }, doc! { "x": { "$eq": 1 } }, 1, 2);
        assert_eq!(
            projected(&both, Some(doc! { "y": 1 })),
            (
                "$$RESULT=s5 env: { s4 = 1, s6 = 2 }".to_string(),
                format!(
                    "[4] limit s6 \n[3] project [s5 = {closed}] \n\
                     [2] limitskip none s4 \n{filter}{SCAN_X}"
                )
            )
        );
        let plan = build("u", &x1(), Some(&doc! { "_id": 0, "y": 1 })).unwrap();
        let qp = plan.winning_plan(false);
        let qp = qp.get_document("queryPlan").unwrap();
        assert_eq!(qp.get_str("stage"), Ok("PROJECTION_SIMPLE"));
        assert_eq!(
            qp.get_document("transformBy").unwrap(),
            &doc! { "_id": false, "y": true }
        );
        // A path: `PROJECTION_DEFAULT`, its levels nested (measured
        // 8.2.11, 2026-11-28).
        let plan = build("u", &x1(), Some(&doc! { "d.e": 1, "y": 1, "d.f": 1 })).unwrap();
        let qp = plan.winning_plan(false);
        let qp = qp.get_document("queryPlan").unwrap();
        assert_eq!(qp.get_str("stage"), Ok("PROJECTION_DEFAULT"));
        assert_eq!(
            qp.get_document("transformBy").unwrap(),
            &doc! { "d": { "e": true, "f": true }, "y": true, "_id": true }
        );
        // A field's value: the slot the filter reads too (measured 8.2.11,
        // 2026-11-29).
        let (slots, stages) = projected(&x1(), Some(doc! { "y": "$x" }));
        assert_eq!(slots, "$$RESULT=s5 env: {  }");
        assert!(stages.starts_with("[2] project [s5 = newBsonObj(\"_id\", s3, \"y\", s4)] \n"));
        // Not built: a mixed spec, a path collision.
        for spec in [doc! { "d": 1, "d.e": 1 }, doc! { "y": 1, "z": 0 }] {
            assert!(build("u", &x1(), Some(&spec)).is_none(), "{spec}");
        }
    }

    fn added(f: &Front, add: bson::Document) -> (String, String) {
        let plan = super::build_added("u", f, &[add]).expect("built");
        let sbp = plan.winning_plan(false);
        let sbp = sbp.get_document("slotBasedPlan").unwrap();
        (
            sbp.get_str("slots").unwrap().to_string(),
            sbp.get_str("stages").unwrap().to_string(),
        )
    }

    /// Two `$addFields`: a node each, one object made at the last.
    #[test]
    fn two_add_fields_make_one_object() {
        let f = front(doc! { "x": { "$eq": 1 } }, 0, 0);
        let plan = super::build_added("u", &f, &[doc! { "z": 1 }, doc! { "w": 1 }]).unwrap();
        let wp = plan.winning_plan(false);
        let stages = wp
            .get_document("slotBasedPlan")
            .unwrap()
            .get_str("stages")
            .unwrap();
        assert_eq!(
            stages,
            "[3] project [s6 = makeBsonObj(MakeObjSpec([z = Set(0), w = Set(1)], Open, NewObj, 0), s1, s4, s5)] \n\
             [3] project [s5 = 1] \n\
             [2] project [s4 = 1] \n\
             [1] filter {traverseF(s3, lambda(l2.0) { ((move(l2.0) == 1) ?: false) }, false)} \n\
             [1] scan s1 s2 none none none none none none [s3 = x] @\"u\" true false "
        );
        let qp = wp.get_document("queryPlan").unwrap();
        assert_eq!(qp.get_i32("planNodeId"), Ok(3));
        assert_eq!(
            qp.get_document("transformBy").unwrap(),
            &doc! { "w": { "$const": 1 } }
        );
        let inner = qp.get_document("inputStage").unwrap();
        assert_eq!(inner.get_str("stage"), Ok("PROJECTION_DEFAULT"));
        assert_eq!(inner.get_i32("planNodeId"), Ok(2));
    }

    /// The slot programs mongod 8.2.11 runs an `aggregate` of a `$match`
    /// and an `$addFields` with under `queryFramework: "sbe"`, measured
    /// 2026-11-14 (RM-542).
    #[test]
    fn add_fields_plans_are_mongods() {
        let eq1 = || doc! { "x": { "$eq": 1 } };
        let filter =
            "[1] filter {traverseF(s3, lambda(l2.0) { ((move(l2.0) == 1) ?: false) }, false)} \n";
        assert_eq!(
            added(&front(eq1(), 0, 0), doc! { "z": 1 }),
            (
                "$$RESULT=s5 env: {  }".to_string(),
                format!(
                    "[2] project [s5 = makeBsonObj(MakeObjSpec([z = Set(0)], Open, NewObj, 0), s1, s4)] \n\
                     [2] project [s4 = 1] \n{filter}\
                     [1] scan s1 s2 none none none none none none [s3 = x] @\"u\" true false "
                )
            )
        );
        assert_eq!(
            added(&front(doc! {}, 0, 0), doc! { "z": 1 }).1,
            "[2] project [s4 = makeBsonObj(MakeObjSpec([z = Set(0)], Open, NewObj, 0), s1, s3)] \n\
             [2] project [s3 = 1] \n\
             [1] scan s1 s2 none none none none none none [] @\"u\" true false "
        );
        assert_eq!(
            added(&front(eq1(), 0, 0), doc! { "z": "$y" }).1,
            "[2] project [s5 = makeBsonObj(MakeObjSpec([z = Set(0)], Open, NewObj, 0), s1, s3)] \n\
             [1] filter {traverseF(s4, lambda(l2.0) { ((move(l2.0) == 1) ?: false) }, false)} \n\
             [1] scan s1 s2 none none none none none none [s3 = y, s4 = x] @\"u\" true false "
        );
        assert_eq!(
            added(&front(eq1(), 0, 2), doc! { "z": 1 }).1,
            format!(
                "[3] project [s6 = makeBsonObj(MakeObjSpec([z = Set(0)], Open, NewObj, 0), s1, s5)] \n\
                 [3] project [s5 = 1] \n\
                 [2] limit s4 \n{filter}\
                 [1] scan s1 s2 none none none none none none [s3 = x] @\"u\" true false "
            )
        );
    }

    /// A sort on one top-level field: `sort` over a `project` of its key,
    /// the key's field read first (mongod 8.2.11, measured 2026-11-26).
    #[test]
    fn sort_plans_are_mongods() {
        let gt1 = || front(doc! { "x": { "$gt": 1 } }, 0, 0);
        let sorted = |f: &Front, field: &str, desc: bool| {
            let plan =
                super::build_sorted("u", f, &[(field.to_string(), desc)], None).expect("built");
            let sbp = plan.winning_plan(false);
            let sbp = sbp.get_document("slotBasedPlan").unwrap();
            (
                sbp.get_str("slots").unwrap().to_string(),
                sbp.get_str("stages").unwrap().to_string(),
            )
        };
        assert_eq!(
            sorted(&gt1(), "y", false),
            (
                "$$RESULT=s1 env: {  }".to_string(),
                "[2] sort [s5] [asc] [s1] \n\
                 [2] project [s5 = getSortKeyAsc(s3)] \n\
                 [1] filter {traverseF(s4, lambda(l2.0) { ((move(l2.0) > 1) ?: false) }, false)} \n\
                 [1] scan s1 s2 none none none none none none [s3 = y, s4 = x] @\"u\" true false "
                    .to_string()
            )
        );
        assert_eq!(
            sorted(&front(doc! { "x": { "$gt": 1 } }, 0, 2), "y", true),
            (
                "$$RESULT=s1 env: { s6 = 2 }".to_string(),
                "[2] sort [s5] [desc] [s1] s6 \n\
                 [2] project [s5 = getSortKeyDesc(s3)] \n\
                 [1] filter {traverseF(s4, lambda(l2.0) { ((move(l2.0) > 1) ?: false) }, false)} \n\
                 [1] scan s1 s2 none none none none none none [s3 = y, s4 = x] @\"u\" true false "
                    .to_string()
            )
        );
        let keys = |k: &[(&str, bool)]| -> Vec<(String, bool)> {
            k.iter().map(|(f, d)| (f.to_string(), *d)).collect()
        };
        let multi = |f: &Front, k: &[(&str, bool)]| {
            let plan = super::build_sorted("u", f, &keys(k), None).expect("built");
            let sbp = plan.winning_plan(false);
            let sbp = sbp.get_document("slotBasedPlan").unwrap();
            sbp.get_str("stages").unwrap().to_string()
        };
        // Two keys and three (mongod 8.2.11, measured 2026-11-28).
        assert_eq!(
            multi(&gt1(), &[("z", false), ("y", true)]),
            "[2] sort [s6, s7] [asc, desc] [s1] \n\
             [2] project [s6 = getSortKeyAsc(s4), s7 = getSortKeyDesc(s3), s8 = ((!((isArray(s4) ?: false)) || !((isArray(s3) ?: false))) || fail(2, \"cannot sort with keys that are parallel arrays\"))] \n\
             [1] filter {traverseF(s5, lambda(l2.0) { ((move(l2.0) > 1) ?: false) }, false)} \n\
             [1] scan s1 s2 none none none none none none [s3 = y, s4 = z, s5 = x] @\"u\" true false "
        );
        let a1 = front(doc! { "a": { "$eq": 1 } }, 0, 0);
        let three = multi(&a1, &[("z", false), ("y", false), ("b", true)]);
        assert!(three.contains(
            "s10 = ((((((isArray(s5) ?: false) <=> false) + ((isArray(s4) ?: false) <=> false)) + ((isArray(s3) ?: false) <=> false)) <= 1) || fail(2, "
        ), "{three}");
        // A skip: `limitskip none` over the sort, its slot after the sort's.
        assert_eq!(
            sorted(&front(doc! { "x": { "$gt": 1 } }, 1, 0), "y", false),
            (
                "$$RESULT=s1 env: { s6 = 1 }".to_string(),
                "[3] limitskip none s6 \n\
                 [2] sort [s5] [asc] [s1] \n\
                 [2] project [s5 = getSortKeyAsc(s3)] \n\
                 [1] filter {traverseF(s4, lambda(l2.0) { ((move(l2.0) > 1) ?: false) }, false)} \n\
                 [1] scan s1 s2 none none none none none none [s3 = y, s4 = x] @\"u\" true false "
                    .to_string()
            )
        );
        // A skip and a limit: the sort's top-k a `let` of their sum, the
        // frame after the filter's, and no limit stage over the skip, the
        // skip's slot first (Linux mongod 8.2.11 and 8.2.12, 2026-11-28).
        let (slots, stages) = sorted(&front(doc! { "x": { "$gt": 1 } }, 1, 2), "y", false);
        assert_eq!(slots, "$$RESULT=s1 env: { s6 = 1, s7 = 2 }");
        assert_eq!(
            stages,
            "[3] limitskip none s6 \n\
             [2] sort [s5] [asc] [s1] \n    \
             let [\n        \
             l4.0 = (s7 + s6) \n    \
             ] \n    \
             in \n        \
             if typeMatch(l4.0, 262144) \n        \
             then makeOwn(move(l4.0)) \n        \
             else 9223372036854775807ll \n\
             \n\
             [2] project [s5 = getSortKeyAsc(s3)] \n\
             [1] filter {traverseF(s4, lambda(l2.0) { ((move(l2.0) > 1) ?: false) }, false)} \n\
             [1] scan s1 s2 none none none none none none [s3 = y, s4 = x] @\"u\" true false "
        );
        // Not built: a path of three levels with another key.
        let k = [("d.e.f".to_string(), false), ("x".to_string(), false)];
        assert!(super::build_sorted("u", &gt1(), &k, None).is_none());
        // A path: its frames start two per level after the filter's
        // (mongod 8.2.11, 2026-11-29).
        assert_eq!(
            sorted(&gt1(), "d.e", false).1,
            "[2] sort [s5] [asc] [s1] \n\
             [2] project [s5 = \n    \
             let [\n        \
             l6.0 = traverseP(s3, lambda(l7.0) { getSortKeyAsc(getField(move(l7.0), \"e\")) }, 1) \n    \
             ] \n    \
             in \n        \
             if (isArray(s3) ?: false) \n        \
             then getNonLeafSortKeyAsc(move(l6.0)) \n        \
             else (makeOwn(move(l6.0)) ?: null) \n\
             ] \n\
             [1] filter {traverseF(s4, lambda(l2.0) { ((move(l2.0) > 1) ?: false) }, false)} \n\
             [1] scan s1 s2 none none none none none none [s3 = d, s4 = x] @\"u\" true false "
        );
    }

    /// A projection under the sort when it keeps the key and there is no
    /// limit, over it otherwise (mongod 8.2.11, 2026-11-28).
    #[test]
    fn projected_sort_plans_are_mongods() {
        let stages = |f: &Front, p: bson::Document| {
            let keys = [("y".to_string(), false)];
            let plan = super::build_sorted("u", f, &keys, Some(&p)).expect("built");
            let sbp = plan.winning_plan(false);
            let sbp = sbp.get_document("slotBasedPlan").unwrap();
            sbp.get_str("stages").unwrap().to_string()
        };
        let gt1 = |skip, limit| front(doc! { "x": { "$gt": 1 } }, skip, limit);
        assert_eq!(
            stages(&gt1(0, 0), doc! { "y": 1 }),
            "[3] sort [s6] [asc] [s5] \n\
             [3] project [s6 = getSortKeyAsc(s3)] \n\
             [2] project [s5 = makeBsonObj(MakeObjSpec([y, _id], Closed, RetNothing, 0), s1)] \n\
             [1] filter {traverseF(s4, lambda(l2.0) { ((move(l2.0) > 1) ?: false) }, false)} \n\
             [1] scan s1 s2 none none none none none none [s3 = y, s4 = x] @\"u\" true false "
        );
        assert_eq!(
            stages(&gt1(1, 0), doc! { "_id": 0, "x": 1 }),
            "[4] project [s7 = newBsonObj(\"x\", s3)] \n\
             [3] limitskip none s6 \n\
             [2] sort [s5] [asc] [s3] \n\
             [2] project [s5 = getSortKeyAsc(s4)] \n\
             [1] filter {traverseF(s3, lambda(l2.0) { ((move(l2.0) > 1) ?: false) }, false)} \n\
             [1] scan s1 s2 none none none none none none [s3 = x, s4 = y] @\"u\" true false "
        );
    }
}
