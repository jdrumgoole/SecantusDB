//! The filter mongod 8.2.11 puts over a collection scan it runs in SBE,
//! built as `generateFilter` (`gen_filter.cpp`) builds it.
//!
//! The filter is the query as the planner canonicalised it (`parsedQuery`):
//! an `$and` is right-nested `&&`s in the canonical order of its children,
//! and a comparison on a path is a `traverseF` per path component, each
//! level's lambda reading the field of the one before with `getField`, the
//! innermost one comparing (`((move(l) > c) ?: false)`).
//!
//! Lambda frames: generating the program takes one frame id per lambda
//! before the lambdas take theirs, so with `n` lambdas they are numbered
//! `n + 1`, `n + 2`, ... in the order the program prints them (measured
//! 2026-11-08: one comparison is `l2.0`, an `$and` of three `l4.0` to
//! `l6.0`, `d.e` `l3.0` and `l4.0`).
//!
//! Built here: `$eq`, `$lt`, `$lte`, `$gt` and `$gte` of a number (not NaN),
//! a string or a boolean, on a path of named fields, and `$and`s of those;
//! given the command's filter (`Filter::parse_find`), also an `$in` of such values (and
//! null, on a one-field path, with the value folded as `$eq: null` folds it): `isMember` against an `InList` the plan's environment binds, its
//! values in the command's own order (the `parsedQuery` sorts them). An
//! `$eq: null` on a one-field path (`typeMatch` folding undefined and
//! Nothing to null) and the `$not: {$eq: c}` a `$ne` canonicalises to
//! (`!(traverseF(...))`) are built too (RM-071), and `$exists` on a one-field
//! path (`exists(s)` of its slot; `$exists: false` is `!(exists(s))`).
//! A top-level `$or` of those leaves is right-nested `||`s,
//! numbered as an `$and` is, and an `$and` / `$or` nested in either is
//! its own parenthesised `&&`s / `||`s (measured 8.2.11, 2026-11-29). A
//! `$nor` is the `!` of its children's `||`s, and a `$not` of any of the
//! comparisons the `!` of its traversal (measured 8.2.11, 2026-11-30).
//! A `$type` is a `typeMatch` against the mask of its types and a `$size` a
//! comparison of `getArraySize`; a `$size`, and a `$type` that takes
//! arrays, reads its last field whole, as `$exists` does (2026-11-30).
//! A `$mod` compares `mod` of the value truncated to an int64 (2026-11-30).
//! A `$regex` is an equality with the regex itself or a `regexMatch` of its
//! compiled pattern, on the value traversed (2026-11-30).
//! Anything else returns `None` and the pipeline is explained classically.

use super::expr::{code_mask, BinOp, Expr, PcreRegex, Slot};
use super::gen_expression::{pred_of, Cmp, Gen, Node, Pred, Val};
use bson::{Bson, Document};
use secantus_core::collation::Collation;
use std::collections::BTreeSet;

/// `getBSONTypeMask(Undefined)`: the mask `typeMatch` folds to null in an
/// `$eq: null`.
const UNDEFINED_MASK: u32 = 1024;

/// What a leaf tests its path's values with.
#[derive(Clone, Debug)]
enum Test {
    Compare(BinOp, Bson),
    /// `$in`: the values as the command gave them. One holding null tests
    /// the value folded as `$eq: null` folds it (Nothing and undefined
    /// read as null), on a one-field path only.
    In(Vec<Bson>),
    /// `$eq: null`: null, undefined or missing (`generateComparison`'s
    /// null case, `typeMatch` of undefined folding it to null).
    Null,
    /// `$exists: true`: `exists(s)` of the field's slot, no traversal; a
    /// `$exists: false` is its `$not`.
    Exists,
    /// `$type`: `(typeMatch(v, mask) ?: false)`.
    Type(u32),
    /// `$size`: `((getArraySize(v) == n) ?: false)`.
    Size(i32),
    /// `$mod`, its divisor and remainder:
    /// `((mod(convert ( trunc(v), int64), dll) == rll) ?: false)`.
    Mod(i64, i64),
    /// `$regex`, with its options as the query gave them:
    /// `(((v == /p/o) ?: false) || (regexMatch(PcreRegex(/p/f), v) ?: false))`.
    Regex(bson::Regex, PcreRegex),
    /// The value form of `$elemMatch` over comparisons, on one field, in
    /// the `parsedQuery`'s order: `((isArray(s) && traverseF(s, lambda(l)
    /// { <tests of l joined by &&> }, false)) ?: false)` (measured 8.2.11,
    /// 2026-12-07; the local is moved only when read once).
    ElemMatch(Vec<(BinOp, Bson)>),
    /// `{$expr: {<cmp>: ["$field", <constant>]}}`: the aggregation
    /// expression's comparison of the field's slot, with no traversal
    /// (`ExpressionCompare`, `gen_expression.rs`).
    Expr(Cmp, Bson),
}

/// `getBSONTypeMask(Array)`.
const ARRAY_MASK: u32 = 1 << 4;

impl Test {
    /// Whether the test reads the path's last field as it is, an array
    /// whole (`LeafTraversalMode::kDoNotTraverseLeaf`): `$exists`, `$size`,
    /// and a `$type` whose types include the array (measured 8.2.11,
    /// 2026-11-30).
    fn reads_leaf_whole(&self) -> bool {
        match self {
            Test::Exists | Test::Size(_) => true,
            Test::Type(mask) => mask & ARRAY_MASK != 0,
            Test::Compare(..)
            | Test::In(_)
            | Test::Null
            | Test::Mod(..)
            | Test::Regex(..)
            | Test::ElemMatch(_)
            | Test::Expr(..) => false,
        }
    }
}

/// The mask of a `parsedQuery`'s `$type` list, `"number"` being the four
/// numeric types.
fn type_list_mask(codes: &[Bson]) -> Option<u32> {
    let mut mask = 0;
    for code in codes {
        mask |= match code {
            Bson::String(s) if s == "number" => {
                [1, 16, 18, 19].into_iter().fold(0, |m, c| m | code_mask(c))
            }
            Bson::Int32(n) => code_mask(*n),
            _ => return None,
        };
    }
    (mask != 0).then_some(mask)
}

/// One comparison of the filter.
#[derive(Clone, Debug)]
struct Leaf {
    path: Vec<String>,
    test: Test,
    /// Under a `$not` (a `$ne` canonicalises to `$not: {$eq}`): the
    /// traversal's answer negated, `!(traverseF(...))`.
    negated: bool,
}

impl Leaf {
    /// The last argument of the innermost `traverseF`: true when the
    /// comparison is to an array, or an `$in` list holds one, which the
    /// whole array may match (measured 8.2.11, RM-1087).
    fn whole_array(&self) -> bool {
        match &self.test {
            Test::Compare(_, v) => matches!(v, Bson::Array(_)),
            Test::In(values) => values.iter().any(|v| matches!(v, Bson::Array(_))),
            _ => false,
        }
    }

    /// A null test on a dotted path, or an `$in` holding null on one:
    /// `null_traverse`'s shape (measured 2026-11-28).
    fn dotted_null(&self) -> bool {
        self.path.len() > 1
            && match &self.test {
                Test::Null => true,
                Test::In(values) => values.iter().any(|v| matches!(v, Bson::Null)),
                _ => false,
            }
    }

    /// The frame ids generating the program takes before the lambdas take
    /// theirs. A leaf read whole (`exists`, `getArraySize`, a `typeMatch` of
    /// arrays) has no lambda but takes one all the same; a
    /// dotted null test takes `2n - 1` for `n` components (measured
    /// 2026-11-28: `d.e` alone numbers its lambdas from `l4`, `d.e.f` from
    /// `l6`).
    fn taken(&self) -> u32 {
        let n = self.path.len() as u32;
        if self.dotted_null() {
            2 * n - 1
        } else if matches!(self.test, Test::ElemMatch(_)) {
            // Measured 2026-12-07: `{r: {$elemMatch: {$gt: 3}}}` alone
            // numbers its lambda `l3`, one more than a plain leaf's `l2`.
            n + 1
        } else {
            n
        }
    }

    /// The frame ids its program numbers: a lambda per component, and a
    /// dotted null test's `let` per level strictly inside the path; an
    /// leaf read whole has no lambda for its last component (measured
    /// 8.2.11, RM-827: the `$lookup` over `{q: {$exists: true}}` numbers
    /// its local key from `l3`, over `{"q.x": ...}` from `l5`).
    fn used(&self) -> u32 {
        let n = self.path.len() as u32;
        if matches!(self.test, Test::Expr(..)) {
            0
        } else if self.dotted_null() {
            2 * n - 2
        } else if self.test.reads_leaf_whole() {
            n - 1
        } else {
            n
        }
    }
}

/// A filter, ready to be given its slots.
#[derive(Clone, Debug)]
pub(crate) struct Filter {
    /// The conjuncts (or disjuncts) in canonical order; one for a lone
    /// comparison.
    leaves: Vec<Leaf>,
    /// How the top level's children are joined: by `&&`, by `||`, or by
    /// `||` and negated. `And` for a lone comparison.
    logic: Logic,
    /// The top level's children: each a leaf (the next of `leaves`, in
    /// order) or a nested `$and` / `$or` of its own children, which prints
    /// as its own right-nested `&&`s / `||`s in parentheses (measured
    /// 8.2.11, 2026-11-29; the lambdas are numbered over the whole tree).
    shape: Vec<Shape>,
    /// Whether a string comparison takes the query's collator (a `$lookup`
    /// under one, RM-1087): `(v ==[sN] "X")`, the collator's slot the next
    /// free one when the first such comparison is built (measured 8.2.11).
    collated: bool,
    /// Per leaf, the `parsedQuery`'s `$in` list it was built from (sorted,
    /// and under a collation sorted and de-duplicated by the collator);
    /// what a leaf lists under the query's collation (RM-10070).
    parsed_lists: Vec<Option<Vec<Bson>>>,
}

/// One child of an `$and` / `$or` in the filter's tree.
#[derive(Clone, Debug)]
enum Shape {
    Leaf,
    Group(Logic, Vec<Shape>),
}

/// How a group joins its children's programs.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Logic {
    And,
    Or,
    /// `!(...)` of the children joined as an `$or`'s are; of the lone
    /// child's program when there is one (measured 8.2.11, 2026-11-30).
    Nor,
}

/// The `$and`, `$or` or `$nor` that `clause` is, with its children.
fn group(clause: &Document) -> Option<(Logic, &Vec<Bson>)> {
    let (name, value) = clause.iter().next().filter(|_| clause.len() == 1)?;
    let logic = match name.as_str() {
        "$and" => Logic::And,
        "$or" => Logic::Or,
        "$nor" => Logic::Nor,
        _ => return None,
    };
    Some((logic, value.as_array()?))
}

/// The leaf of a filter that is one `$expr` comparison of a top-level field
/// to a constant: the `parsedQuery`'s `{$and: [{$expr: ...}, {f:
/// {$_internalExprEq: c}}]}` (the second clause only bounds an index scan, and
/// the collection scan's filter holds the first alone), the same `$and` of the
/// `$expr` alone, or the bare clause.
fn expr_leaf(parsed: &Document) -> Option<Leaf> {
    let clauses: Vec<&Document> = match parsed.get("$and") {
        Some(Bson::Array(a)) if parsed.len() == 1 => {
            a.iter().map(Bson::as_document).collect::<Option<_>>()?
        }
        _ => vec![parsed],
    };
    let (first, rest) = clauses.split_first()?;
    if rest.len() > 1 || first.len() != 1 {
        return None;
    }
    if let [only] = rest {
        let (_, cond) = only.iter().next().filter(|_| only.len() == 1)?;
        let (op, _) = cond.as_document()?.iter().next()?;
        if !op.starts_with("$_internalExpr") {
            return None;
        }
    }
    let Some(Bson::Document(e)) = first.get("$expr") else {
        return None;
    };
    let Pred::Compare(cmp, operand, constant) = pred_of(&Bson::Document(e.clone()))? else {
        return None;
    };
    let Node::Field(field) = *operand else {
        return None;
    };
    comparable(&constant).then_some(Leaf {
        path: vec![field],
        test: Test::Expr(cmp, constant),
        negated: false,
    })
}

/// The children of `clauses` as shapes, pushing their leaves onto `leaves`
/// in the order the program prints them, and onto `lists` each leaf's
/// `parsedQuery` `$in` list (sorted) and whether an `$or` is above it.
fn shapes(
    clauses: &[Bson],
    raw: Option<&Document>,
    under_or: bool,
    leaves: &mut Vec<Leaf>,
    lists: &mut Vec<(bool, Option<Vec<Bson>>)>,
) -> Option<Vec<Shape>> {
    clauses
        .iter()
        .map(|c| {
            let c = c.as_document()?;
            if let Some((logic, inner)) = group(c) {
                let or = under_or || logic == Logic::Or;
                return Some(Shape::Group(logic, shapes(inner, raw, or, leaves, lists)?));
            }
            leaves.push(leaf(c, raw)?);
            lists.push((under_or, parsed_in(c)));
            Some(Shape::Leaf)
        })
        .collect()
}

/// The sorted `$in` list of the `parsedQuery` clause `clause` (under a
/// `$not` too); `None` for any other clause.
fn parsed_in(clause: &Document) -> Option<Vec<Bson>> {
    let (_, cond) = clause.iter().next().filter(|_| clause.len() == 1)?;
    let mut cond = cond.as_document()?;
    if let Some(Bson::Document(inner)) = cond.get("$not").filter(|_| cond.len() == 1) {
        cond = inner;
    }
    match cond.get("$in").filter(|_| cond.len() == 1) {
        Some(Bson::Array(values)) => Some(values.clone()),
        _ => None,
    }
}

/// The `$in` lists mongod 8.2 has sorted in place by the time it builds
/// the plan, printed sorted (RM-900): `InListData` prints its sorted
/// elements once something has asked for them. The boolean simplifier
/// compares each predicate with the ones before it by `equivalent()`,
/// which sorts two `$in`s on one path whose BSON type masks match (a
/// `$nin`'s `$in` included); and a list beneath an `$or` prints sorted
/// whatever its types (measured 8.2.11, 2026-12-07).
fn sort_lists(leaves: &mut [Leaf], lists: &[(bool, Option<Vec<Bson>>)]) {
    let mask = |values: &[Bson]| {
        let mut types: Vec<u8> = values.iter().map(|v| v.element_type() as u8).collect();
        types.sort_unstable();
        types.dedup();
        types
    };
    let keys: Vec<Option<(Vec<String>, Vec<u8>)>> = leaves
        .iter()
        .zip(lists)
        .map(|(l, (_, sorted))| match (&l.test, sorted) {
            (Test::In(values), Some(_)) => Some((l.path.clone(), mask(values))),
            _ => None,
        })
        .collect();
    for (i, l) in leaves.iter_mut().enumerate() {
        let (under_or, Some(sorted)) = &lists[i] else {
            continue;
        };
        let Some(key) = &keys[i] else {
            continue;
        };
        let paired = keys
            .iter()
            .enumerate()
            .any(|(j, k)| j != i && k.as_ref() == Some(key));
        if *under_or || paired {
            l.test = Test::In(sorted.clone());
        }
    }
}

/// `parts` joined right-nested: `(a op (b op c))`, negated for a `$nor`.
fn joined(mut parts: Vec<Expr>, logic: Logic) -> Option<Expr> {
    let op = match logic {
        Logic::And => BinOp::LogicAnd,
        Logic::Or | Logic::Nor => BinOp::LogicOr,
    };
    let mut out = parts.pop()?;
    while let Some(prev) = parts.pop() {
        out = Expr::bin(op, prev, out);
    }
    Some(match logic {
        Logic::Nor => Expr::Not(Box::new(out)),
        Logic::And | Logic::Or => out,
    })
}

/// The program of `shape`, taking its leaves' programs from `built` in order.
fn assemble(shape: &[Shape], logic: Logic, built: &mut std::vec::IntoIter<Expr>) -> Option<Expr> {
    let parts = shape
        .iter()
        .map(|s| match s {
            Shape::Leaf => built.next(),
            Shape::Group(inner_logic, inner) => assemble(inner, *inner_logic, built),
        })
        .collect::<Option<Vec<Expr>>>()?;
    joined(parts, logic)
}

fn op_of(name: &str) -> Option<BinOp> {
    Some(match name {
        "$eq" => BinOp::Eq,
        "$lt" => BinOp::Lt,
        "$lte" => BinOp::Lte,
        "$gt" => BinOp::Gt,
        "$gte" => BinOp::Gte,
        _ => return None,
    })
}

/// The constants a comparison here takes: what the printer reproduces.
fn comparable(v: &Bson) -> bool {
    match v {
        Bson::Double(d) => !d.is_nan(),
        Bson::Int32(_) | Bson::Int64(_) | Bson::Boolean(_) => true,
        // A quote or a backslash prints as written (measured 8.2.11,
        // RM-10072).
        Bson::String(s) => !s.chars().any(char::is_control) && super::print::prints_as_text(s),
        _ => false,
    }
}

/// Whether a comparison may take `v` as its constant: what `comparable`
/// takes, and a document or an array of those, nested (null too), which
/// the printer writes as `ValuePrinter` does (measured 8.2.11, RM-1087).
fn comparable_const(v: &Bson) -> bool {
    match v {
        Bson::Document(d) => d.values().all(comparable_nested),
        Bson::Array(a) => a.iter().all(comparable_nested),
        other => comparable(other),
    }
}

fn comparable_nested(v: &Bson) -> bool {
    matches!(v, Bson::Null) || comparable_const(v)
}

fn is_container(v: &Bson) -> bool {
    matches!(v, Bson::Document(_) | Bson::Array(_))
}

/// The test of a `$regex` with its `$options`, as the `parsedQuery` holds
/// them; `None` for anything else.
fn regex_test(cond: &Document) -> Option<Test> {
    let pattern = cond.get_str("$regex").ok()?;
    let options = match cond.get("$options") {
        None => "",
        Some(o) => o.as_str()?,
    };
    let keys = 1 + usize::from(cond.contains_key("$options"));
    if cond.len() != keys || !super::print::prints_as_text(pattern) {
        return None;
    }
    let compiled = PcreRegex::new(pattern, options)?;
    let written = bson::Regex {
        pattern: pattern.to_string(),
        options: options.to_string(),
    };
    Some(Test::Regex(written, compiled))
}

fn leaf(clause: &Document, raw: Option<&Document>) -> Option<Leaf> {
    let (path, cond) = clause.iter().next().filter(|_| clause.len() == 1)?;
    if path.starts_with('$') {
        return None;
    }
    let parts: Vec<String> = path.split('.').map(str::to_string).collect();
    if parts.iter().any(|p| {
        p.is_empty() || p.bytes().all(|b| b.is_ascii_digit()) || !super::print::prints_as_text(p)
    }) {
        return None;
    }
    let Bson::Document(cond) = cond else {
        return None;
    };
    let (pattern, under_not) = match cond.get("$not") {
        Some(Bson::Document(inner)) if cond.len() == 1 => (inner, true),
        _ => (cond, false),
    };
    if pattern.contains_key("$regex") {
        return Some(Leaf {
            path: parts,
            test: regex_test(pattern)?,
            negated: under_not,
        });
    }
    let (mut name, mut value) = cond.iter().next().filter(|_| cond.len() == 1)?;
    let mut negated = false;
    if name == "$not" {
        // The `$not: {$eq: c}` a `$ne` becomes (measured 2026-11-14), the
        // `$not` of another comparison (measured 2026-11-30),
        let Bson::Document(inner) = value else {
            return None;
        };
        let (n, v) = inner.iter().next().filter(|_| inner.len() == 1)?;
        // and the `$not: {$in}` a `$nin` of two or more values becomes.
        if op_of(n).is_none()
            && !matches!(
                n.as_str(),
                "$exists" | "$in" | "$type" | "$size" | "$mod" | "$elemMatch"
            )
        {
            return None;
        }
        (name, value, negated) = (n, v, true);
    }
    if name == "$exists" {
        // The planner canonicalises `$exists: false` to `$not: {$exists:
        // true}`; measured on one field and on dotted paths (2026-11-28).
        return matches!(value, Bson::Boolean(true)).then_some(Leaf {
            path: parts,
            test: Test::Exists,
            negated,
        });
    }
    if name == "$type" {
        return Some(Leaf {
            path: parts,
            test: Test::Type(type_list_mask(value.as_array()?)?),
            negated,
        });
    }
    if name == "$elemMatch" {
        // The value form over comparisons, on one field only: the object
        // form and a dotted path build other shapes (measured 2026-11-30).
        let Bson::Document(tests) = value else {
            return None;
        };
        if parts.len() != 1 || tests.is_empty() {
            return None;
        }
        let tests = tests
            .iter()
            .map(|(op, c)| {
                op_of(op)
                    .filter(|_| comparable(c))
                    .map(|op| (op, c.clone()))
            })
            .collect::<Option<Vec<_>>>()?;
        return Some(Leaf {
            path: parts,
            test: Test::ElemMatch(tests),
            negated,
        });
    }
    if name == "$size" {
        return Some(Leaf {
            path: parts,
            test: Test::Size(value.as_i32()?),
            negated,
        });
    }
    if name == "$mod" {
        // The `parsedQuery` holds both as int64s.
        let [Bson::Int64(divisor), Bson::Int64(remainder)] = value.as_array()?.as_slice() else {
            return None;
        };
        return (*divisor != 0).then_some(Leaf {
            path: parts,
            test: Test::Mod(*divisor, *remainder),
            negated,
        });
    }
    if name == "$eq" && matches!(value, Bson::Null) {
        // A dotted path's null test reads the levels above it as well
        // (`null_traverse`, measured 2026-11-28).
        return Some(Leaf {
            path: parts,
            test: Test::Null,
            negated,
        });
    }
    if name == "$in" {
        // A `$nin` is `$not: {$in}`: the `$in`'s program negated
        // (measured 2026-11-28, one field and dotted).
        let sorted = value.as_array()?;
        // A list holding a document or an array is searched by binary
        // search, so it prints sorted and de-duplicated, as the
        // `parsedQuery` holds it (measured 8.2.11, RM-1087).
        let values = if sorted.iter().any(is_container) {
            sorted.clone()
        } else {
            raw_in(raw?, path, sorted)?
        };
        if negated && parts.len() > 1 && values.iter().any(|v| matches!(v, Bson::Null)) {
            // A dotted `$nin` holding null: unmeasured.
            return None;
        }
        // A null member on a dotted path reads the levels above it as
        // well (`null_traverse`, measured 2026-11-28).
        let printable = values.iter().all(|v| {
            matches!(v, Bson::Null)
                || ((comparable(v) || (is_container(v) && comparable_const(v)))
                    && super::print::list_value(v).is_some())
        });
        return printable.then_some(Leaf {
            path: parts,
            test: Test::In(values),
            negated,
        });
    }
    let op = op_of(name)?;
    comparable_const(value).then(|| Leaf {
        path: parts,
        test: Test::Compare(op, value.clone()),
        negated,
    })
}

/// The `$in` or `$nin` list on `path` in the command's filter `raw` that
/// `parsed`, the sorted list of the `parsedQuery`, was made from, in the
/// command's own order. A `$nor` or `$not` around it can have turned one
/// operator into the other, so it is the values that say which list it is.
/// `None` when no list holds them, or lists of different orders do.
fn raw_in(raw: &Document, path: &str, parsed: &[Bson]) -> Option<Vec<Bson>> {
    fn lists(cond: &Document, found: &mut Vec<Vec<Bson>>) {
        for (op, v) in cond {
            match (op.as_str(), v) {
                ("$in" | "$nin", Bson::Array(values)) => found.push(values.clone()),
                ("$not", Bson::Document(inner)) => lists(inner, found),
                _ => {}
            }
        }
    }
    /// The values of an `$or` whose every child is an equality on `path`,
    /// which the optimizer merges into one `$in` (`{$or: [{a: 1}, {a: 2}]}`),
    /// in the order the command gave them.
    fn merged(clauses: &[Bson], path: &str) -> Option<Vec<Bson>> {
        clauses
            .iter()
            .map(|c| {
                let c = c.as_document().filter(|c| c.len() == 1)?;
                match c.get(path)? {
                    Bson::Document(d) if d.len() == 1 && d.contains_key("$eq") => {
                        d.get("$eq").cloned()
                    }
                    Bson::Document(d) if d.keys().any(|k| k.starts_with('$')) => None,
                    other => Some(other.clone()),
                }
            })
            .collect()
    }
    fn walk(d: &Document, path: &str, found: &mut Vec<Vec<Bson>>) {
        if let Some(Bson::Document(cond)) = d.get(path) {
            lists(cond, found);
        }
        for key in ["$and", "$or", "$nor"] {
            if let Some(Bson::Array(clauses)) = d.get(key) {
                if key == "$or" {
                    found.extend(merged(clauses, path));
                }
                for c in clauses.iter().filter_map(Bson::as_document) {
                    walk(c, path, found);
                }
            }
        }
    }
    let within = |a: &[Bson], b: &[Bson]| {
        a.iter()
            .all(|x| b.iter().any(|y| secantus_core::order::cmp(x, y).is_eq()))
    };
    let mut found = Vec::new();
    walk(raw, path, &mut found);
    found.retain(|values| within(values, parsed) && within(parsed, values));
    let first = found.first()?.clone();
    found.iter().all(|v| *v == first).then_some(first)
}

impl Filter {
    /// The filter of `parsed` (a `parsedQuery`); `None` when it is empty or
    /// outside what is built here; the tests' form, without an `$in`.
    #[cfg(test)]
    pub fn parse(parsed: &Document) -> Option<Filter> {
        Self::parse_with(parsed, None)
    }

    /// The filter of a `find` whose command filter is `raw` and whose
    /// `parsedQuery` is `parsed`: an `$in` is built too.
    ///
    /// `collation` is the query's: the lists are matched to the
    /// `parsedQuery`'s by the collator, which sorts and de-duplicates them.
    pub fn parse_find(
        parsed: &Document,
        raw: &Document,
        collation: Option<&Collation>,
    ) -> Option<Filter> {
        let _active = collation.map(|c| secantus_core::collation::activate(Some(c)));
        Self::parse_with(parsed, Some(raw))
    }

    fn parse_with(parsed: &Document, raw: Option<&Document>) -> Option<Filter> {
        if let Some(leaf) = expr_leaf(parsed) {
            return Some(Filter {
                leaves: vec![leaf],
                logic: Logic::And,
                shape: vec![Shape::Leaf],
                collated: false,
                parsed_lists: vec![None],
            });
        }
        let top = group(parsed);
        let mut leaves = Vec::new();
        let mut lists = Vec::new();
        let (logic, shape) = match top {
            Some((logic, clauses)) => (
                logic,
                shapes(clauses, raw, logic == Logic::Or, &mut leaves, &mut lists)?,
            ),
            None => {
                leaves.push(leaf(parsed, raw)?);
                lists.push((false, parsed_in(parsed)));
                (Logic::And, vec![Shape::Leaf])
            }
        };
        sort_lists(&mut leaves, &lists);
        let parsed_lists = lists.into_iter().map(|(_, sorted)| sorted).collect();
        Some(Filter {
            leaves,
            logic,
            shape,
            collated: false,
            parsed_lists,
        })
    }

    /// Whether the filter is measured under a collation: a comparison to a
    /// string, a document or an array takes the collator, and so does an
    /// `$in` list (sorted and de-duplicated by it, see [`under_collation`]);
    /// an `$elemMatch` over strings is not measured.
    ///
    /// [`under_collation`]: Filter::under_collation
    pub fn collatable(&self, collation: &Collation) -> bool {
        let _active = secantus_core::collation::activate(Some(collation));
        let strings = |v: &Bson| match v {
            Bson::String(_) => true,
            Bson::Document(d) => d
                .values()
                .any(|e| matches!(e, Bson::String(_)) || nested_string(e)),
            Bson::Array(a) => a
                .iter()
                .any(|e| matches!(e, Bson::String(_)) || nested_string(e)),
            _ => false,
        };
        fn nested_string(v: &Bson) -> bool {
            match v {
                Bson::String(_) => true,
                Bson::Document(d) => d.values().any(nested_string),
                Bson::Array(a) => a.iter().any(nested_string),
                _ => false,
            }
        }
        self.leaves.iter().all(|l| match &l.test {
            Test::ElemMatch(tests) => !tests.iter().any(|(_, c)| strings(c)),
            _ => true,
        })
    }

    /// Whether the filter is under the query's collator.
    pub fn is_collated(&self) -> bool {
        self.collated
    }

    /// The filter with its string comparisons under the query's collator.
    ///
    /// An `$in` list that holds a string, a document or an array is the
    /// collator's: sorted by it, the first of the members it calls equal
    /// kept (the `parsedQuery`'s list; mongod 8.2.11 `InListData`, RM-10070).
    pub fn under_collation(&self) -> Filter {
        let mut leaves = self.leaves.clone();
        for (leaf, parsed) in leaves.iter_mut().zip(&self.parsed_lists) {
            if let (Test::In(values), Some(parsed)) = (&mut leaf.test, parsed) {
                if values.iter().any(|v| {
                    matches!(
                        v,
                        Bson::String(_) | Bson::Symbol(_) | Bson::Document(_) | Bson::Array(_)
                    )
                }) {
                    *values = parsed.clone();
                }
            }
        }
        Filter {
            collated: true,
            leaves,
            ..self.clone()
        }
    }

    /// The top-level fields the filter reads, sorted.
    pub fn fields(&self) -> BTreeSet<String> {
        self.leaves.iter().map(|l| l.path[0].clone()).collect()
    }

    /// How many frame ids generating the program takes: two per lambda.
    pub fn frames(&self) -> u32 {
        self.leaves.iter().map(|l| l.taken() + l.used()).sum()
    }

    fn lambdas(&self) -> u32 {
        self.leaves.iter().map(Leaf::taken).sum()
    }

    /// The program, reading each top-level field from `slot_of`; each
    /// `$in`'s list takes the next slot of `slots`, in the program's order.
    /// `root` is the scan's record slot, which a dotted null test reads
    /// (`None` where that shape is unmeasured: the program is not built).
    pub fn program(
        &self,
        root: Option<Slot>,
        slot_of: &dyn Fn(&str) -> Option<Slot>,
        slots: &mut dyn FnMut() -> Slot,
    ) -> Option<Expr> {
        self.built(root, slot_of, slots, false)
    }

    /// The program reading each top-level field from the record in `root`
    /// with `getField`, as the filter over a clustered collection's ranged
    /// scan reads it (RM-820, measured mongod 8.2.11: `getField(s3, "x")`).
    pub fn program_from_record(&self, root: Slot, slots: &mut dyn FnMut() -> Slot) -> Option<Expr> {
        self.built(Some(root), &|_| None, slots, true)
    }

    /// The program over a covered index scan, reading each field from
    /// its key slot as it is, with no `traverseF` (an index key holds no
    /// array): `((mod(convert ( trunc(s2), int64), 2ll) == 1ll) ?: false)`
    /// for `{x: {$mod: [2, 1]}}` over `{x: 1}` (measured 8.2.11,
    /// 2026-11-30). Built for one `$mod` or `$regex` on a top-level field, the
    /// key filters measured; `None` otherwise.
    pub fn key_program(&self, slot_of: &dyn Fn(&str) -> Option<Slot>) -> Option<Expr> {
        let [l] = &self.leaves[..] else {
            return None;
        };
        match (&l.test, &l.path[..], l.negated) {
            (Test::Mod(divisor, remainder), [field], false) => {
                Some(mod_test(Expr::Slot(slot_of(field)?), *divisor, *remainder))
            }
            // The same test of the key's own value (measured 8.2.11,
            // 2026-12-18, RM-10079).
            (Test::Regex(written, compiled), [field], false) => {
                Some(regex_match(Expr::Slot(slot_of(field)?), written, compiled))
            }
            _ => None,
        }
    }

    fn built(
        &self,
        root: Option<Slot>,
        slot_of: &dyn Fn(&str) -> Option<Slot>,
        slots: &mut dyn FnMut() -> Slot,
        from_record: bool,
    ) -> Option<Expr> {
        let mut frame = self.lambdas();
        let mut built = Vec::new();
        let mut collator: Option<Slot> = None;
        for l in &self.leaves {
            let top = if from_record {
                Expr::func(
                    "getField",
                    vec![
                        Expr::Slot(root?),
                        Expr::Const(Some(Bson::String(l.path[0].clone()))),
                    ],
                )
            } else {
                Expr::Slot(slot_of(&l.path[0])?)
            };
            if let Test::Expr(cmp, constant) = &l.test {
                let gen = Gen::new(&|_| None);
                let coll = match constant {
                    Bson::String(_) if self.collated => {
                        Some(*collator.get_or_insert_with(&mut *slots))
                    }
                    _ => None,
                };
                built.push(gen.compare_under(*cmp, Val::slot(top), constant, coll));
                continue;
            }
            if l.test.reads_leaf_whole() {
                let leaf_test = |v: Expr| match &l.test {
                    Test::Type(mask) => type_test(v, *mask),
                    Test::Size(n) => size_test(v, *n),
                    _ => Expr::func("exists", vec![v]),
                };
                // A frame id is taken for it all the same (measured
                // 2026-11-28: beside one `$in`, the `$in`'s lambda is `l3.0`).
                // A dotted path traverses every level but the last, whose
                // field it tests: `traverseF(s, lambda(l) {
                // exists(getField(move(l), "e")) }, false)` for `d.e`.
                let e = match l.path.split_last() {
                    Some((last, above)) if !above.is_empty() => {
                        let shorter = Leaf {
                            path: above.to_vec(),
                            test: Test::Exists,
                            negated: false,
                        };
                        let last = last.clone();
                        let test = |v: Expr| {
                            leaf_test(Expr::func(
                                "getField",
                                vec![v, Expr::Const(Some(Bson::String(last.clone())))],
                            ))
                        };
                        traverse(top, &shorter, &test, 0, &mut frame)
                    }
                    _ => leaf_test(top),
                };
                built.push(if l.negated { Expr::Not(Box::new(e)) } else { e });
                continue;
            }
            if let Test::ElemMatch(tests) = &l.test {
                frame += 1;
                let mine = frame;
                let once = tests.len() == 1;
                let parts = tests
                    .iter()
                    .map(|(op, c)| {
                        Expr::fill_empty(
                            Expr::bin(*op, Expr::local(mine, once), Expr::Const(Some(c.clone()))),
                            Expr::Const(Some(Bson::Boolean(false))),
                        )
                    })
                    .collect();
                let body = joined(parts, Logic::And)?;
                let e = Expr::fill_empty(
                    Expr::bin(
                        BinOp::LogicAnd,
                        Expr::func("isArray", vec![top.clone()]),
                        Expr::func(
                            "traverseF",
                            vec![
                                top,
                                Expr::Lambda {
                                    frame: mine,
                                    body: Box::new(body),
                                },
                                Expr::Const(Some(Bson::Boolean(false))),
                            ],
                        ),
                    ),
                    Expr::Const(Some(Bson::Boolean(false))),
                );
                built.push(if l.negated { Expr::Not(Box::new(e)) } else { e });
                continue;
            }
            if l.dotted_null() {
                let leaf_test: Box<dyn Fn(Expr) -> Expr> = match &l.test {
                    Test::In(values) => {
                        let list = Expr::InList(slots(), values.clone());
                        Box::new(move |v| Expr::func("isMember", vec![fold_null(v), list.clone()]))
                    }
                    _ => Box::new(null_test),
                };
                let t = null_traverse(top, Expr::Slot(root?), &l.path, 0, &mut frame, &*leaf_test);
                built.push(if l.negated { Expr::Not(Box::new(t)) } else { t });
                continue;
            }
            let test: Box<dyn Fn(Expr) -> Expr> = match &l.test {
                Test::In(values) => {
                    let list = Expr::InList(slots(), values.clone());
                    let nullish = values.iter().any(|v| matches!(v, Bson::Null));
                    Box::new(move |v| {
                        let v = if nullish { fold_null(v) } else { v };
                        Expr::func("isMember", vec![v, list.clone()])
                    })
                }
                // `((if (typeMatch(l, 1024) ?: true) then null else
                // move(l) == null) ?: false)`: Nothing and undefined read
                // as null.
                Test::Null => Box::new(|v| {
                    Expr::fill_empty(
                        Expr::bin(BinOp::Eq, fold_null(v), Expr::Const(Some(Bson::Null))),
                        Expr::Const(Some(Bson::Boolean(false))),
                    )
                }),
                Test::Type(mask) => {
                    let mask = *mask;
                    Box::new(move |v| type_test(v, mask))
                }
                Test::Mod(divisor, remainder) => {
                    let (divisor, remainder) = (*divisor, *remainder);
                    Box::new(move |v| mod_test(v, divisor, remainder))
                }
                Test::Regex(written, compiled) => {
                    let (written, compiled) = (written.clone(), compiled.clone());
                    Box::new(move |v| regex_match(v, &written, &compiled))
                }
                Test::Exists | Test::Size(_) | Test::ElemMatch(_) | Test::Expr(..) => {
                    unreachable!("built above")
                }
                Test::Compare(op, value) => {
                    let (op, value) = (*op, value.clone());
                    let coll = match value {
                        Bson::String(_) | Bson::Document(_) | Bson::Array(_) if self.collated => {
                            Some(*collator.get_or_insert_with(&mut *slots))
                        }
                        _ => None,
                    };
                    Box::new(move |v| {
                        let r = Expr::Const(Some(value.clone()));
                        let cmp = match coll {
                            Some(c) => Expr::Collated(op, c, Box::new(v), Box::new(r)),
                            None => Expr::bin(op, v, r),
                        };
                        Expr::fill_empty(cmp, Expr::Const(Some(Bson::Boolean(false))))
                    })
                }
            };
            let t = traverse(top, l, &*test, 0, &mut frame);
            built.push(if l.negated { Expr::Not(Box::new(t)) } else { t });
        }
        assemble(&self.shape, self.logic, &mut built.into_iter())
    }
}

/// `(typeMatch(v, mask) ?: false)`.
fn type_test(v: Expr, mask: u32) -> Expr {
    Expr::fill_empty(
        Expr::TypeMatch(Box::new(v), mask),
        Expr::Const(Some(Bson::Boolean(false))),
    )
}

/// `((getArraySize(v) == n) ?: false)`.
fn size_test(v: Expr, n: i32) -> Expr {
    Expr::fill_empty(
        Expr::bin(
            BinOp::Eq,
            Expr::func("getArraySize", vec![v]),
            Expr::Const(Some(Bson::Int32(n))),
        ),
        Expr::Const(Some(Bson::Boolean(false))),
    )
}

/// `((mod(convert ( trunc(v), int64), dll) == rll) ?: false)`.
fn mod_test(v: Expr, divisor: i64, remainder: i64) -> Expr {
    let whole = Expr::ConvertInt64(Box::new(Expr::func("trunc", vec![v])));
    Expr::fill_empty(
        Expr::bin(
            BinOp::Eq,
            Expr::func("mod", vec![whole, Expr::Int64(divisor)]),
            Expr::Int64(remainder),
        ),
        Expr::Const(Some(Bson::Boolean(false))),
    )
}

/// `(((l == /p/o) ?: false) || (regexMatch(PcreRegex(/p/f), l) ?: false))`:
/// the lambda's local is read twice, so it is not moved.
fn regex_match(v: Expr, written: &bson::Regex, compiled: &PcreRegex) -> Expr {
    // A traversal's lambda reads its local, a key filter its key's slot.
    let read = || match &v {
        Expr::Local { frame, .. } => Expr::local(*frame, false),
        other => other.clone(),
    };
    let no = || Expr::Const(Some(Bson::Boolean(false)));
    let same = Expr::Const(Some(Bson::RegularExpression(written.clone())));
    let found = Expr::func("regexMatch", vec![Expr::Pcre(compiled.clone()), read()]);
    Expr::bin(
        BinOp::LogicOr,
        Expr::fill_empty(Expr::bin(BinOp::Eq, read(), same), no()),
        Expr::fill_empty(found, no()),
    )
}

/// `Test::Null`'s comparison of a lambda's local:
/// `((if (typeMatch(l, 1024) ?: true) then null else move(l) == null) ?: false)`.
fn null_test(v: Expr) -> Expr {
    Expr::fill_empty(
        Expr::bin(BinOp::Eq, fold_null(v), Expr::Const(Some(Bson::Null))),
        Expr::Const(Some(Bson::Boolean(false))),
    )
}

/// `(f(e) ?: false)`.
fn guard(f: &'static str, e: Expr) -> Expr {
    Expr::fill_empty(
        Expr::func(f, vec![e]),
        Expr::Const(Some(Bson::Boolean(false))),
    )
}

/// The null test of a dotted path, as mongod 8.2.11 prints it (measured
/// 2026-11-28 on `d.e` and `d.e.f`): level `depth`'s value `input` is
/// traversed only when it is an object or an array, and otherwise the path
/// is missing, which matches null unless its `parent` is an array:
///
/// `if (typeMatch(x, 24) ?: false) then traverseF(x, lambda(l) { if
/// (isObject(l) ?: false) then <next> else false }, false) else
/// !((isArray(parent) ?: false))`
///
/// where `<next>` is `traverseF(getField(move(l), "<leaf>"), lambda(m) {
/// <leaf test of m> }, false)` before the last component, and otherwise
/// the same shape again over `let [k = getField(l, "<next>")]`, with `l`
/// the parent. At the top `x` is the field's slot and the parent the record.
/// The leaf test is `null_test`, or for an `$in` holding null
/// `isMember(<fold_null(m)>, <list>)` (measured 2026-11-28).
fn null_traverse(
    input: Expr,
    parent: Expr,
    path: &[String],
    depth: usize,
    frame: &mut u32,
    leaf_test: &dyn Fn(Expr) -> Expr,
) -> Expr {
    *frame += 1;
    let mine = *frame;
    let next = &path[depth + 1];
    let inner = if depth + 2 == path.len() {
        *frame += 1;
        let leaf = *frame;
        Expr::func(
            "traverseF",
            vec![
                Expr::func(
                    "getField",
                    vec![
                        Expr::local(mine, true),
                        Expr::Const(Some(Bson::String(next.clone()))),
                    ],
                ),
                Expr::Lambda {
                    frame: leaf,
                    body: Box::new(leaf_test(Expr::local(leaf, true))),
                },
                Expr::Const(Some(Bson::Boolean(false))),
            ],
        )
    } else {
        *frame += 1;
        let bound = *frame;
        let body = null_traverse(
            Expr::local(bound, true),
            Expr::local(mine, true),
            path,
            depth + 1,
            frame,
            leaf_test,
        );
        Expr::let_(
            bound,
            Expr::func(
                "getField",
                vec![
                    Expr::local(mine, false),
                    Expr::Const(Some(Bson::String(next.clone()))),
                ],
            ),
            body,
        )
    };
    let lambda_body = Expr::if_(
        guard("isObject", Expr::local(mine, false)),
        inner,
        Expr::Const(Some(Bson::Boolean(false))),
    );
    let test_input = match &input {
        Expr::Local { frame, .. } => Expr::local(*frame, false),
        other => other.clone(),
    };
    Expr::if_(
        Expr::fill_empty(
            Expr::TypeMatch(Box::new(test_input), 24),
            Expr::Const(Some(Bson::Boolean(false))),
        ),
        Expr::func(
            "traverseF",
            vec![
                input,
                Expr::Lambda {
                    frame: mine,
                    body: Box::new(lambda_body),
                },
                Expr::Const(Some(Bson::Boolean(false))),
            ],
        ),
        Expr::Not(Box::new(guard("isArray", parent))),
    )
}

/// `if (typeMatch(l, 1024) ?: true) then null else move(l)`: the lambda's
/// value with Nothing and undefined read as null.
fn fold_null(v: Expr) -> Expr {
    let Expr::Local { frame, .. } = v else {
        unreachable!("a traversal's lambda reads its local")
    };
    let read = Expr::Local {
        frame,
        moved: false,
    };
    let nullish = Expr::fill_empty(
        Expr::TypeMatch(Box::new(read), UNDEFINED_MASK),
        Expr::Const(Some(Bson::Boolean(true))),
    );
    Expr::If(
        Box::new(nullish),
        Box::new(Expr::Const(Some(Bson::Null))),
        Box::new(v),
    )
}

/// `traverseF` over `input`, the field `leaf.path[depth]` of the level
/// above; frames are taken outermost first.
fn traverse(
    input: Expr,
    leaf: &Leaf,
    test: &dyn Fn(Expr) -> Expr,
    depth: usize,
    frame: &mut u32,
) -> Expr {
    *frame += 1;
    let mine = *frame;
    let local = Expr::Local {
        frame: mine,
        moved: true,
    };
    let body = if depth + 1 == leaf.path.len() {
        test(local)
    } else {
        let field = Expr::func(
            "getField",
            vec![
                local,
                Expr::Const(Some(Bson::String(leaf.path[depth + 1].clone()))),
            ],
        );
        traverse(field, leaf, test, depth + 1, frame)
    };
    Expr::func(
        "traverseF",
        vec![
            input,
            Expr::Lambda {
                frame: mine,
                body: Box::new(body),
            },
            Expr::Const(Some(Bson::Boolean(
                depth + 1 == leaf.path.len() && leaf.whole_array(),
            ))),
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::Filter;
    use crate::explain::sbe::print::expression;
    use bson::doc;

    fn text(parsed: bson::Document, slots: &[(&str, u32)]) -> String {
        let f = Filter::parse(&parsed).unwrap();
        let slot = |n: &str| slots.iter().find(|(k, _)| *k == n).map(|(_, s)| *s);
        expression(&f.program(Some(1), &slot, &mut || 9).unwrap())
    }

    /// The filters mongod 8.2.11 prints, measured 2026-11-08.
    #[test]
    fn filters_print_as_mongod_prints_them() {
        assert_eq!(
            text(doc! { "a": { "$gt": 1 } }, &[("a", 3)]),
            "traverseF(s3, lambda(l2.0) { ((move(l2.0) > 1) ?: false) }, false)"
        );
        assert_eq!(
            text(
                doc! { "$and": [{ "b": { "$lt": 2 } }, { "a": { "$gt": 1 } }, { "s": { "$gt": "0" } }] },
                &[("a", 3), ("b", 4), ("s", 5)]
            ),
            "(traverseF(s4, lambda(l4.0) { ((move(l4.0) < 2) ?: false) }, false) && \
             (traverseF(s3, lambda(l5.0) { ((move(l5.0) > 1) ?: false) }, false) && \
             traverseF(s5, lambda(l6.0) { ((move(l6.0) > \"0\") ?: false) }, false)))"
        );
        assert_eq!(
            text(doc! { "d.e": { "$gt": 1 } }, &[("d", 3)]),
            "traverseF(s3, lambda(l3.0) { traverseF(getField(move(l3.0), \"e\"), \
             lambda(l4.0) { ((move(l4.0) > 1) ?: false) }, false) }, false)"
        );
        assert_eq!(
            text(doc! { "a": { "$gt": 1.5 } }, &[("a", 3)]),
            "traverseF(s3, lambda(l2.0) { ((move(l2.0) > 1.5L) ?: false) }, false)"
        );
        assert_eq!(
            text(doc! { "t": { "$eq": true } }, &[("t", 3)]),
            "traverseF(s3, lambda(l2.0) { ((move(l2.0) == true) ?: false) }, false)"
        );
        // RM-071, measured 2026-11-14.
        assert_eq!(
            text(doc! { "a": { "$not": { "$eq": 2 } } }, &[("a", 3)]),
            "!(traverseF(s3, lambda(l2.0) { ((move(l2.0) == 2) ?: false) }, false))"
        );
        assert_eq!(
            text(doc! { "a": { "$not": { "$eq": null } } }, &[("a", 3)]),
            "!(traverseF(s3, lambda(l2.0) { ((\n    if (typeMatch(l2.0, 1024) ?: true) \n    \
             then null \n    else move(l2.0) \n== null) ?: false) }, false))"
        );
        assert_eq!(
            text(doc! { "a": { "$eq": null } }, &[("a", 3)]),
            "traverseF(s3, lambda(l2.0) { ((\n    if (typeMatch(l2.0, 1024) ?: true) \n    \
             then null \n    else move(l2.0) \n== null) ?: false) }, false)"
        );
    }

    /// The value form of `$elemMatch`, measured against mongod 8.2.11 on
    /// 2026-12-07 (RM-071).
    #[test]
    fn elem_match_value_form_is_built() {
        assert_eq!(
            text(doc! { "r": { "$elemMatch": { "$gt": 3 } } }, &[("r", 3)]),
            "((isArray(s3) && traverseF(s3, lambda(l3.0) { ((move(l3.0) > 3) ?: false) }, \
             false)) ?: false)"
        );
        assert_eq!(
            text(
                doc! { "r": { "$elemMatch": { "$lt": 6, "$gt": 3 } } },
                &[("r", 3)]
            ),
            "((isArray(s3) && traverseF(s3, lambda(l3.0) { (((l3.0 < 6) ?: false) && \
             ((l3.0 > 3) ?: false)) }, false)) ?: false)"
        );
        assert_eq!(
            text(
                doc! { "$and": [{ "r": { "$elemMatch": { "$gt": 3 } } }, { "a": { "$eq": 1 } }] },
                &[("a", 3), ("r", 4)]
            ),
            "(((isArray(s4) && traverseF(s4, lambda(l4.0) { ((move(l4.0) > 3) ?: false) }, \
             false)) ?: false) && traverseF(s3, lambda(l5.0) { ((move(l5.0) == 1) ?: false) }, \
             false))"
        );
        assert_eq!(
            text(
                doc! { "r": { "$not": { "$elemMatch": { "$gt": 3 } } } },
                &[("r", 3)]
            ),
            "!(((isArray(s3) && traverseF(s3, lambda(l3.0) { ((move(l3.0) > 3) ?: false) }, \
             false)) ?: false))"
        );
        assert!(Filter::parse(&doc! { "r.q": { "$elemMatch": { "$gt": 3 } } }).is_none());
    }

    /// An `$in` holding null folds the value as `$eq: null` does; measured
    /// against mongod 8.2.11 on 2026-11-27 (RM-071). A dotted one guards
    /// each level as a dotted null test does (measured 2026-11-28).
    #[test]
    fn an_in_holding_null_folds_the_value() {
        let f = doc! { "a": { "$in": [null, 1] } };
        let built = Filter::parse_find(&f, &f, None).unwrap();
        let slot = |n: &str| (n == "a").then_some(3);
        assert_eq!(
            expression(&built.program(Some(1), &slot, &mut || 4).unwrap()),
            "traverseF(s3, lambda(l2.0) { isMember(\n    if (typeMatch(l2.0, 1024) ?: true) \n    \
             then null \n    else move(l2.0) \n, s4) }, false)"
        );
        let flat = |s: &str| s.split_whitespace().collect::<String>();
        let dotted = doc! { "d.e": { "$in": [null, 1] } };
        let built = Filter::parse_find(&dotted, &dotted, None).unwrap();
        let slot = |n: &str| (n == "d").then_some(3);
        assert_eq!(
            flat(&expression(
                &built.program(Some(1), &slot, &mut || 4).unwrap()
            )),
            flat(
                "if (typeMatch(s3, 24) ?: false) then traverseF(s3, lambda(l4.0) { \
                 if (isObject(l4.0) ?: false) then traverseF(getField(move(l4.0), \"e\"), \
                 lambda(l5.0) { isMember(if (typeMatch(l5.0, 1024) ?: true) then null \
                 else move(l5.0), s4) }, false) else false }, false) \
                 else !((isArray(s1) ?: false))"
            )
        );
    }

    /// `$exists` on a one-field path reads the field's slot with no
    /// traversal, and still takes a frame id; measured against mongod
    /// 8.2.11 on 2026-11-28 (RM-071). A dotted one is not built.
    #[test]
    fn exists_reads_the_slot() {
        assert_eq!(
            text(doc! { "c": { "$exists": true } }, &[("c", 3)]),
            "exists(s3)"
        );
        assert_eq!(
            text(doc! { "c": { "$not": { "$exists": true } } }, &[("c", 3)]),
            "!(exists(s3))"
        );
        assert_eq!(
            text(
                doc! { "$and": [{ "a": { "$gt": 2 } }, { "c": { "$not": { "$exists": true } } }] },
                &[("a", 3), ("c", 4)]
            ),
            "(traverseF(s3, lambda(l3.0) { ((move(l3.0) > 2) ?: false) }, false) && !(exists(s4)))"
        );
    }

    /// A dotted `$exists` traverses every level but the last and tests
    /// that field; measured against mongod 8.2.11 on 2026-11-28 (RM-071).
    #[test]
    fn a_dotted_exists_traverses_the_levels_above() {
        assert_eq!(
            text(doc! { "d.e": { "$exists": true } }, &[("d", 3)]),
            "traverseF(s3, lambda(l3.0) { exists(getField(move(l3.0), \"e\")) }, false)"
        );
        assert_eq!(
            text(
                doc! { "d.e.f": { "$not": { "$exists": true } } },
                &[("d", 3)]
            ),
            "!(traverseF(s3, lambda(l4.0) { traverseF(getField(move(l4.0), \"e\"), \
             lambda(l5.0) { exists(getField(move(l5.0), \"f\")) }, false) }, false))"
        );
        assert_eq!(
            text(
                doc! { "$and": [{ "a": { "$gt": 1 } }, { "d.e": { "$exists": true } }] },
                &[("a", 3), ("d", 4)]
            ),
            "(traverseF(s3, lambda(l4.0) { ((move(l4.0) > 1) ?: false) }, false) && \
             traverseF(s4, lambda(l5.0) { exists(getField(move(l5.0), \"e\")) }, false))"
        );
    }

    /// A null test on a dotted path traverses only objects and arrays,
    /// and a missing level matches unless its parent is an array; measured
    /// against mongod 8.2.11 on 2026-11-28 (RM-071), whose plans print
    /// these (whitespace aside).
    #[test]
    fn a_dotted_null_test_guards_each_level() {
        let flat = |s: &str| s.split_whitespace().collect::<String>();
        assert_eq!(
            flat(&text(doc! { "d.e": { "$eq": null } }, &[("d", 3)])),
            flat(
                "if (typeMatch(s3, 24) ?: false) then traverseF(s3, lambda(l4.0) { \
                 if (isObject(l4.0) ?: false) then traverseF(getField(move(l4.0), \"e\"), \
                 lambda(l5.0) { ((if (typeMatch(l5.0, 1024) ?: true) then null else move(l5.0) \
                 == null) ?: false) }, false) else false }, false) else !((isArray(s1) ?: false))"
            )
        );
        assert_eq!(
            flat(&text(doc! { "d.e.f": { "$eq": null } }, &[("d", 3)])),
            flat(
                "if (typeMatch(s3, 24) ?: false) then traverseF(s3, lambda(l6.0) { \
                 if (isObject(l6.0) ?: false) then let [l7.0 = getField(l6.0, \"e\")] in \
                 if (typeMatch(l7.0, 24) ?: false) then traverseF(move(l7.0), lambda(l8.0) { \
                 if (isObject(l8.0) ?: false) then traverseF(getField(move(l8.0), \"f\"), \
                 lambda(l9.0) { ((if (typeMatch(l9.0, 1024) ?: true) then null else move(l9.0) \
                 == null) ?: false) }, false) else false }, false) \
                 else !((isArray(move(l6.0)) ?: false)) else false }, false) \
                 else !((isArray(s1) ?: false))"
            )
        );
        let and = flat(&text(
            doc! { "$and": [{ "d.e": { "$eq": null } }, { "a": { "$gt": 1 } }] },
            &[("a", 3), ("d", 4)],
        ));
        assert!(
            and.contains("lambda(l5.0)") && and.contains("lambda(l7.0){((move(l7.0)>1)"),
            "{and}"
        );
    }

    /// A `$nin` is the `$in`'s program negated; measured against mongod
    /// 8.2.11 on 2026-11-28 (RM-071).
    #[test]
    fn a_nin_negates_the_in() {
        let parsed = doc! { "a": { "$not": { "$in": [1, 2] } } };
        let raw = doc! { "a": { "$nin": [1, 2] } };
        let built = Filter::parse_find(&parsed, &raw, None).unwrap();
        let slot = |n: &str| (n == "a").then_some(3);
        assert_eq!(
            expression(&built.program(Some(1), &slot, &mut || 4).unwrap()),
            "!(traverseF(s3, lambda(l2.0) { isMember(move(l2.0), s4) }, false))"
        );
        let parsed = doc! { "a.x": { "$not": { "$in": [null, 1] } } };
        let raw = doc! { "a.x": { "$nin": [null, 1] } };
        assert!(Filter::parse_find(&parsed, &raw, None).is_none());
    }

    /// A `$type` tests its types' mask, its last field read whole when an
    /// array is one of them, as a `$size`'s is; measured against mongod
    /// 8.2.11 on 2026-11-30 (RM-071).
    #[test]
    fn type_and_size_are_built() {
        assert_eq!(
            text(doc! { "a": { "$type": ["number", 16] } }, &[("a", 3)]),
            "traverseF(s3, lambda(l2.0) { (typeMatch(move(l2.0), 851970) ?: false) }, false)"
        );
        assert_eq!(
            text(doc! { "a": { "$type": [-1, 4, 127] } }, &[("a", 3)]),
            "(typeMatch(s3, -2147483631) ?: false)"
        );
        assert_eq!(
            text(doc! { "d.e": { "$type": [4] } }, &[("d", 3)]),
            "traverseF(s3, lambda(l3.0) { (typeMatch(getField(move(l3.0), \"e\"), 16) ?: false) }, \
             false)"
        );
        assert_eq!(
            text(doc! { "a": { "$not": { "$size": 1 } } }, &[("a", 3)]),
            "!(((getArraySize(s3) == 1) ?: false))"
        );
        assert_eq!(
            text(
                doc! { "$and": [{ "a": { "$size": 1 } }, { "a": { "$type": [16] } }] },
                &[("a", 3)]
            ),
            "(((getArraySize(s3) == 1) ?: false) && traverseF(s3, lambda(l3.0) { \
             (typeMatch(move(l3.0), 65536) ?: false) }, false))"
        );
    }

    /// A `$mod` takes the remainder of the value truncated to an int64;
    /// measured against mongod 8.2.11 on 2026-11-30 (RM-071).
    #[test]
    fn mod_is_built() {
        assert_eq!(
            text(doc! { "a": { "$mod": [-2_i64, 1_i64] } }, &[("a", 3)]),
            "traverseF(s3, lambda(l2.0) { ((mod(convert ( trunc(move(l2.0)), int64), -2ll) == \
             1ll) ?: false) }, false)"
        );
        assert_eq!(
            text(
                doc! { "d.e": { "$not": { "$mod": [2_i64, 1_i64] } } },
                &[("d", 3)]
            ),
            "!(traverseF(s3, lambda(l3.0) { traverseF(getField(move(l3.0), \"e\"), lambda(l4.0) \
             { ((mod(convert ( trunc(move(l4.0)), int64), 2ll) == 1ll) ?: false) }, false) }, \
             false))"
        );
    }

    /// Over a covered index scan a `$mod` reads the key's slot with no
    /// traversal; measured against mongod 8.2.11 on 2026-11-30 (RM-543).
    #[test]
    fn a_key_mod_reads_the_slot() {
        let f = Filter::parse(&doc! { "x": { "$mod": [2_i64, 1_i64] } }).unwrap();
        let e = f.key_program(&|n| (n == "x").then_some(2)).unwrap();
        assert_eq!(
            expression(&e),
            "((mod(convert ( trunc(s2), int64), 2ll) == 1ll) ?: false)"
        );
        // Any other key filter, or one on a field the key lacks, is not built.
        let f = Filter::parse(&doc! { "x": { "$gt": 1 } }).unwrap();
        assert!(f.key_program(&|_| Some(2)).is_none());
        let f = Filter::parse(&doc! { "x": { "$mod": [2_i64, 1_i64] } }).unwrap();
        assert!(f.key_program(&|_| None).is_none());
    }

    /// A `$regex` is an equality with the regex or a `regexMatch`; measured
    /// against mongod 8.2.11 on 2026-11-30 (RM-071).
    #[test]
    fn regex_is_built() {
        assert_eq!(
            text(
                doc! { "s": { "$regex": "ab", "$options": "xiiu" } },
                &[("s", 3)]
            ),
            "traverseF(s3, lambda(l2.0) { (((l2.0 == /ab/xiiu) ?: false) || \
             (regexMatch(PcreRegex(/ab/ix), l2.0) ?: false)) }, false)"
        );
        assert_eq!(
            text(doc! { "d.s": { "$not": { "$regex": "ab" } } }, &[("d", 3)]),
            "!(traverseF(s3, lambda(l3.0) { traverseF(getField(move(l3.0), \"s\"), lambda(l4.0) \
             { (((l4.0 == /ab/) ?: false) || (regexMatch(PcreRegex(/ab/), l4.0) ?: false)) }, \
             false) }, false))"
        );
        // Cut in the middle of a character: not text.
        let split = format!("b{}", "\u{e9}".repeat(100));
        assert!(Filter::parse(&doc! { "s": { "$regex": &split } }).is_none());
        assert!(Filter::parse(&doc! { "s": { "$eq": &split } }).is_none());
    }

    /// What is not built here is left to the classic explain.
    #[test]
    fn other_filters_are_not_built() {
        for parsed in [
            doc! {},
            doc! { "a": { "$in": [1, 2] } },
            doc! { "$nor": [{ "a": { "$eq": 1 } }, { "a.0": { "$gt": 1 } }] },
            doc! { "a.0": { "$gt": 1 } },
            doc! { "a": { "$gt": f64::NAN } },
        ] {
            assert!(Filter::parse(&parsed).is_none(), "{parsed}");
        }
    }

    /// A top-level `$or` of leaves is right-nested `||`s, its lambdas
    /// numbered as an `$and`'s (measured mongod 8.2.11, 2026-11-29).
    #[test]
    fn a_top_level_or_is_built() {
        let f = Filter::parse(&doc! { "$or": [{ "a": { "$eq": 2 } }, { "b": { "$eq": 1 } }] });
        let f = f.expect("built");
        assert_eq!(f.logic, super::Logic::Or);
        assert_eq!(f.frames(), 4);
    }

    /// An `exists` leaf takes a frame id per component and numbers one
    /// fewer (measured mongod 8.2.11, RM-827).
    #[test]
    fn an_exists_leaf_numbers_no_frame_for_its_last_component() {
        for (path, frames) in [("q", 1), ("q.x", 3), ("q.x.y", 5)] {
            let f = Filter::parse(&doc! { path: { "$exists": true } }).expect("built");
            assert_eq!(f.frames(), frames, "{path}");
        }
    }

    /// An `$expr` comparison of a field to a constant is the aggregation
    /// expression's three-way comparison, with no traversal and no frame
    /// of its own beside the filter's one; its `$_internalExpr*` twin only
    /// bounds an index (measured mongod 8.2.11, 2026-12-18, RM-10072).
    #[test]
    fn an_expr_comparison_is_built_without_its_twin() {
        let parsed = doc! { "$and": [
            { "$expr": { "$gt": ["$a", { "$const": 1 }] } },
            { "a": { "$_internalExprGt": 1 } },
        ] };
        let f = Filter::parse(&parsed).expect("built");
        assert_eq!(f.frames(), 1);
        let slot = |n: &str| (n == "a").then_some(3);
        assert_eq!(
            expression(&f.program(Some(1), &slot, &mut || 4).unwrap()),
            "(((s3 <=> 1) > 0) ?: ((exists(s3) && typeMatch(s3, -65)) > true))"
        );
        // Another clause beside it, or a twin on its own, is not built.
        assert!(Filter::parse(&doc! { "$and": [
            { "$expr": { "$eq": ["$a", 1] } },
            { "b": 1 },
        ] })
        .is_none());
        assert!(Filter::parse(&doc! { "$expr": { "$eq": ["$a", null] } }).is_none());
    }

    /// An `$or` of one field's equalities, merged into an `$in` in the
    /// `parsedQuery`, gives the list as the command's `$or` ordered it.
    #[test]
    fn an_or_merged_into_an_in_is_built() {
        let parsed = doc! { "a": { "$in": [1, 3] } };
        let raw = doc! { "$or": [{ "a": 3 }, { "a": { "$eq": 1 } }] };
        assert!(Filter::parse_find(&parsed, &raw, None).is_some());
        let raw = doc! { "$or": [{ "a": 3 }, { "b": 1 }] };
        assert!(Filter::parse_find(&parsed, &raw, None).is_none());
    }

    /// An `$in` in a top-level `$or` reads its values from the command's
    /// `$or` (measured mongod 8.2.11, 2026-11-29).
    #[test]
    fn an_or_holding_an_in_is_built() {
        let parsed = doc! { "$or": [{ "a": { "$in": [1, 2] } }, { "b": { "$eq": 1 } }] };
        let raw = doc! { "$or": [{ "a": { "$in": [2, 1] } }, { "b": 1 }] };
        let f = Filter::parse_find(&parsed, &raw, None).expect("built");
        assert_eq!(f.logic, super::Logic::Or);
    }

    /// An `$or` holding an `$and`, and an `$and` holding an `$or`, print
    /// as nested groups, the lambdas numbered over the whole tree
    /// (measured mongod 8.2.11, 2026-11-29).
    #[test]
    fn nested_and_or_are_built() {
        let parsed = doc! { "$or": [
            { "$and": [
                { "$or": [{ "a": { "$eq": 3 } }, { "d.e": { "$eq": 4 } }] },
                { "s": { "$eq": "x" } },
            ] },
            { "a": { "$eq": 1 } },
        ] };
        let f = Filter::parse(&parsed).expect("built");
        assert_eq!(f.logic, super::Logic::Or);
        assert_eq!(f.lambdas(), 5);
        let mut n = 10;
        let slot = |p: &str| {
            Some(match p {
                "a" => 3,
                "d" => 4,
                _ => 5,
            })
        };
        let e = f
            .program(None, &slot, &mut || {
                n += 1;
                n
            })
            .expect("program");
        let printed = super::super::print::expression(&e);
        assert!(
            printed.starts_with("(((traverseF(s3, lambda(l6.0)"),
            "{printed}"
        );
        assert!(
            printed.contains(")) && traverseF(s5, lambda(l9.0)"),
            "{printed}"
        );
        assert!(
            printed.contains(") || traverseF(s3, lambda(l10.0)"),
            "{printed}"
        );
    }

    /// A `$nor` negates its children's `||`s, and a `$not` its comparison
    /// (measured mongod 8.2.11, 2026-11-30).
    #[test]
    fn nor_and_not_are_built() {
        let slots = [("a", 3), ("b", 4), ("s", 5)];
        assert_eq!(
            text(doc! { "a": { "$not": { "$gt": 2 } } }, &slots),
            "!(traverseF(s3, lambda(l2.0) { ((move(l2.0) > 2) ?: false) }, false))"
        );
        assert_eq!(
            text(
                doc! { "$nor": [{ "$and": [{ "a": { "$lt": 9 } }, { "a": { "$gt": 2 } }] }] },
                &slots
            ),
            "!((traverseF(s3, lambda(l3.0) { ((move(l3.0) < 9) ?: false) }, false) && \
             traverseF(s3, lambda(l4.0) { ((move(l4.0) > 2) ?: false) }, false)))"
        );
        assert_eq!(
            text(
                doc! { "$or": [
                    { "a": { "$eq": 3 } },
                    { "$nor": [{ "b": { "$eq": 1 } }, { "s": { "$eq": "2" } }] },
                ] },
                &slots
            ),
            "(traverseF(s3, lambda(l4.0) { ((move(l4.0) == 3) ?: false) }, false) || \
             !((traverseF(s4, lambda(l5.0) { ((move(l5.0) == 1) ?: false) }, false) || \
             traverseF(s5, lambda(l6.0) { ((move(l6.0) == \"2\") ?: false) }, false))))"
        );
    }

    /// Two lists on one path are told apart by their values, whichever
    /// operator a `$nor` has turned them into.
    #[test]
    fn an_in_list_is_found_by_its_values() {
        let raw = doc! {
            "a": { "$nin": [2, 1] },
            "$nor": [{ "a": { "$in": [4, 3] } }, { "b": { "$eq": 1 } }],
        };
        let found = |v: &[i32]| {
            let v: Vec<bson::Bson> = v.iter().map(|i| (*i).into()).collect();
            super::raw_in(&raw, "a", &v)
        };
        assert_eq!(found(&[1, 2]), Some(vec![2.into(), 1.into()]));
        assert_eq!(found(&[3, 4]), Some(vec![4.into(), 3.into()]));
        assert_eq!(found(&[1, 3]), None);
    }
}
