//! `predtest.c`'s operator proof over the storage filter's conditions
//! (RP-1949): whether a condition on a column implies another on it,
//! decided by `BT_implic_table`
//! ([`secantus_pgplan::optimizer::predtest::constants_imply`]) over the
//! two constants' order under the column's operator family.
//!
//! `check_index_predicates` asks it twice. A partial index serves a scan
//! whose WHERE implies its predicate (`predOK`: `a > 600` implies `a >
//! 500`), and a restriction clause the predicate implies is no qual of
//! the index's scan (`indrestrictinfo`: `b = 'v1'` implies `b <> 'v2'`).
//! `predicate_implied_by_recurse` proves an AND predicate conjunct by
//! conjunct, each one from some single clause: no two clauses are
//! combined (`a >= 5 AND a <> 5` does not prove `a > 5`).

use std::cmp::Ordering;

use bson::Bson;

/// One comparison: its operator's SQL symbol and its constant.
pub(crate) type Atom<'a> = (&'static str, &'a Bson);

/// `predtest`'s `MAX_SAOP_ARRAY_SIZE`: a longer `IN` list is no OR to it.
const MAX_SAOP_ARRAY_SIZE: usize = 100;

/// A constant this proof compares: no NULL, document, array or pattern.
fn scalar(v: &Bson) -> bool {
    !matches!(
        v,
        Bson::Null
            | Bson::Undefined
            | Bson::Document(_)
            | Bson::Array(_)
            | Bson::RegularExpression(_)
    )
}

/// An `IN` / `NOT IN` list's elements, where it is one `predicate_classify`
/// expands: not empty, at most [`MAX_SAOP_ARRAY_SIZE`], no NULL.
fn list(v: &Bson) -> Option<&Vec<Bson>> {
    match v {
        Bson::Array(items)
            if !items.is_empty()
                && items.len() <= MAX_SAOP_ARRAY_SIZE
                && items.iter().all(scalar) =>
        {
            Some(items)
        }
        _ => None,
    }
}

/// A storage filter's condition on one field as `predicate_classify`
/// reads it: the AND of groups, each the OR of its comparisons. A plain
/// value is one equality, a document of comparison operators one group a
/// comparison; an `IN` list (`= ANY`) is one group of its equalities and
/// a `NOT IN` (`<> ALL`) a group a value. `None` for anything else (a
/// null test, a pattern, a NULL or composite constant, a list [`list`]
/// does not expand), which this proof does not read.
pub(crate) fn conjunction(v: &Bson) -> Option<Vec<Vec<Atom<'_>>>> {
    match v {
        Bson::Document(d) => {
            if d.is_empty() {
                return None;
            }
            let mut groups = Vec::new();
            for (k, x) in d {
                match k.as_str() {
                    "$in" => groups.push(list(x)?.iter().map(|e| ("=", e)).collect()),
                    "$nin" => groups.extend(list(x)?.iter().map(|e| vec![("<>", e)])),
                    k => {
                        let symbol = match k {
                            "$lt" => "<",
                            "$lte" => "<=",
                            "$eq" => "=",
                            "$gte" => ">=",
                            "$gt" => ">",
                            "$ne" => "<>",
                            _ => return None,
                        };
                        if !scalar(x) {
                            return None;
                        }
                        groups.push(vec![(symbol, x)]);
                    }
                }
            }
            Some(groups)
        }
        v if scalar(v) => Some(vec![vec![("=", v)]]),
        _ => None,
    }
}

/// How a column's constants compare: its type's B-tree operator family.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Family {
    /// `integer_ops` (`int2`, `int4`, `int8`): a constant with a fraction
    /// is compared with `(a)::numeric`, another expression than the
    /// column, which proves nothing about it.
    Integer,
    /// `float_ops` or `numeric_ops`: every number by its value (a float8
    /// predicate's constant may be stored as an integer).
    Number,
    /// `text_ops` under the column's collation; `None` for one this proof
    /// does not compare under (citext's).
    Text(Option<String>),
    /// Any other: nothing is proved but equal conditions.
    Other,
}

impl Family {
    /// The family of a column of type `pg_type` and declared collation
    /// `collation` (`None`: the database's).
    pub(crate) fn of(pg_type: &str, collation: Option<String>) -> Family {
        match pg_type {
            "int2" | "int4" | "int8" => Family::Integer,
            "float4" | "float8" | "numeric" => Family::Number,
            t if secantus_pgplan::collation::is_citext(t) => Family::Text(None),
            "text" | "varchar" | "bpchar" | "name" => {
                Family::Text(Some(collation.unwrap_or_else(|| "default".to_string())))
            }
            _ => Family::Other,
        }
    }
}

/// The order of two constants of one column under its family:
/// `Some(Some(order))` where they compare, `Some(None)` where nothing is
/// proved between them (a fraction beside an integer column), `None`
/// where this proof cannot tell.
fn order(a: &Bson, b: &Bson, family: &Family) -> Option<Option<Ordering>> {
    let int = |v: &Bson| match v {
        Bson::Int32(i) => Some(i64::from(*i)),
        Bson::Int64(i) => Some(*i),
        _ => None,
    };
    let fraction = |v: &Bson| matches!(v, Bson::Double(_) | Bson::Decimal128(_));
    // A number's canonical text, as `numeric_ops` compares it.
    let decimal = |v: &Bson| match v {
        Bson::Double(f) => Some(format!("{f}")),
        v => secantus_pgplan::numeric::numeric_operand_text(v),
    };
    match family {
        Family::Integer => match (int(a), int(b)) {
            (Some(x), Some(y)) => Some(Some(x.cmp(&y))),
            _ if fraction(a) || fraction(b) => Some(None),
            _ => None,
        },
        Family::Number => match (a, b) {
            (Bson::Double(x), Bson::Double(y)) => Some(x.partial_cmp(y)),
            _ => {
                secantus_pgplan::numeric::compare_decimal_text(&decimal(a)?, &decimal(b)?).map(Some)
            }
        },
        Family::Text(collation) => match (a, b) {
            (Bson::String(x), Bson::String(y)) => {
                secantus_pgplan::collation::compare(collation.as_deref()?, x, y)
                    .ok()
                    .map(Some)
            }
            _ => None,
        },
        Family::Other => None,
    }
}

/// Does the group `clause` (the OR of its comparisons) imply the group
/// `pred`: does each of `clause`'s comparisons imply one of `pred`'s
/// (`predicate_implied_by_recurse`'s OR-clause over OR-predicate)?
fn group_implies(clause: &[Atom<'_>], pred: &[Atom<'_>], family: &Family) -> Option<bool> {
    let mut all = true;
    for (c_op, c) in clause {
        let mut proved = false;
        for (p_op, p) in pred {
            let ordering = order(p, c, family)?;
            if ordering.is_some_and(|o| {
                secantus_pgplan::optimizer::predtest::constants_imply(c_op, p_op, o)
            }) {
                proved = true;
                break;
            }
        }
        all &= proved;
    }
    Some(all)
}

/// Does the condition `clause` on a field imply the condition `pred` on
/// the same field: is each of `pred`'s groups implied by one of
/// `clause`'s? `None` where either is not read ([`conjunction`]) or it
/// cannot tell an order; a condition equal to the other is implied
/// whatever it holds (`equal()`).
pub(crate) fn condition_implies(clause: &Bson, pred: &Bson, family: &Family) -> Option<bool> {
    if clause == pred {
        return Some(true);
    }
    let (clause, pred) = (conjunction(clause)?, conjunction(pred)?);
    let mut all = true;
    for g in &pred {
        let mut proved = false;
        for c in &clause {
            if group_implies(c, g, family)? {
                proved = true;
                break;
            }
        }
        all &= proved;
    }
    Some(all)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::bson;

    fn ints(clause: Bson, pred: Bson) -> Option<bool> {
        condition_implies(&clause, &pred, &Family::Integer)
    }

    fn texts(clause: Bson, pred: Bson) -> Option<bool> {
        condition_implies(&clause, &pred, &Family::Text(Some("C".into())))
    }

    fn numbers(clause: Bson, pred: Bson) -> Option<bool> {
        condition_implies(&clause, &pred, &Family::Number)
    }

    #[test]
    fn a_narrower_range_implies_a_wider_one() {
        assert_eq!(ints(bson!({"$gt": 600}), bson!({"$gt": 500})), Some(true));
        assert_eq!(ints(bson!({"$gt": 500}), bson!({"$gt": 500})), Some(true));
        assert_eq!(ints(bson!({"$gte": 501}), bson!({"$gt": 500})), Some(true));
        assert_eq!(ints(bson!({"$gte": 500}), bson!({"$gt": 500})), Some(false));
        assert_eq!(ints(bson!({"$gt": 400}), bson!({"$gt": 500})), Some(false));
        assert_eq!(ints(bson!({"$lt": 50}), bson!({"$lt": 100})), Some(true));
        assert_eq!(ints(bson!({"$lte": 99}), bson!({"$lt": 100})), Some(true));
        assert_eq!(ints(bson!({"$lte": 100}), bson!({"$lt": 100})), Some(false));
        assert_eq!(ints(Bson::Int64(800), bson!({"$gt": 500})), Some(true));
    }

    #[test]
    fn a_number_compares_by_its_value() {
        assert_eq!(
            numbers(bson!({"$gt": 900.0}), bson!({"$gt": 500.0})),
            Some(true)
        );
        // A float8 column's predicate constant stored as an integer.
        assert_eq!(
            numbers(bson!({"$gt": 900.0}), bson!({"$gt": 500})),
            Some(true)
        );
        assert_eq!(
            numbers(bson!({"$gt": 400.5}), bson!({"$gt": 500})),
            Some(false)
        );
    }

    #[test]
    fn an_equality_implies_what_its_constant_satisfies() {
        assert_eq!(texts(bson!("v1"), bson!({"$ne": "v2"})), Some(true));
        assert_eq!(texts(bson!("v1"), bson!({"$ne": "v1"})), Some(false));
        assert_eq!(texts(bson!("v1"), bson!({"$gt": "v0"})), Some(true));
        assert_eq!(texts(bson!("v1"), bson!("v2")), Some(false));
    }

    #[test]
    fn a_range_of_two_bounds_proves_each_side() {
        let between = bson!({"$gt": 600, "$lt": 700});
        assert_eq!(ints(between.clone(), bson!({"$gt": 500})), Some(true));
        assert_eq!(ints(between.clone(), bson!({"$lt": 800})), Some(true));
        assert_eq!(
            ints(between.clone(), bson!({"$gt": 500, "$lt": 650})),
            Some(false)
        );
        assert_eq!(ints(bson!({"$gt": 500}), between), Some(false));
    }

    #[test]
    fn an_in_list_is_an_or_and_a_not_in_an_and() {
        // `a IN (600, 700)` proves `a > 500`: each arm does.
        assert_eq!(
            ints(bson!({"$in": [600, 700]}), bson!({"$gt": 500})),
            Some(true)
        );
        assert_eq!(
            ints(bson!({"$in": [400, 700]}), bson!({"$gt": 500})),
            Some(false)
        );
        // `b = 'v1'` proves `b NOT IN ('v2', 'v3')`: each of its `<>`.
        assert_eq!(
            texts(bson!("v1"), bson!({"$nin": ["v2", "v3"]})),
            Some(true)
        );
        assert_eq!(
            texts(bson!("v1"), bson!({"$nin": ["v1", "v3"]})),
            Some(false)
        );
        // An `IN` predicate is proved by one of its arms.
        assert_eq!(texts(bson!("v2"), bson!({"$in": ["v1", "v2"]})), Some(true));
        assert_eq!(
            ints(bson!({"$in": [1, Bson::Null]}), bson!({"$gt": 0})),
            None
        );
    }

    #[test]
    fn a_fraction_beside_an_integer_column_proves_nothing() {
        assert_eq!(
            ints(bson!({"$gt": 900.5}), bson!({"$gt": 500})),
            Some(false)
        );
        assert_eq!(
            ints(bson!({"$gt": 900}), bson!({"$gt": 500.0})),
            Some(false)
        );
    }

    #[test]
    fn what_it_does_not_read_is_not_proved() {
        assert_eq!(ints(Bson::Null, bson!({"$gt": 0})), None);
        assert_eq!(
            condition_implies(&bson!(true), &bson!({"$ne": false}), &Family::Other),
            None
        );
        assert_eq!(texts(bson!({"$regex": "v"}), bson!({"$gt": "a"})), None);
        assert_eq!(
            condition_implies(&bson!("v1"), &bson!({"$gt": "v0"}), &Family::Text(None)),
            None
        );
    }
}
