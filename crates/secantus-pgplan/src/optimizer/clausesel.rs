//! `clausesel.c`'s inputs: a WHERE as the conjunction of clauses the
//! planner estimates one by one, with each `OR` as `canonicalize_qual`
//! leaves it.
//!
//! Moved here from `secantus-pg` (planner port slice 1) so the old planner
//! and this one read a WHERE through the same code. The WHERE is still read
//! from its lowered filter; a pattern match's pattern, which lowering does
//! not keep, comes through a [`PatternOf`].

use bson::{Bson, Document};

use crate::colstats::{self, Op};
use crate::costsize::Qual;
use crate::Coercion;

/// The datum behind `field op key`, where the key trims it: a `char(n)`
/// range bound as it was written (the old planner's
/// `scan_estimate::explain_bpchar_bound`).
pub type WrittenBound<'a> = dyn Fn(&str, Op, &[u8]) -> Option<Vec<u8>> + 'a;

/// The LIKE / ILIKE or regex pattern behind a lowered `$regex` clause:
/// `(field, regex, insensitive, negated)` to `(pattern, insensitive,
/// is_regex)`, or `None` where none lowers to it.
pub type PatternOf<'a> = dyn Fn(&str, &str, bool, bool) -> Option<(String, bool, bool)> + 'a;

/// One clause of a lowered WHERE over a measured table (`where_clauses`).
#[derive(Debug, Clone, PartialEq)]
pub enum WhereClause {
    /// A column compared with a constant.
    Cmp(String, crate::colstats::Op, Bson),
    /// `col IN (...)` of these constants (NULLs already dropped).
    In(String, Vec<Bson>),
    /// `col IS NULL` (`true`) or `col IS NOT NULL`.
    Null(String, bool),
    /// `col NOT IN (...)` of these constants.
    NotIn(String, Vec<Bson>),
    /// `col LIKE pattern` (`ILIKE` when the first flag is set; `NOT` when
    /// the second is; a regex match, `~` and its kin, when the third is),
    /// its pattern read from the EXPLAIN's own
    /// (a [`PatternOf`]: the old planner's `scan_estimate::explain_pattern`).
    Pattern(String, String, bool, bool, bool),
    /// An `OR` of conjunctions.
    Or(Vec<Vec<WhereClause>>),
    /// A column compared with an InitPlan's output, a value unknown at
    /// plan time (RP-440), and which operand is coerced.
    Param(String, crate::colstats::Op, crate::Coercion),
    /// `col op ANY (array)` (`true`) or `op ALL`, a ScalarArrayOpExpr, of
    /// any operator but `= ANY` and `<> ALL` (an `In` and a `NotIn`): its
    /// non-NULL elements, and the array's length, NULLs counted
    /// (`estimate_array_length`).
    ScalarArray(String, crate::colstats::Op, bool, Vec<Bson>, usize),
    /// A boolean column alone (`col`, `true`) or under NOT, as
    /// `simplify_boolean_equality` leaves `col = true` / `col = false` and
    /// their `<>`: estimated by `boolvarsel`, and costing no operator (a
    /// `Var` and a `BoolExpr` are free to `cost_qual_eval`). Made from a
    /// boolean column's equality by [`bool_vars`].
    BoolVar(String, bool),
    /// `col IS [NOT] TRUE | FALSE | UNKNOWN` over a boolean column, a
    /// `BooleanTest` (`booltestsel`), costing no operator.
    BoolTest(String, crate::colstats::BoolTest),
    /// `col IS DISTINCT FROM <constant>`, a DistinctExpr, or with the flag
    /// its NOT (IS NOT DISTINCT FROM): `clause_selectivity` takes the
    /// complement of the `=` it holds (and the NOT the complement of
    /// that), at one operator; no index takes it.
    Distinct(String, Bson, bool),
    /// `(col, ...) op (constant, ...)`, a RowCompareExpr of this many
    /// columns, or with the flag its NOT: `rowcomparesel` is its first
    /// pair's operator alone (never paired into a range), the NOT that
    /// selectivity's complement; one operator a column; no index qual
    /// (`match_rowcompare_to_indexcol` is not modelled: the planner
    /// declines a column an index holds).
    RowCompare(String, crate::colstats::Op, Bson, usize, bool),
    /// A column compared with a constant of a type PostgreSQL casts the
    /// column to (`(a)::numeric = 5.0`: [`crate::Coercion::Column`]), the
    /// type named: a comparison of an expression, which no statistics and
    /// no plain index are of, costing the cast and the operator. Made from
    /// a comparison by [`coerced_columns`].
    Coerced(String, crate::colstats::Op, String),
    /// `col IN (...)` (`true`) or `col NOT IN (...)` of this many
    /// constants whose common type PostgreSQL casts the column to
    /// (`transformAExprIn`, `select_common_type`: `a in (3.0, 3.5)` over
    /// an integer `a` is `(a)::numeric = ANY ('{3.0,3.5}'::numeric[])`),
    /// the type named: a ScalarArrayOpExpr over an expression with no
    /// statistics, costing the cast and half an operator an element. Made
    /// from an IN list by [`coerced_columns`] (RP-1937).
    CoercedIn(String, usize, bool, String),
    /// `col op constant` of a `jsonb` column and an operator whose
    /// restriction estimator is `matchingsel` (`@>`, `<@`, `?`, `?|`,
    /// `?&`, `@?`, `@@`), the operator named: the operator run over the
    /// column's most common values and histogram
    /// (`generic_restriction_selectivity`), costing the operator. Made from
    /// a document the planner marked (`crate::MATCHING_MARK`) to be
    /// estimated only; no index takes it here.
    Matching(String, String, Bson),
    /// A clause of a column under a collation other than the column's own
    /// (`crate::COLLATE_MARK`, RP-1971), with the flag where the COLLATE
    /// is on the column, a RelabelType: an expression of its own, paired
    /// in a range only with a clause of the same collation. Its statistics
    /// were gathered under the column's collation, so
    /// `ineq_histogram_selectivity` counts the bounds the operator holds
    /// for; no index of the column's collation takes it
    /// (`IndexCollMatchesExprColl`); it costs the clause's operators.
    Collated(Box<WhereClause>, String, bool),
}

/// The conjunction with each comparison of a boolean column with `true`
/// or `false` as the bare column or its NOT that `simplify_boolean_equality`
/// makes of it: `col = true`, `col <> false` are `col`; `col = false`, `col
/// <> true` are `NOT col`. `is_bool` says which fields are boolean columns.
pub fn bool_vars(clauses: Vec<WhereClause>, is_bool: &dyn Fn(&str) -> bool) -> Vec<WhereClause> {
    use crate::colstats::Op;
    clauses
        .into_iter()
        .map(|c| match c {
            WhereClause::Cmp(f, op @ (Op::Eq | Op::Ne), Bson::Boolean(b)) if is_bool(&f) => {
                WhereClause::BoolVar(f, b == (op == Op::Ne))
            }
            WhereClause::Or(arms) => {
                WhereClause::Or(arms.into_iter().map(|a| bool_vars(a, is_bool)).collect())
            }
            c => c,
        })
        .collect()
}

/// The conjunction with each comparison whose column is cast to its
/// constant's type a [`WhereClause::Coerced`]: `oper_select_candidate`
/// resolves `int4 = numeric` to `numeric_eq`, so the parser wraps the
/// column's Var in its cast (`(a)::numeric = 5.0`), and `examine_variable`
/// finds no statistics for that expression. The constant's type is its
/// lowered value's (a decimal literal a `Decimal128`, a float8 a
/// `Double`); `type_of` gives a column's.
pub fn coerced_columns(
    clauses: Vec<WhereClause>,
    type_of: &dyn Fn(&str) -> Option<String>,
) -> Vec<WhereClause> {
    clauses
        .into_iter()
        .map(|c| match c {
            WhereClause::Cmp(f, op, v) => {
                let constant = match v {
                    Bson::Decimal128(_) => Some("numeric"),
                    Bson::Double(_) => Some("float8"),
                    _ => None,
                };
                match (constant, type_of(&f)) {
                    (Some(to), Some(column))
                        if crate::initplan::coercion(
                            column.trim_start_matches("pg_catalog."),
                            to,
                        ) == crate::Coercion::Column =>
                    {
                        WhereClause::Coerced(f, op, to.to_string())
                    }
                    _ => WhereClause::Cmp(f, op, v),
                }
            }
            WhereClause::In(f, v) => coerced_list(f, v, true, type_of),
            WhereClause::NotIn(f, v) => coerced_list(f, v, false, type_of),
            WhereClause::Or(arms) => WhereClause::Or(
                arms.into_iter()
                    .map(|a| coerced_columns(a, type_of))
                    .collect(),
            ),
            c => c,
        })
        .collect()
}

/// `col IN (...)` (`any`) or `NOT IN` as [`coerced_columns`] leaves it: a
/// [`WhereClause::CoercedIn`] where a numeric or float8 member makes the
/// list's common type one PostgreSQL casts the column to.
fn coerced_list(
    f: String,
    v: Vec<Bson>,
    any: bool,
    type_of: &dyn Fn(&str) -> Option<String>,
) -> WhereClause {
    // `select_common_type`: a float8 member wins over numeric.
    let to = if v.iter().any(|x| matches!(x, Bson::Double(_))) {
        Some("float8")
    } else if v.iter().any(|x| matches!(x, Bson::Decimal128(_))) {
        Some("numeric")
    } else {
        None
    };
    if let (Some(to), Some(column)) = (to, type_of(&f)) {
        if crate::initplan::coercion(column.trim_start_matches("pg_catalog."), to)
            == crate::Coercion::Column
        {
            return WhereClause::CoercedIn(f, v.len(), any, to.to_string());
        }
    }
    if any {
        WhereClause::In(f, v)
    } else {
        WhereClause::NotIn(f, v)
    }
}

/// The conjunction a lowered WHERE holds (`lower_where`): `$and` arrays
/// flattened, `$or` arms kept as conjunctions of their own, then each `OR`
/// as `canonicalize_qual` leaves it (`where_or`). A `$ne: null` guard sits
/// beside each `<>` and each `NOT IN`; one more than those is an `IS NOT
/// NULL`. `None` for any other operator or shape.
pub fn where_clauses(filter: &Document, pattern: &PatternOf) -> Option<Vec<WhereClause>> {
    canonical(lowered_clauses(filter, pattern)?)
}

/// A conjunction with each `OR` in it canonicalized (`where_or`), and
/// flattened (`pull_ands`).
pub fn canonical(clauses: Vec<WhereClause>) -> Option<Vec<WhereClause>> {
    let mut out = Vec::with_capacity(clauses.len());
    for c in clauses {
        match c {
            WhereClause::Or(arms) => out.extend(where_or(arms)?),
            c => out.push(c),
        }
    }
    Some(out)
}

/// An `OR` of conjunctions as `canonicalize_qual` leaves it: an arm that is
/// itself an `OR` spliced in (`pull_ors`), then `process_duplicate_ors` --
/// the clauses every arm holds (from the shortest arm, a lone clause being
/// shortest) taken out beside the `OR`, which keeps the rest of each arm,
/// and goes when an arm has nothing left. The result is the clauses that
/// replace the `OR` in its conjunction. Each arm is canonicalized first.
pub fn where_or(arms: Vec<Vec<WhereClause>>) -> Option<Vec<WhereClause>> {
    let mut flat: Vec<Vec<WhereClause>> = Vec::new();
    for arm in arms {
        let arm = canonical(arm)?;
        match arm.as_slice() {
            [WhereClause::Or(inner)] => flat.extend(inner.iter().cloned()),
            _ => flat.push(arm),
        }
    }
    if flat.len() == 1 {
        return flat.pop();
    }
    let mut reference: &[WhereClause] = &flat[0];
    for arm in &flat {
        if arm.len() == 1 {
            reference = arm;
            break;
        }
        if arm.len() < reference.len() {
            reference = arm;
        }
    }
    let mut winners: Vec<WhereClause> = Vec::new();
    for c in reference {
        if !winners.contains(c) && flat.iter().all(|a| a.contains(c)) {
            winners.push(c.clone());
        }
    }
    if winners.is_empty() {
        return Some(vec![WhereClause::Or(flat)]);
    }
    let mut rest: Vec<Vec<WhereClause>> = Vec::new();
    for arm in &flat {
        let left: Vec<WhereClause> = arm
            .iter()
            .filter(|c| !winners.contains(c))
            .cloned()
            .collect();
        match left.as_slice() {
            [] => return Some(winners),
            [WhereClause::Or(inner)] => rest.extend(inner.iter().cloned()),
            _ => rest.push(left),
        }
    }
    winners.push(WhereClause::Or(rest));
    Some(winners)
}

/// A ScalarArrayOpExpr as the lowering marks it
/// (`crate::SCALAR_ARRAY_MARK`): its comparisons, one an element, ORed
/// for ANY and ANDed for ALL beside the guard no NULL passes. `= ANY` is
/// an `In`, `<> ALL` a `NotIn`. `None` for any other `$comment`, or an
/// element that is not one comparison of the marked operator.
/// A `BooleanTest` the lowering marked (`crate::BOOLEAN_TEST_MARK`): its
/// one comparison of a column, and its kind.
fn boolean_test(doc: &Document) -> Option<WhereClause> {
    use crate::colstats::BoolTest;
    let kind = match doc
        .get_str("$comment")
        .ok()?
        .strip_prefix(crate::BOOLEAN_TEST_MARK)?
        .trim()
    {
        "IS_TRUE" => BoolTest::IsTrue,
        "IS_NOT_TRUE" => BoolTest::IsNotTrue,
        "IS_FALSE" => BoolTest::IsFalse,
        "IS_NOT_FALSE" => BoolTest::IsNotFalse,
        "IS_UNKNOWN" => BoolTest::IsUnknown,
        "IS_NOT_UNKNOWN" => BoolTest::IsNotUnknown,
        _ => return None,
    };
    let [inner] = doc.get_array("$and").ok()?.as_slice() else {
        return None;
    };
    let inner = inner.as_document()?;
    if doc.len() != 2 || inner.len() != 1 {
        return None;
    }
    let (field, _) = inner.iter().next()?;
    Some(WhereClause::BoolTest(field.clone(), kind))
}

/// A column's clause the planner marked as under another collation
/// (`crate::COLLATE_MARK`): the clause, its collation and whether the
/// COLLATE is on the column.
fn collated(doc: &Document, pattern: &PatternOf) -> Option<WhereClause> {
    let mark = doc
        .get_str("$comment")
        .ok()?
        .strip_prefix(crate::COLLATE_MARK)?
        .strip_prefix(' ')?;
    let (side, name) = mark.split_once(' ')?;
    let on_column = match side {
        "column" => true,
        "const" => false,
        _ => return None,
    };
    let [inner] = doc.get_array("$and").ok()?.as_slice() else {
        return None;
    };
    if doc.len() != 2 {
        return None;
    }
    let mut clauses = lowered_clauses(inner.as_document()?, pattern)?;
    let (Some(clause), None) = (clauses.pop(), clauses.pop()) else {
        return None;
    };
    Some(WhereClause::Collated(
        Box::new(clause),
        name.to_string(),
        on_column,
    ))
}

/// A `jsonb` column's clause the planner marked for `matchingsel`
/// (`crate::MATCHING_MARK`): its column, its operator and its constant.
fn matching(doc: &Document) -> Option<WhereClause> {
    let op = doc
        .get_str("$comment")
        .ok()?
        .strip_prefix(crate::MATCHING_MARK)?
        .strip_prefix(' ')?;
    if doc.len() != 2 {
        return None;
    }
    let (field, value) = doc.iter().find(|(k, _)| *k != "$comment")?;
    Some(WhereClause::Matching(
        field.clone(),
        op.to_string(),
        value.clone(),
    ))
}

/// Does `op` hold of the `jsonb` value whose statistics key is `key`
/// and `constant`, as `generic_restriction_selectivity` runs the
/// operator's function over a slot's value: `None` where the key is not
/// a `jsonb`'s or the operator raises; a NULL result does not hold.
pub fn matching_holds(op: &str, key: &[u8], constant: &Bson) -> Option<bool> {
    let value = Bson::String(crate::json::jsonb_of_sort_key(key)?);
    let result = match op {
        // `jsonb_path_exists_opr` and `jsonb_path_match_opr`: the path
        // function, silent.
        "@?" | "@@" => {
            let name = if op == "@?" {
                "jsonb_path_exists"
            } else {
                "jsonb_path_match"
            };
            crate::jsonpath_call(
                name,
                &[
                    value,
                    constant.clone(),
                    Bson::String("{}".into()),
                    Bson::Boolean(true),
                ],
            )
        }
        _ => crate::json_operator(op, "jsonb", &value, constant),
    };
    match result.ok()? {
        Bson::Boolean(b) => Some(b),
        _ => Some(false),
    }
}

/// A `char(n)` range bound the lowering marked with its datum as written
/// (`crate::BPCHAR_BOUND_MARK`): its one comparison, of that datum, whose
/// statistics key drops the blanks and whose datum keeps them (RP-1589).
fn bpchar_bound(doc: &Document, pattern: &PatternOf) -> Option<WhereClause> {
    let written = doc
        .get_str("$comment")
        .ok()?
        .strip_prefix(crate::BPCHAR_BOUND_MARK)?
        .strip_prefix(' ')?;
    let [inner] = doc.get_array("$and").ok()?.as_slice() else {
        return None;
    };
    if doc.len() != 2 {
        return None;
    }
    let mut clauses = lowered_clauses(inner.as_document()?, pattern)?;
    let (Some(WhereClause::Cmp(f, op, Bson::String(_))), None) = (clauses.pop(), clauses.pop())
    else {
        return None;
    };
    Some(WhereClause::Cmp(f, op, Bson::String(written.to_string())))
}

/// An IS [NOT] DISTINCT FROM the lowering marked (`crate::DISTINCT_MARK`):
/// the one `=` it holds, under a `$nor` for IS DISTINCT FROM.
fn distinct(doc: &Document, pattern: &PatternOf) -> Option<WhereClause> {
    use crate::colstats::Op;
    let not = match doc
        .get_str("$comment")
        .ok()?
        .strip_prefix(crate::DISTINCT_MARK)?
        .trim()
    {
        "" => false,
        "NOT" => true,
        _ => return None,
    };
    let [inner] = doc.get_array("$and").ok()?.as_slice() else {
        return None;
    };
    if doc.len() != 2 {
        return None;
    }
    let mut equal = inner.as_document()?;
    if !not {
        let [e] = equal.get_array("$nor").ok()?.as_slice() else {
            return None;
        };
        if equal.len() != 1 {
            return None;
        }
        equal = e.as_document()?;
    }
    let mut clauses = lowered_clauses(equal, pattern)?;
    let (Some(WhereClause::Cmp(f, Op::Eq, v)), None) = (clauses.pop(), clauses.pop()) else {
        return None;
    };
    Some(WhereClause::Distinct(f, v, not))
}

fn row_compare(doc: &Document, pattern: &PatternOf) -> Option<WhereClause> {
    use crate::colstats::Op;
    let mut words = doc
        .get_str("$comment")
        .ok()?
        .strip_prefix(crate::ROW_COMPARE_MARK)?
        .split_whitespace();
    let op = match words.next()? {
        "<" => Op::Lt,
        "<=" => Op::Le,
        ">" => Op::Gt,
        ">=" => Op::Ge,
        _ => return None,
    };
    let columns: usize = words.next()?.parse().ok()?;
    let not = match words.next() {
        None => false,
        Some("NOT") => true,
        Some(_) => return None,
    };
    let [inner] = doc.get_array("$and").ok()?.as_slice() else {
        return None;
    };
    if doc.len() != 2 || words.next().is_some() {
        return None;
    }
    // The first arm is the first pair's comparison: its column and constant.
    let inner = inner.as_document()?;
    let first = inner.get_array("$or").ok()?.first()?.as_document()?;
    if inner.len() != 1 {
        return None;
    }
    let mut clauses = lowered_clauses(first, pattern)?;
    let (Some(WhereClause::Cmp(f, _, v)), None) = (clauses.pop(), clauses.pop()) else {
        return None;
    };
    Some(WhereClause::RowCompare(f, op, v, columns, not))
}

fn scalar_array(doc: &Document, pattern: &PatternOf) -> Option<WhereClause> {
    use crate::colstats::Op;
    let mark = doc.get_str("$comment").ok()?;
    let mut words = mark
        .strip_prefix(crate::SCALAR_ARRAY_MARK)?
        .split_whitespace();
    let any = match words.next()? {
        "ANY" => true,
        "ALL" => false,
        _ => return None,
    };
    let op = match words.next()? {
        "=" => Op::Eq,
        "<>" => Op::Ne,
        "<" => Op::Lt,
        "<=" => Op::Le,
        ">" => Op::Gt,
        ">=" => Op::Ge,
        _ => return None,
    };
    let length: usize = words.next()?.parse().ok()?;
    let [inner] = doc.get_array("$and").ok()?.as_slice() else {
        return None;
    };
    if doc.len() != 2 {
        return None;
    }
    let inner = inner.as_document()?;
    // The guard beside the comparisons: no NULL passes them.
    let guard = |d: &Document| {
        d.len() == 1
            && d.values()
                .next()
                .and_then(|v| v.as_document())
                .is_some_and(|o| o == &bson::doc! { "$ne": Bson::Null })
    };
    let elements: Vec<&Bson> = if any {
        let ors = match inner.get_array("$and") {
            Ok(items) => {
                let [or, g] = items.as_slice() else {
                    return None;
                };
                if !guard(g.as_document()?) {
                    return None;
                }
                or.as_document()?.get_array("$or").ok()?
            }
            Err(_) => inner.get_array("$or").ok()?,
        };
        ors.iter().collect()
    } else {
        let items = inner.get_array("$and").ok()?;
        let (g, arms) = items.split_last()?;
        if !guard(g.as_document()?) {
            return None;
        }
        arms.iter().collect()
    };
    let mut field: Option<String> = None;
    let mut values = Vec::with_capacity(elements.len());
    for e in elements {
        let mut clauses = lowered_clauses(e.as_document()?, pattern)?;
        let (Some(WhereClause::Cmp(f, o, v)), None) = (clauses.pop(), clauses.pop()) else {
            return None;
        };
        if o != op || field.get_or_insert_with(|| f.clone()) != &f {
            return None;
        }
        values.push(v);
    }
    let field = field?;
    Some(match (any, op) {
        (true, Op::Eq) if values.len() == length => WhereClause::In(field, values),
        (false, Op::Ne) if values.len() == length => WhereClause::NotIn(field, values),
        _ => WhereClause::ScalarArray(field, op, any, values, length),
    })
}

/// What a comparison with an InitPlan's output costs a row
/// (`cost_qual_eval`): the operator, and the coercion's call; the
/// parameter it reads costs nothing. `None` where the coercion is not
/// modelled.
pub fn param_operators(coercion: crate::Coercion) -> Option<f64> {
    use crate::Coercion;
    match coercion {
        Coercion::None => Some(1.0),
        Coercion::Column | Coercion::Param => Some(2.0),
        Coercion::Unknown => None,
    }
}

/// How many operators a conjunction costs a row (`cost_qual_eval`), each
/// arm of an `OR` in it counted: `None` for a hashed list (nine or more
/// values), whose startup is not modelled here.
pub fn clause_operators(items: &[WhereClause]) -> Option<f64> {
    items
        .iter()
        .map(|c| {
            // A field holding an expression's value evaluates the
            // expression too (an expression index's hidden field).
            let computed = crate::costsize::computed_ops;
            match c {
                WhereClause::Cmp(f, ..) => Some(1.0 + computed(f)),
                WhereClause::Param(_, _, coercion) => param_operators(*coercion),
                WhereClause::Coerced(..) => param_operators(crate::Coercion::Column),
                WhereClause::CoercedIn(_, n, ..) if *n >= crate::costsize::HASHED_SAOP => None,
                WhereClause::CoercedIn(_, n, ..) => Some(1.0 + *n as f64 * 0.5),
                WhereClause::In(_, v) | WhereClause::NotIn(_, v) if v.len() >= 9 => None,
                WhereClause::In(f, v) | WhereClause::NotIn(f, v) => {
                    Some(v.len() as f64 * 0.5 + computed(f))
                }
                WhereClause::Null(..) => Some(0.0),
                // `textlike`, `textregexeq` and their kin, `procost` 1.
                WhereClause::Pattern(f, ..) => Some(1.0 + computed(f)),
                WhereClause::ScalarArray(f, .., n) => Some(*n as f64 * 0.5 + computed(f)),
                WhereClause::BoolVar(..) | WhereClause::BoolTest(..) => Some(0.0),
                WhereClause::Distinct(f, ..) => Some(1.0 + computed(f)),
                WhereClause::RowCompare(f, _, _, n, _) => Some(*n as f64 + computed(f)),
                // `jsonb_contains` and its kin, `procost` 1.
                WhereClause::Matching(f, ..) => Some(1.0 + computed(f)),
                WhereClause::Or(arms) => arms.iter().map(|a| clause_operators(a)).sum(),
                WhereClause::Collated(inner, ..) => {
                    clause_operators(std::slice::from_ref(inner.as_ref()))
                }
            }
        })
        .sum()
}

/// `where_clauses` before the `OR`s are canonicalized.
pub fn lowered_clauses(filter: &Document, pattern: &PatternOf) -> Option<Vec<WhereClause>> {
    use crate::colstats::Op;
    // A comparison lowered to its column's storage forms is that one
    // comparison (`crate::storage_comparison`).
    fn stored(d: &Document) -> Option<WhereClause> {
        let (field, op, v) = crate::storage_comparison(d)?;
        let op = match op {
            "$eq" => Op::Eq,
            "$ne" => Op::Ne,
            "$lt" => Op::Lt,
            "$lte" => Op::Le,
            "$gt" => Op::Gt,
            "$gte" => Op::Ge,
            _ => return None,
        };
        Some(WhereClause::Cmp(field, op, v))
    }
    // A list compared over a column whose values are several storage
    // forms (a timestamp's), as `= ANY` / `<> ALL` and `IN` / `NOT IN`
    // lower it: the `$or` of each value's `=` (the `$and` of its `<>`s),
    // then the guard no NULL passes, which a user's own `OR` does not have.
    fn storage_list(items: &[Bson]) -> Option<WhereClause> {
        let (guard, arms) = items.split_last()?;
        let guard = guard.as_document()?;
        let (field, g) = guard.iter().next()?;
        if guard.len() != 1 || g.as_document()? != &bson::doc! { "$ne": Bson::Null } {
            return None;
        }
        let same = |d: &Document, want: Op| match stored(d)? {
            WhereClause::Cmp(f, op, v) if &f == field && op == want => Some(v),
            _ => None,
        };
        if let [one] = arms {
            let ors = one.as_document()?.get_array("$or").ok()?;
            let values = ors
                .iter()
                .map(|a| same(a.as_document()?, Op::Eq))
                .collect::<Option<Vec<_>>>()?;
            return (values.len() > 1).then(|| WhereClause::In(field.clone(), values));
        }
        let values = arms
            .iter()
            .map(|a| same(a.as_document()?, Op::Ne))
            .collect::<Option<Vec<_>>>()?;
        (values.len() > 1).then(|| WhereClause::NotIn(field.clone(), values))
    }
    fn flatten(
        doc: &Document,
        out: &mut Vec<WhereClause>,
        guards: &mut Vec<String>,
        pattern: &PatternOf,
    ) -> Option<()> {
        if doc.contains_key("$comment") {
            out.push(
                boolean_test(doc)
                    .or_else(|| bpchar_bound(doc, pattern))
                    .or_else(|| distinct(doc, pattern))
                    .or_else(|| row_compare(doc, pattern))
                    .or_else(|| scalar_array(doc, pattern))
                    .or_else(|| matching(doc))
                    .or_else(|| collated(doc, pattern))?,
            );
            return Some(());
        }
        if let Some(c) = stored(doc) {
            out.push(c);
            return Some(());
        }
        // A numeric's `IN` / `NOT IN`, one list per storage form.
        if let Some((field, values, negated)) = crate::storage_in(doc) {
            out.push(if negated {
                guards.push(field.clone());
                WhereClause::NotIn(field, values)
            } else {
                WhereClause::In(field, values)
            });
            return Some(());
        }
        // A timestamp's `=` keeps its column and its companion side by side.
        let mut paired: Vec<&str> = Vec::new();
        for (key, value) in doc {
            let companion = crate::companion_field(key);
            if let Some(rem) = doc.get(&companion) {
                let pair = bson::doc! { key: value.clone(), &companion: rem.clone() };
                out.push(stored(&pair)?);
                paired.push(key);
            }
        }
        for (key, value) in doc {
            if paired.contains(&key.as_str())
                || paired.iter().any(|f| crate::companion_field(f) == *key)
            {
                continue;
            }
            match (key.as_str(), value) {
                // `<>` over a timestamp: not its `=` (the `$ne: null` beside
                // it is the guard every `<>` has).
                ("$nor", Bson::Array(items)) if items.len() == 1 => {
                    match stored(items[0].as_document()?)? {
                        WhereClause::Cmp(f, Op::Eq, v) => out.push(WhereClause::Cmp(f, Op::Ne, v)),
                        _ => return None,
                    }
                }
                ("$and", Bson::Array(items)) => {
                    if let Some(c) = storage_list(items) {
                        if let WhereClause::NotIn(f, _) = &c {
                            guards.push(f.clone());
                        }
                        out.push(c);
                        continue;
                    }
                    for item in items {
                        flatten(item.as_document()?, out, guards, pattern)?;
                    }
                }
                ("$or", Bson::Array(items)) if items.len() > 1 => {
                    let alone = bson::doc! { "$or": items.clone() };
                    if let Some(c) = stored(&alone) {
                        out.push(c);
                        continue;
                    }
                    if let Some((field, values, false)) = crate::storage_in(&alone) {
                        out.push(WhereClause::In(field, values));
                        continue;
                    }
                    let arms = items
                        .iter()
                        .map(|i| lowered_clauses(i.as_document()?, pattern))
                        .collect::<Option<Vec<_>>>()?;
                    out.push(WhereClause::Or(arms));
                }
                (k, _) if k.starts_with('$') => return None,
                (field, Bson::Null) => out.push(WhereClause::Null(field.to_string(), true)),
                (field, Bson::Document(ops)) if ops.contains_key("$regex") => {
                    out.push(pattern_clause(field, ops, false, pattern)?);
                }
                (field, Bson::Document(ops))
                    if ops.len() == 2
                        && ops.get("$ne") == Some(&Bson::Null)
                        && ops
                            .get_document("$not")
                            .is_ok_and(|d| d.contains_key("$regex")) =>
                {
                    guards.push(field.to_string());
                    out.push(pattern_clause(
                        field,
                        ops.get_document("$not").ok()?,
                        true,
                        pattern,
                    )?);
                }
                (field, Bson::Document(ops)) if ops.keys().any(|k| k.starts_with('$')) => {
                    for (op, operand) in ops {
                        if op == "$ne" && operand == &Bson::Null {
                            guards.push(field.to_string());
                            continue;
                        }
                        if operand == &Bson::Null {
                            return None;
                        }
                        let op = match op.as_str() {
                            "$eq" => Op::Eq,
                            "$ne" => Op::Ne,
                            "$lt" => Op::Lt,
                            "$lte" => Op::Le,
                            "$gt" => Op::Gt,
                            "$gte" => Op::Ge,
                            "$in" => {
                                out.push(WhereClause::In(
                                    field.to_string(),
                                    operand.as_array()?.clone(),
                                ));
                                continue;
                            }
                            "$nin" => {
                                out.push(WhereClause::NotIn(
                                    field.to_string(),
                                    operand.as_array()?.clone(),
                                ));
                                continue;
                            }
                            _ => return None,
                        };
                        out.push(WhereClause::Cmp(field.to_string(), op, operand.clone()));
                    }
                }
                (_, Bson::Document(_)) => return None,
                // An array is an array column's `=` (`stats_key` keys it
                // only for one).
                (field, v) => out.push(WhereClause::Cmp(field.to_string(), Op::Eq, v.clone())),
            }
        }
        Some(())
    }
    let (mut out, mut guards) = (Vec::new(), Vec::new());
    flatten(filter, &mut out, &mut guards, pattern)?;
    let mut fields: Vec<&String> = guards.iter().collect();
    fields.sort();
    fields.dedup();
    let mut extra = Vec::new();
    for f in fields {
        let given = guards.iter().filter(|g| *g == f).count();
        let ne = out
            .iter()
            .filter(|c| {
                matches!(
                    c,
                    WhereClause::Cmp(g, Op::Ne, _)
                    | WhereClause::NotIn(g, _)
                    | WhereClause::Pattern(g, _, _, true, _)
                    if g == f
                )
            })
            .count();
        extra.extend(std::iter::repeat_n(
            WhereClause::Null(f.clone(), false),
            given.saturating_sub(ne),
        ));
    }
    out.extend(extra);
    Some(out)
}

/// A lowered pattern match (`{$regex, $options}`) on `field` as the LIKE,
/// ILIKE or regex match its EXPLAIN holds; `None` for any other regex.
pub fn pattern_clause(
    field: &str,
    spec: &Document,
    negated: bool,
    pattern: &PatternOf,
) -> Option<WhereClause> {
    let regex = spec.get_str("$regex").ok()?;
    let insensitive = match spec.get("$options") {
        None => false,
        Some(Bson::String(o)) if o == "i" => true,
        Some(_) => return None,
    };
    if spec.keys().any(|k| k != "$regex" && k != "$options") {
        return None;
    }
    let (pattern, insensitive, is_regex) = pattern(field, regex, insensitive, negated)?;
    Some(WhereClause::Pattern(
        field.to_string(),
        pattern,
        insensitive,
        negated,
        is_regex,
    ))
}

// A clause an index on its column could take as an index qual
// (`match_clause_to_indexcol`): a comparison but `<>`, an `IN`, a
// null test.
/// The column a single clause reads (`None` for an OR).
fn clause_field(c: &WhereClause) -> Option<&str> {
    Some(match c {
        WhereClause::Cmp(f, ..)
        | WhereClause::In(f, _)
        | WhereClause::Null(f, _)
        | WhereClause::NotIn(f, _)
        | WhereClause::Pattern(f, ..)
        | WhereClause::Param(f, ..)
        | WhereClause::ScalarArray(f, ..)
        | WhereClause::BoolVar(f, _)
        | WhereClause::BoolTest(f, _)
        | WhereClause::Distinct(f, ..)
        | WhereClause::RowCompare(f, ..)
        | WhereClause::Coerced(f, ..)
        | WhereClause::CoercedIn(f, ..)
        | WhereClause::Matching(f, ..) => f,
        WhereClause::Collated(inner, ..) => return clause_field(inner),
        WhereClause::Or(_) => return None,
    })
}

pub fn index_qual(c: &WhereClause) -> Option<(&str, Qual)> {
    match c {
        WhereClause::Cmp(f, op, _) if *op != Op::Ne => Some((
            f,
            match op {
                Op::Gt | Op::Ge => Qual::Range(true),
                Op::Lt | Op::Le => Qual::Range(false),
                _ => Qual::Eq,
            },
        )),
        WhereClause::In(f, v) => Some((
            f,
            Qual::In(v.len(), v.iter().filter(|x| **x != Bson::Null).count()),
        )),
        WhereClause::Null(f, is_null) => Some((f, Qual::IsNull(*is_null))),
        // ANY of a B-tree ordering operator: a B-tree searches each element
        // (`amsearcharray`); ALL, and `<>`, no index takes.
        WhereClause::ScalarArray(f, op @ (Op::Lt | Op::Le | Op::Gt | Op::Ge), true, _, n) => {
            Some((f, Qual::RangeIn(matches!(op, Op::Gt | Op::Ge), *n)))
        }
        WhereClause::Param(f, op, Coercion::None) if *op != Op::Ne => Some((
            f,
            match op {
                Op::Gt | Op::Ge => Qual::Range(true),
                Op::Lt | Op::Le => Qual::Range(false),
                _ => Qual::Eq,
            },
        )),
        _ => None,
    }
}
// A conjunction's selectivity, or with `only` its index quals' on
// that column.
pub fn conjunction(
    items: &[WhereClause],
    columns: &[colstats::Column],
    at: &dyn Fn(&str) -> Option<usize>,
    key: &dyn Fn(usize, &Bson) -> Option<Vec<u8>>,
    written: &WrittenBound,
    only: Option<usize>,
) -> Option<f64> {
    // Each cast column an expression of its own, with no statistics: two
    // bounds on one pair as a range (`addRangeClause` matches the
    // expression), none with its column's.
    let mut casts: Vec<(usize, &str)> = Vec::new();
    for item in items {
        if let WhereClause::Coerced(f, _, to) = item {
            let i = at(f)?;
            if !casts.contains(&(i, to.as_str())) {
                casts.push((i, to.as_str()));
            }
        }
    }
    let exprs: Vec<colstats::Column> = casts
        .iter()
        .map(|&(i, _)| colstats::Column {
            stats: None,
            unique: false,
            boolean: false,
            ..columns[i].clone()
        })
        .collect();
    // Each column under another collation, as a COLLATE on the column
    // makes it (a RelabelType, paired with its own kind only) or on the
    // constant (the column itself, read under that collation).
    let mut collations: Vec<(usize, &str, bool)> = Vec::new();
    for item in items {
        if let WhereClause::Collated(inner, name, on_column) = item {
            let i = at(clause_field(inner)?)?;
            if !collations.contains(&(i, name.as_str(), *on_column)) {
                collations.push((i, name.as_str(), *on_column));
            }
        }
    }
    let collated: Vec<colstats::Column> = collations
        .iter()
        .map(|&(i, name, _)| columns[i].collated(name))
        .collect();
    let mut cmps: Vec<(&colstats::Column, Op, f64)> = Vec::new();
    let mut others: Vec<f64> = Vec::new();
    for item in items {
        if let Some(o) = only {
            match index_qual(item) {
                Some((f, _)) if at(f) == Some(o) => {}
                _ => continue,
            }
        }
        match item {
            WhereClause::Cmp(f, op, v) => {
                let i = at(f)?;
                let k = key(i, v)?;
                // A marked bound's value is its datum as written, which its
                // key trims (`bpchar_bound`).
                let datum = match v {
                    Bson::String(s) if s.as_bytes() != k.as_slice() => Some(s.as_bytes().to_vec()),
                    _ => written(f, *op, &k),
                };
                let datum = datum.as_deref().unwrap_or(&k);
                let sel = columns[i].clause_sel_written(*op, &k, datum)?;
                cmps.push((&columns[i], *op, sel));
            }
            // An expression over the column has no statistics.
            WhereClause::Param(f, op, Coercion::Column) => {
                let expr = colstats::Column {
                    stats: None,
                    unique: false,
                    boolean: false,
                    ..columns[at(f)?].clone()
                };
                others.push(expr.non_const_sel(*op));
            }
            WhereClause::Coerced(f, op, to) => {
                let i = at(f)?;
                let j = casts.iter().position(|&(k, t)| k == i && t == to)?;
                cmps.push((&exprs[j], *op, exprs[j].non_const_sel(*op)));
            }
            // `scalararraysel` of each element's operator over the cast
            // column, an expression with no statistics.
            WhereClause::CoercedIn(f, n, any, _) => {
                let expr = colstats::Column {
                    stats: None,
                    unique: false,
                    boolean: false,
                    ..columns[at(f)?].clone()
                };
                let op = if *any { Op::Eq } else { Op::Ne };
                others.push(scalararraysel(&vec![expr.non_const_sel(op); *n], op, *any));
            }
            WhereClause::Param(_, _, Coercion::Unknown) => return None,
            WhereClause::Param(f, op, _) => {
                let i = at(f)?;
                cmps.push((&columns[i], *op, columns[i].non_const_sel(*op)));
            }
            WhereClause::In(f, values) | WhereClause::NotIn(f, values) => {
                let i = at(f)?;
                let keys: Vec<Vec<u8>> = values.iter().map(|v| key(i, v)).collect::<Option<_>>()?;
                // An empty array (`scalararraysel`): the OR over no element
                // of `= ANY` selects nothing, the AND of `<> ALL` everything.
                if keys.is_empty() {
                    others.push(if matches!(item, WhereClause::In(..)) {
                        0.0
                    } else {
                        1.0
                    });
                    continue;
                }
                others.push(if matches!(item, WhereClause::In(..)) {
                    columns[i].in_sel(&keys)?
                } else {
                    columns[i].not_in_sel(&keys)?
                });
            }
            WhereClause::Null(f, is_null) => {
                others.push(columns[at(f)?].null_sel(*is_null));
            }
            // `clause_selectivity` of a NOT is the complement of its
            // argument's.
            WhereClause::BoolVar(f, negated) => {
                let i = at(f)?;
                let sel = columns[i].bool_var_sel(&key(i, &Bson::Boolean(true))?)?;
                others.push(if *negated { 1.0 - sel } else { sel });
            }
            WhereClause::Distinct(f, v, not) => {
                let i = at(f)?;
                let k = key(i, v)?;
                let datum = written(f, Op::Eq, &k);
                let datum = datum.as_deref().unwrap_or(&k);
                let equal = columns[i].clause_sel_written(Op::Eq, &k, datum)?;
                // `1 - s1` for the DistinctExpr, and its NOT `1 -` that.
                let distinct = 1.0 - equal;
                others.push(if *not { 1.0 - distinct } else { distinct });
            }
            // `rowcomparesel`: the first pair's operator, on its own.
            WhereClause::RowCompare(f, op, v, _, not) => {
                let i = at(f)?;
                let k = key(i, v)?;
                let datum = written(f, *op, &k);
                let datum = datum.as_deref().unwrap_or(&k);
                let sel = columns[i].clause_sel_written(*op, &k, datum)?;
                others.push(if *not { 1.0 - sel } else { sel });
            }
            WhereClause::BoolTest(f, test) => {
                let i = at(f)?;
                others.push(columns[i].bool_test_sel(*test, &key(i, &Bson::Boolean(true))?)?);
            }
            WhereClause::ScalarArray(f, op, any, values, length) => {
                let i = at(f)?;
                let mut sels = Vec::with_capacity(*length);
                for v in values {
                    let k = key(i, v)?;
                    let datum = written(f, *op, &k);
                    let datum = datum.as_deref().unwrap_or(&k);
                    sels.push(columns[i].clause_sel_written(*op, &k, datum)?);
                }
                // A strict comparison with a NULL selects nothing; `<>`'s
                // complement of that is not modelled.
                let nulls = length.checked_sub(values.len())?;
                if nulls > 0 && *op == Op::Ne {
                    return None;
                }
                sels.extend(std::iter::repeat_n(0.0, nulls));
                others.push(scalararraysel(&sels, *op, *any));
            }
            WhereClause::Matching(f, op, constant) => {
                others.push(columns[at(f)?].matching_sel(
                    &|k| matching_holds(op, k, constant),
                    colstats::DEFAULT_MATCHING_SEL,
                )?);
            }
            WhereClause::Pattern(f, pattern, insensitive, negated, is_regex) => {
                others.push(columns[at(f)?].pattern_sel(
                    pattern,
                    *insensitive,
                    *negated,
                    *is_regex,
                )?);
            }
            WhereClause::Or(arms) => {
                let sels: Vec<f64> = arms
                    .iter()
                    .map(|a| conjunction(a, columns, at, key, written, None))
                    .collect::<Option<_>>()?;
                others.push(colstats::or_sel(&sels));
            }
            WhereClause::Collated(inner, name, on_column) => {
                let i = at(clause_field(inner)?)?;
                let j = collations
                    .iter()
                    .position(|&(k, n, c)| k == i && n == name && c == *on_column)?;
                let mut under = columns.to_vec();
                under[i] = collated[j].clone();
                let sel = conjunction(
                    std::slice::from_ref(inner.as_ref()),
                    &under,
                    at,
                    key,
                    written,
                    None,
                )?;
                // A range pairs a RelabelType with its own kind, a
                // collated constant with the column (`addRangeClause`
                // matches the expression).
                match inner.as_ref() {
                    WhereClause::Cmp(_, op, _) if *on_column => cmps.push((&collated[j], *op, sel)),
                    WhereClause::Cmp(_, op, _) => cmps.push((&columns[i], *op, sel)),
                    _ => others.push(sel),
                }
            }
        }
    }
    if cmps.is_empty() && others.is_empty() {
        return Some(1.0);
    }
    Some(colstats::clauselist_of(&cmps, &others))
}

/// `scalararraysel` over each element's selectivity: ANY combines them as
/// independent ORs, ALL as independent ANDs, and where the elements are
/// disjoint (`= ANY`, `<> ALL`) their sum is taken when it is a
/// probability.
pub fn scalararraysel(sels: &[f64], op: crate::colstats::Op, any: bool) -> f64 {
    use crate::colstats::Op;
    let start = if any { 0.0 } else { 1.0 };
    let (mut s1, mut disjoint) = (start, start);
    for &s2 in sels {
        if any {
            s1 = s1 + s2 - s1 * s2;
            if op == Op::Eq {
                disjoint += s2;
            }
        } else {
            s1 *= s2;
            if op == Op::Ne {
                disjoint += s2 - 1.0;
            }
        }
    }
    let exact = if any { op == Op::Eq } else { op == Op::Ne };
    if exact && (0.0..=1.0).contains(&disjoint) {
        s1 = disjoint;
    }
    s1.clamp(0.0, 1.0)
}

/// The quals as the cost model sees them (`cost_qual_eval` and the index
/// quals' kinds): an `OR` is a filter no index serves here, costing its
/// comparisons ([`clause_operators`]). `None` where a clause's cost is not
/// modelled.
pub fn cost_quals(clauses: &[WhereClause]) -> Option<Vec<(String, Qual)>> {
    clauses
        .iter()
        .map(|c| {
            Some(match c {
                WhereClause::Cmp(f, Op::Ne, _) | WhereClause::Param(f, Op::Ne, Coercion::None) => {
                    (f.clone(), Qual::Ne)
                }
                WhereClause::Param(_, _, k) if *k != Coercion::None => {
                    (String::new(), Qual::Filter(param_operators(*k)?))
                }
                WhereClause::Coerced(..) => (
                    String::new(),
                    Qual::Filter(param_operators(Coercion::Column)?),
                ),
                WhereClause::CoercedIn(_, n, ..) if *n < crate::costsize::HASHED_SAOP => {
                    (String::new(), Qual::Filter(1.0 + *n as f64 * 0.5))
                }
                WhereClause::CoercedIn(_, n, ..) => (String::new(), Qual::Hashed(1.0, *n)),
                WhereClause::NotIn(f, v) => (f.clone(), Qual::NotIn(v.len())),
                WhereClause::ScalarArray(f, .., n) if index_qual(c).is_none() => {
                    (f.clone(), Qual::Filter(*n as f64 * 0.5))
                }
                WhereClause::Pattern(f, ..) => (f.clone(), Qual::Filter(1.0)),
                // No index of the column's collation takes it: a filter of
                // its clause's operators (RP-1971).
                WhereClause::Collated(inner, ..) => (
                    clause_field(inner)?.to_string(),
                    Qual::Filter(clause_operators(std::slice::from_ref(inner.as_ref()))?),
                ),
                // No index takes it here: a filter of its one operator.
                WhereClause::Matching(f, ..) => (
                    f.clone(),
                    Qual::Filter(1.0 + crate::costsize::computed_ops(f)),
                ),
                WhereClause::BoolVar(f, _) | WhereClause::BoolTest(f, _) => {
                    (f.clone(), Qual::Filter(0.0))
                }
                WhereClause::Distinct(f, ..) => (
                    f.clone(),
                    Qual::Filter(1.0 + crate::costsize::computed_ops(f)),
                ),
                WhereClause::RowCompare(f, _, _, n, _) => (
                    f.clone(),
                    Qual::Filter(*n as f64 + crate::costsize::computed_ops(f)),
                ),
                WhereClause::Or(arms) => (
                    String::new(),
                    Qual::Filter(
                        arms.iter()
                            .map(|a| clause_operators(a))
                            .sum::<Option<f64>>()?,
                    ),
                ),
                c => {
                    let (f, q) = index_qual(c)?;
                    (f.to_string(), q)
                }
            })
        })
        .collect::<Option<_>>()
}

/// `clauselist_selectivity` over comparisons of expressions with
/// constants, none with statistics (`examine_variable`): each expression a
/// column of `tuples` rows with no `pg_statistic` row, so two bounds on one
/// expression pair as a range does.
pub fn expr_selectivity(
    quals: &[crate::ExprQual],
    tuples: f64,
    lowered: &dyn Fn(&Document) -> Option<f64>,
) -> Option<f64> {
    let (clauses, comparisons): (Vec<_>, Vec<_>) =
        quals.iter().cloned().partition(|q| q.clause.is_some());
    let mut sel = match comparisons.is_empty() {
        true => 1.0,
        false => comparison_selectivity(&comparisons, tuples)?,
    };
    // The columns' clauses are one `clauselist_selectivity`, which pairs
    // two bounds on one column as a range (`j >= x AND j < y`).
    let (columns, clauses): (Vec<_>, Vec<_>) = clauses
        .into_iter()
        .partition(|q| matches!(q.clause, Some(crate::ExprClause::Column(_))));
    let docs: Vec<Bson> = columns
        .iter()
        .filter_map(|q| match &q.clause {
            Some(crate::ExprClause::Column(d)) => Some(Bson::Document(d.clone())),
            _ => None,
        })
        .collect();
    match docs.as_slice() {
        [] => {}
        [Bson::Document(one)] => sel *= lowered(one)?,
        _ => sel *= lowered(&bson::doc! { "$and": docs })?,
    }
    for q in &clauses {
        sel *= expr_clause_selectivity(q.clause.as_ref()?, tuples, lowered)?;
    }
    Some(sel)
}

/// `clause_selectivity` of an [`crate::ExprClause`] (RP-1432):
/// a null test's or a boolean test's default, a lowered filter's estimate
/// from the table's statistics (`lowered`), a boolean test's clause or its
/// complement (`booltestsel` with no statistics), or an OR's arms combined
/// `s1 + s2 - s1 * s2` (`clauselist_selectivity_or`).
pub fn expr_clause_selectivity(
    clause: &crate::ExprClause,
    tuples: f64,
    lowered: &dyn Fn(&Document) -> Option<f64>,
) -> Option<f64> {
    use crate::ExprClause;
    Some(match clause {
        ExprClause::Fixed(s) => *s,
        ExprClause::Lowered(filter) | ExprClause::Column(filter) => lowered(filter)?,
        ExprClause::Group { quals, negated } => {
            let s = expr_selectivity(quals, tuples, lowered)?;
            if *negated {
                1.0 - s
            } else {
                s
            }
        }
        ExprClause::Or(arms) => {
            let mut s1 = 0.0;
            for arm in arms {
                let s2 = expr_selectivity(arm, tuples, lowered)?;
                s1 = s1 + s2 - s1 * s2;
            }
            s1
        }
        // Each element's operator over an expression with no statistics
        // (`var_eq_const` guessing `DEFAULT_NUM_DISTINCT`), combined.
        ExprClause::ScalarArray { op, any, elements } => {
            let expr = colstats::Column {
                stats: None,
                unique: false,
                boolean: false,
                numeric: false,
                scalar: None,
                ordered: false,
                string: false,
                c_collation: false,
                foreign_collation: false,
                collation: None,
                actual: None,
                pad: 0,
                tuples,
            };
            scalararraysel(&vec![expr.non_const_sel(*op); *elements], *op, *any)
        }
    })
}

/// `clauselist_selectivity` over comparisons of expressions with
/// constants (see [`expr_selectivity`]).
fn comparison_selectivity(quals: &[crate::ExprQual], tuples: f64) -> Option<f64> {
    use crate::colstats::Column;
    // A restriction with no constant side is `eqsel`'s `colstats::DEFAULT_EQ_SEL`
    // (RP-1117), `neqsel`'s complement of it or `scalarineqsel`'s
    // `DEFAULT_INEQ_SEL` (RP-1390), a clause of its own.
    // So is a comparison of an expression that reads no column (a
    // volatile call, RP-2113): `examine_variable` finds no relation, so
    // `get_variable_numdistinct` guesses `DEFAULT_NUM_DISTINCT` (`eqsel`
    // is `DEFAULT_EQ_SEL`), and `clauselist_selectivity` pairs no range
    // over it, a clause of no base relation.
    let (fixed, quals): (Vec<_>, Vec<_>) = quals
        .iter()
        .partition(|q| q.no_constant || q.fields.is_empty());
    let mut exprs: Vec<&str> = Vec::new();
    for q in &quals {
        if !exprs.contains(&q.expr.as_str()) {
            exprs.push(&q.expr);
        }
    }
    let columns: Vec<Column> = exprs
        .iter()
        .map(|_| Column {
            stats: None,
            unique: false,
            boolean: false,
            numeric: false,
            scalar: None,
            ordered: false,
            string: false,
            c_collation: false,
            foreign_collation: false,
            collation: None,
            actual: None,
            pad: 0,
            tuples,
        })
        .collect();
    // A pattern match is `patternsel` over an expression with no
    // statistics (RP-423).
    let mut others: Vec<f64> = fixed
        .iter()
        .map(|q| match q.op {
            crate::colstats::Op::Eq => colstats::DEFAULT_EQ_SEL,
            crate::colstats::Op::Ne => 1.0 - colstats::DEFAULT_EQ_SEL,
            _ => crate::colstats::DEFAULT_INEQ_SEL,
        })
        .collect();
    for q in &quals {
        if let Some((pattern, insensitive, negated, regex)) = &q.pattern {
            let column = Column {
                string: true,
                ..columns[0].clone()
            };
            others.push(column.pattern_sel(pattern, *insensitive, *negated, *regex)?);
        }
    }
    let clauses: Vec<(&Column, crate::colstats::Op, Vec<u8>)> = quals
        .iter()
        .filter(|q| q.pattern.is_none())
        .map(|q| {
            let i = exprs.iter().position(|e| *e == q.expr)?;
            Some((&columns[i], q.op, Vec::new()))
        })
        .collect::<Option<_>>()?;
    crate::colstats::clauselist_with(&clauses, &others)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::colstats::Op;
    use bson::doc;

    fn no_pattern(_: &str, _: &str, _: bool, _: bool) -> Option<(String, bool, bool)> {
        None
    }

    #[test]
    fn a_boolean_columns_equality_is_the_column_or_its_not() {
        let is_bool = |f: &str| f == "t";
        let clauses = vec![
            WhereClause::Cmp("t".into(), Op::Eq, Bson::Boolean(true)),
            WhereClause::Cmp("t".into(), Op::Eq, Bson::Boolean(false)),
            WhereClause::Cmp("t".into(), Op::Ne, Bson::Boolean(true)),
            WhereClause::Cmp("t".into(), Op::Ne, Bson::Boolean(false)),
            // A jsonb `true` is no boolean column's.
            WhereClause::Cmp("j".into(), Op::Eq, Bson::Boolean(true)),
            WhereClause::Or(vec![vec![WhereClause::Cmp(
                "t".into(),
                Op::Eq,
                Bson::Boolean(false),
            )]]),
        ];
        assert_eq!(
            bool_vars(clauses, &is_bool),
            vec![
                WhereClause::BoolVar("t".into(), false),
                WhereClause::BoolVar("t".into(), true),
                WhereClause::BoolVar("t".into(), true),
                WhereClause::BoolVar("t".into(), false),
                WhereClause::Cmp("j".into(), Op::Eq, Bson::Boolean(true)),
                WhereClause::Or(vec![vec![WhereClause::BoolVar("t".into(), true)]]),
            ]
        );
        // Neither costs an operator.
        let free = [
            WhereClause::BoolVar("t".into(), true),
            WhereClause::BoolTest("t".into(), crate::colstats::BoolTest::IsTrue),
        ];
        assert_eq!(clause_operators(&free), Some(0.0));
    }

    #[test]
    fn scalararraysel_combines_the_elements_as_postgresql_does() {
        // ANY: independent ORs; ALL: independent ANDs.
        let any = scalararraysel(&[0.5, 0.5], Op::Lt, true);
        assert!((any - 0.75).abs() < 1e-12, "{any}");
        let all = scalararraysel(&[0.5, 0.5], Op::Lt, false);
        assert!((all - 0.25).abs() < 1e-12, "{all}");
        // `= ANY` and `<> ALL` take the disjoint sum where it is a probability.
        let eq = scalararraysel(&[0.25, 0.25], Op::Eq, true);
        assert!((eq - 0.5).abs() < 1e-12, "{eq}");
        let ne = scalararraysel(&[0.75, 0.75], Op::Ne, false);
        assert!((ne - 0.5).abs() < 1e-12, "{ne}");
        // An empty array: ANY selects nothing, ALL everything.
        assert_eq!(scalararraysel(&[], Op::Lt, true), 0.0);
        assert_eq!(scalararraysel(&[], Op::Lt, false), 1.0);
    }

    #[test]
    fn the_lowerings_marker_is_read_as_one_scalar_array_clause() {
        let any = doc! {
            "$and": [{ "$and": [
                { "$or": [{ "a": { "$lt": 3 } }, { "a": { "$lt": 5 } }] },
                { "a": { "$ne": Bson::Null } },
            ]}],
            "$comment": "ScalarArrayOpExpr ANY < 3",
        };
        assert_eq!(
            where_clauses(&any, &no_pattern),
            Some(vec![WhereClause::ScalarArray(
                "a".into(),
                Op::Lt,
                true,
                vec![Bson::Int32(3), Bson::Int32(5)],
                3,
            )])
        );
        let all = doc! {
            "$and": [{ "$and": [
                { "a": 3 },
                { "a": 5 },
                { "a": { "$ne": Bson::Null } },
            ]}],
            "$comment": "ScalarArrayOpExpr ALL = 2",
        };
        assert_eq!(
            where_clauses(&all, &no_pattern),
            Some(vec![WhereClause::ScalarArray(
                "a".into(),
                Op::Eq,
                false,
                vec![Bson::Int32(3), Bson::Int32(5)],
                2,
            )])
        );
        let test = doc! {
            "$and": [{ "a": { "$ne": true } }],
            "$comment": "BooleanTest IS_NOT_TRUE",
        };
        assert_eq!(
            where_clauses(&test, &no_pattern),
            Some(vec![WhereClause::BoolTest(
                "a".into(),
                crate::colstats::BoolTest::IsNotTrue
            )])
        );
        let distinct = doc! {
            "$and": [{ "$nor": [{ "a": 3 }] }],
            "$comment": "DistinctExpr",
        };
        assert_eq!(
            where_clauses(&distinct, &no_pattern),
            Some(vec![WhereClause::Distinct(
                "a".into(),
                Bson::Int32(3),
                false
            )])
        );
        let not = doc! { "$and": [{ "a": 3 }], "$comment": "DistinctExpr NOT" };
        assert_eq!(
            where_clauses(&not, &no_pattern),
            Some(vec![WhereClause::Distinct(
                "a".into(),
                Bson::Int32(3),
                true
            )])
        );
        // Neither is an index qual.
        assert_eq!(
            index_qual(&WhereClause::Distinct("a".into(), Bson::Int32(3), true)),
            None
        );
        // An ordering of rows: its first pair's column and constant, under
        // the row's own operator, which `rowcomparesel` reads.
        let rows = doc! {
            "$and": [{ "$or": [
                { "a": { "$gt": 3 } },
                { "$and": [{ "a": 3 }, { "b": { "$gt": "x" } }] },
            ] }],
            "$comment": "RowCompareExpr <= 2 NOT",
        };
        let clauses = where_clauses(&rows, &no_pattern).unwrap();
        assert_eq!(
            clauses,
            vec![WhereClause::RowCompare(
                "a".into(),
                crate::colstats::Op::Le,
                Bson::Int32(3),
                2,
                true
            )]
        );
        // An operator a column, and no index qual.
        assert_eq!(clause_operators(&clauses), Some(2.0));
        assert_eq!(index_qual(&clauses[0]), None);
        // Any other comment is no clause the planner knows.
        let other = doc! { "$and": [{ "a": 3 }], "$comment": "x" };
        assert_eq!(where_clauses(&other, &no_pattern), None);
    }
}
