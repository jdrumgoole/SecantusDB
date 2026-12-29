//! Plan reuse for a statement executed again with new parameter values (a
//! prepared statement's Execute, the hot path of every driver).
//!
//! The planner inlines bound values into the plan, so a statement planned
//! once cannot simply be run again with other values. Instead a TEMPLATE is
//! learned: the statement is planned with two distinct sets of stand-in
//! values (`sentinels`), and if substituting the second set for the first in
//! the first plan gives exactly the second plan, every parameter was copied
//! into the plan verbatim -- the planner made no decision on its value -- and
//! later executions substitute their own values into the template instead of
//! planning again.
//!
//! The check is what makes it safe, so the template is only TRIED where a
//! value could not have been read in a way the check misses:
//! - one SELECT / INSERT / UPDATE / DELETE with no function call, no
//!   subquery or CTE and no SQL value function (`now()`, `current_user`,
//!   `nextval` -- planned once, they would freeze), and no planning-time
//!   subquery run, over plain tables only: no view, no table with a rule,
//!   and no row-level security anywhere in the database (each can bring a
//!   function the statement's text does not show);
//! - parameters of a few BSON types (int32 / int64 / double / string) whose
//!   stand-ins are distinct in every way the planner might branch on: both
//!   in range of the smallest integer type, strings carrying leading and
//!   trailing blanks and mixed case (so a trim, pad or case fold shows);
//!   a string the client declared `uuid` stands in as two canonical UUIDs,
//!   because the Bind already turned every `uuid` parameter into its
//!   canonical text (`decode_parameter`, refusing one that is not a UUID),
//!   and the plan-cache key holds the declared types, so a template learned
//!   that way only ever substitutes such a value;
//! - an execution whose values have the stand-ins' BSON types and no NULL
//!   (NULL changes a plan's meaning: `= NULL` is never true);
//! - only where the substituted values can land:
//!   - the WHERE filter of a SELECT, UPDATE or DELETE;
//!   - an expression the executor evaluates per row (an UPDATE's
//!     `SET v = v + $1`, a residual WHERE), which carries the statement's
//!     values and is checked against its column when it runs;
//!   - the vector of a distance (`column <-> $1`) in a SELECT's list, WHERE
//!     or ORDER BY, by itself or cast: the stand-ins are vectors of as many
//!     dimensions, and only such a vector is substituted;
//!   - a SELECT's LIMIT, where it is a number over 0;
//!   - a value bound for STORAGE (an INSERT's row, an UPDATE's `SET v = $1`),
//!     but only into a column whose conversion keeps the value as it is
//!     (`store_check`). The planner checks a stored value against its
//!     column -- a varchar length, an integer range, a domain -- and a
//!     stand-in passing that check says nothing about the next value: so
//!     where the check is one the planner keeps a passing value unchanged
//!     under (a `varchar(n)`'s length, a `smallint`'s range), the template
//!     carries it and each execution runs it on its own value, planning
//!     afresh -- and so meeting the planner's own truncation or error --
//!     when it fails; a column with any other check (a domain, `numeric`,
//!     a `char(n)`'s padding) is never templated. A `uuid` column takes
//!     a string as it is: only a canonical UUID can reach it from a
//!     template (above), and any other string fails to plan as a stand-in. One conversion is
//!     carried: an int32 bound for an `int8` column is stored as the same
//!     number in 64 bits (`widened`), which every int32 fits and nothing
//!     checks. It is what a driver sends for a small integer.
//!
//!   A value anywhere else (a computed column) makes the two plans
//!   differ after substitution, and the statement is not templated.
//!
//! A template is valid while the catalog version, the session's settings
//! generation and its role are those it was planned under, and never while
//! the session has uncommitted DDL (its lookups see that DDL).

use bson::{Bson, Document};
use secantus_pgcatalog::Column;
use secantus_pgplan::{ColumnExpr, Statement};

/// May `sql` be templated at all, and over which relations? (A
/// statement-shape check, made once per statement text; the caller then
/// checks each relation is a plain stored table -- a view, a rule or a
/// row-security policy can bring a function the text does not show.)
pub(crate) fn eligible_sql(sql: &str) -> Option<Vec<String>> {
    // The planner's memo: a plain parse of a statement it has just planned
    // took 0.8 s for a 200,000-item IN list, where no cancel is seen.
    let parsed = secantus_pgplan::memoised_parse(sql)?;
    let stmts = &parsed.stmts;
    if stmts.len() != 1 {
        return None;
    }
    let shape_ok = matches!(
        stmts[0].stmt.as_ref().and_then(|n| n.node.as_ref()),
        Some(
            pg_query::NodeEnum::SelectStmt(_)
                | pg_query::NodeEnum::InsertStmt(_)
                | pg_query::NodeEnum::UpdateStmt(_)
                | pg_query::NodeEnum::DeleteStmt(_)
        )
    );
    let plain = shape_ok
        && !parsed.nodes().iter().any(|(n, ..)| {
            matches!(
                n,
                pg_query::NodeRef::FuncCall(_)
                    | pg_query::NodeRef::SubLink(_)
                    | pg_query::NodeRef::RangeSubselect(_)
                    | pg_query::NodeRef::RangeFunction(_)
                    | pg_query::NodeRef::CommonTableExpr(_)
                    | pg_query::NodeRef::WithClause(_)
                    | pg_query::NodeRef::SqlvalueFunction(_)
                    | pg_query::NodeRef::LockingClause(_)
                    | pg_query::NodeRef::OnConflictClause(_)
            )
        });
    let stmt = stmts[0].stmt.as_ref()?.node.as_ref()?;
    (plain && params_stand_alone(sql, stmt))
        .then(|| pg_query::ParseResult::new((*parsed).clone(), String::new()).tables())
}

type Node = pg_query::protobuf::Node;

fn is_param(n: Option<&Node>) -> bool {
    matches!(
        n.and_then(|n| n.node.as_ref()),
        Some(pg_query::NodeEnum::ParamRef(_))
    )
}

fn is_column(n: Option<&Node>) -> bool {
    matches!(
        n.and_then(|n| n.node.as_ref()),
        Some(pg_query::NodeEnum::ColumnRef(_))
    )
}

/// `column <op> $n` or `$n <op> column`, for an operator in `ops`.
fn column_op_param(a: &pg_query::protobuf::AExpr, ops: &[&str]) -> bool {
    let op = a.name.last().and_then(|n| match n.node.as_ref() {
        Some(pg_query::NodeEnum::String(s)) => Some(s.sval.as_str()),
        _ => None,
    });
    a.kind == pg_query::protobuf::AExprKind::AexprOp as i32
        && op.is_some_and(|op| ops.contains(&op))
        && ((is_column(a.lexpr.as_deref()) && is_param(a.rexpr.as_deref()))
            || (is_param(a.lexpr.as_deref()) && is_column(a.rexpr.as_deref())))
}

/// The parameters of a WHERE that are compared with a column as they are:
/// `column = $n` (any comparison) and the items of `column IN ($n, ...)`,
/// under any AND / OR / NOT.
fn where_params(n: Option<&Node>) -> usize {
    match n.and_then(|n| n.node.as_ref()) {
        Some(pg_query::NodeEnum::BoolExpr(b)) => b.args.iter().map(|a| where_params(Some(a))).sum(),
        Some(pg_query::NodeEnum::AExpr(a))
            if column_op_param(a, &["=", "<>", "!=", "<", "<=", ">", ">="]) =>
        {
            1
        }
        Some(pg_query::NodeEnum::AExpr(a))
            if a.kind == pg_query::protobuf::AExprKind::AexprIn as i32
                && is_column(a.lexpr.as_deref()) =>
        {
            match a.rexpr.as_deref().and_then(|r| r.node.as_ref()) {
                Some(pg_query::NodeEnum::List(l)) => {
                    l.items.iter().filter(|i| is_param(Some(i))).count()
                }
                _ => 0,
            }
        }
        n => n.map_or(0, distance_params),
    }
}

/// The parameters of an expression that are the vector a column's distance is
/// measured to: `column <-> $n`, or `$n::vector`, under any arithmetic.
fn distance_params(n: &pg_query::NodeEnum) -> usize {
    let inner = |n: Option<&Node>| n.and_then(|n| n.node.as_ref()).map_or(0, distance_params);
    let vector = |n: Option<&Node>| match n.and_then(|n| n.node.as_ref()) {
        Some(pg_query::NodeEnum::TypeCast(c)) => is_param(c.arg.as_deref()),
        _ => is_param(n),
    };
    match n {
        pg_query::NodeEnum::AExpr(a) if a.kind == pg_query::protobuf::AExprKind::AexprOp as i32 => {
            let (l, r) = (a.lexpr.as_deref(), a.rexpr.as_deref());
            let distance = a.name.last().is_some_and(|n| {
                matches!(n.node.as_ref(), Some(pg_query::NodeEnum::String(s))
                    if ["<->", "<#>", "<=>"].contains(&s.sval.as_str()))
            });
            if distance && ((is_column(l) && vector(r)) || (vector(l) && is_column(r))) {
                1
            } else {
                inner(l) + inner(r)
            }
        }
        pg_query::NodeEnum::TypeCast(c) => inner(c.arg.as_deref()),
        pg_query::NodeEnum::ResTarget(t) => inner(t.val.as_deref()),
        pg_query::NodeEnum::SortBy(s) => inner(s.node.as_deref()),
        _ => 0,
    }
}

/// Does every `$n` of the statement STAND ALONE where substitution puts a
/// value: compared with a column in the WHERE, an item of an INSERT's VALUES,
/// the whole of an UPDATE's `SET column = $n`, or one operand of
/// `SET column = other_column <op> $n`?
///
/// A parameter anywhere else may be folded into a value while planning
/// (`k = $1 % 100000`, `values ($1 % 1000)`), and the two stand-ins --
/// both small -- pass through such a fold unchanged, so the plan looked like
/// a template and a later value was substituted UNFOLDED. That returned the
/// wrong row and stored the wrong value.
fn params_stand_alone(sql: &str, stmt: &pg_query::NodeEnum) -> bool {
    let Ok(scanned) = pg_query::scan(sql) else {
        return false;
    };
    let total = scanned
        .tokens
        .iter()
        .filter(|t| t.token == pg_query::protobuf::Token::Param as i32)
        .count();
    let alone = match stmt {
        pg_query::NodeEnum::SelectStmt(s) => {
            let distances = s.target_list.iter().chain(&s.sort_clause);
            where_params(s.where_clause.as_deref())
                + usize::from(is_param(s.limit_count.as_deref()))
                + distances
                    .filter_map(|n| n.node.as_ref())
                    .map(distance_params)
                    .sum::<usize>()
        }
        pg_query::NodeEnum::DeleteStmt(d) => where_params(d.where_clause.as_deref()),
        pg_query::NodeEnum::InsertStmt(i) => {
            match i.select_stmt.as_deref().and_then(|s| s.node.as_ref()) {
                Some(pg_query::NodeEnum::SelectStmt(s)) => s
                    .values_lists
                    .iter()
                    .filter_map(|row| match row.node.as_ref() {
                        Some(pg_query::NodeEnum::List(l)) => Some(l),
                        _ => None,
                    })
                    .flat_map(|l| l.items.iter())
                    .filter(|item| is_param(Some(item)))
                    .count(),
                _ => 0,
            }
        }
        pg_query::NodeEnum::UpdateStmt(u) => {
            let set: usize = u
                .target_list
                .iter()
                .filter_map(|t| match t.node.as_ref() {
                    Some(pg_query::NodeEnum::ResTarget(rt)) => rt.val.as_deref(),
                    _ => None,
                })
                .map(|val| match val.node.as_ref() {
                    Some(pg_query::NodeEnum::ParamRef(_)) => 1,
                    // Evaluated per row by the executor, which reads `$n`
                    // from the statement's own values.
                    Some(pg_query::NodeEnum::AExpr(a))
                        if column_op_param(a, &["+", "-", "*", "/", "%", "||"]) =>
                    {
                        1
                    }
                    _ => 0,
                })
                .sum();
            set + where_params(u.where_clause.as_deref())
        }
        _ => 0,
    };
    alone == total
}

/// A statement sent with its values written into the text, read as the same
/// statement with the values taken out: `select v from t where k = 5` and
/// `... where k = 6` are one FAMILY, and a plan learned for it serves both
/// (an unprepared statement was otherwise a new text, parsed and planned
/// whole, every time).
pub(crate) struct Family {
    /// The text with each value replaced by `$n`: what `eligible_sql` judges.
    pub(crate) text: String,
    /// The values, in order: an integer literal (int32 where it fits, as the
    /// scanner types it) or the content of a plain string literal.
    pub(crate) values: Vec<Bson>,
    /// Where each value's literal sits in the original text.
    spans: Vec<std::ops::Range<usize>>,
}

const MAX_FAMILY_VALUES: usize = 64;

/// The family of `sql`, or `None` when it has no value to take out or its
/// bytes are not plainly readable. This is NOT a SQL scanner: it reads the
/// subset in which a literal's extent is certain and refuses everything else
/// (a comment, a dollar sign, a backslash, a prefixed or continued string, a
/// number with a point or an exponent), and a refusal only means the
/// statement is planned as it always was. A value it does take out is not
/// trusted to be one the planner copies -- `learn` plans the text twice with
/// stand-in literals in these same places, and only a plan that follows them
/// is kept.
///
/// A statement with more values than `MAX_FAMILY_VALUES` (a bulk INSERT) is
/// not read as a family: substitution looks each plan value up among the
/// stand-ins, which for thousands of values costs more than planning.
pub(crate) fn literal_family(sql: &str) -> Option<Family> {
    let b = sql.as_bytes();
    let word = |c: u8| c.is_ascii_alphanumeric() || c == b'_' || c >= 0x80;
    let mut text = String::with_capacity(sql.len() + 8);
    let mut values = Vec::new();
    let mut spans = Vec::new();
    // The word before this point, when nothing but blanks came since.
    let mut last_word: Option<&str> = None;
    // The last byte that was not a blank, for telling `k = -5` from `k - 5`.
    let mut last_mark = b' ';
    let mut copied = 0;
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        match c {
            b'$' | b'\\' | b';' => return None,
            b'-' if b.get(i + 1) == Some(&b'-') => return None,
            b'/' if b.get(i + 1) == Some(&b'*') => return None,
            b'"' => {
                // A quoted identifier: kept as written.
                i += 1;
                loop {
                    match b.get(i)? {
                        b'"' if b.get(i + 1) == Some(&b'"') => i += 2,
                        b'"' => break,
                        _ => i += 1,
                    }
                }
                i += 1;
                (last_word, last_mark) = (None, b'"');
            }
            b'\'' => {
                let start = i;
                let mut content = String::new();
                i += 1;
                let mut from = i;
                loop {
                    match b.get(i)? {
                        b'\\' => return None,
                        b'\'' if b.get(i + 1) == Some(&b'\'') => {
                            content.push_str(&sql[from..=i]);
                            i += 2;
                            from = i;
                        }
                        b'\'' => break,
                        _ => i += 1,
                    }
                }
                content.push_str(&sql[from..i]);
                i += 1;
                // `'a'` then a newline then `'b'` is one literal, `'ab'`.
                let rest = sql[i..].trim_start();
                if rest.starts_with('\'') && sql[i..sql.len() - rest.len()].contains('\n') {
                    return None;
                }
                text.push_str(&sql[copied..start]);
                values.push(Bson::String(content));
                // Past the limit the answer is `None` whatever follows: stop
                // here, not after reading a 200,000-item IN list.
                if values.len() > MAX_FAMILY_VALUES {
                    return None;
                }
                text.push_str(&format!("${}", values.len()));
                spans.push(start..i);
                copied = i;
                (last_word, last_mark) = (None, b'\'');
            }
            b'0'..=b'9' => {
                let digits = i;
                while b.get(i).is_some_and(u8::is_ascii_digit) {
                    i += 1;
                }
                if b.get(i).is_some_and(|&n| word(n) || n == b'.') || last_mark == b'.' {
                    return None;
                }
                // A count, not a value: the planner reads it, and it stays
                // part of the text.
                if last_word.is_some_and(|w| {
                    w.eq_ignore_ascii_case("limit") || w.eq_ignore_ascii_case("offset")
                }) {
                    (last_word, last_mark) = (None, b'0');
                    continue;
                }
                let magnitude: i64 = sql[digits..i].parse().ok()?;
                // A sign written against the number is the number's own
                // (the grammar folds it in) where a value is due: after a
                // bracket or a comma, or set off by a blank from a comparison
                // -- without the blank, `!=-5` is the operator `!=-`.
                let negative = digits > 0 && b[digits - 1] == b'-' && {
                    let before = &sql[..digits - 1];
                    let apart = before.ends_with(|c: char| c.is_ascii_whitespace());
                    match before.trim_end().as_bytes().last() {
                        Some(b'(' | b',') => true,
                        Some(b'=' | b'<' | b'>') => apart,
                        _ => false,
                    }
                };
                let start = if negative { digits - 1 } else { digits };
                let n = if negative { -magnitude } else { magnitude };
                // The scanner types by the digits: past int4 they are int8,
                // whatever the sign makes of them.
                values.push(match i32::try_from(magnitude) {
                    Ok(_) => Bson::Int32(n as i32),
                    Err(_) => Bson::Int64(n),
                });
                if values.len() > MAX_FAMILY_VALUES {
                    return None;
                }
                text.push_str(&sql[copied..start]);
                text.push_str(&format!("${}", values.len()));
                spans.push(start..i);
                copied = i;
                (last_word, last_mark) = (None, b'0');
            }
            _ if word(c) => {
                let start = i;
                while b.get(i).is_some_and(|&n| word(n)) {
                    i += 1;
                }
                // `E'..'`, `B'..'`, `X'..'`, `N'..'`, `U&'..'`: not plain.
                if matches!(b.get(i), Some(b'\'') | Some(b'&')) {
                    return None;
                }
                (last_word, last_mark) = (Some(&sql[start..i]), b'a');
            }
            _ => {
                if !c.is_ascii_whitespace() {
                    (last_word, last_mark) = (None, c);
                }
                i += 1;
            }
        }
    }
    if values.is_empty() || values.len() > MAX_FAMILY_VALUES {
        return None;
    }
    text.push_str(&sql[copied..]);
    Some(Family {
        text,
        values,
        spans,
    })
}

impl Family {
    /// The original text with `values` written where its own were.
    pub(crate) fn with_literals(&self, sql: &str, values: &[Bson]) -> Option<String> {
        let mut out = String::with_capacity(sql.len() + 16);
        let mut at = 0;
        for (span, v) in self.spans.iter().zip(values) {
            out.push_str(&sql[at..span.start]);
            match v {
                Bson::Int32(n) => out.push_str(&n.to_string()),
                Bson::Int64(n) => out.push_str(&n.to_string()),
                Bson::String(s) => {
                    out.push('\'');
                    out.push_str(&s.replace('\'', "''"));
                    out.push('\'');
                }
                _ => return None,
            }
            at = span.end;
        }
        out.push_str(&sql[at..]);
        Some(out)
    }
}

/// `values` as the kinds `like` holds, where that loses nothing: an int32
/// for an int64 stand-in is the same number in 64 bits. `None` when a value
/// is of another kind altogether.
pub(crate) fn as_kinds_of(values: &[Bson], like: &[Bson]) -> Option<Vec<Bson>> {
    if values.len() != like.len() {
        return None;
    }
    values
        .iter()
        .zip(like)
        .map(|(v, l)| match (v, l) {
            (Bson::Int32(n), Bson::Int64(_)) => Some(Bson::Int64(i64::from(*n))),
            _ if std::mem::discriminant(v) == std::mem::discriminant(l) => Some(v.clone()),
            _ => None,
        })
        .collect()
}

/// The two stand-in sets for `params`, or `None` when one of them cannot be
/// stood in for (a NULL, or a type outside the handled four). `types` are
/// the parameters' declared types where the client gave them (none for a
/// literal family): a string declared `uuid` stands in as a UUID.
pub(crate) fn sentinels(
    params: &[Bson],
    types: &[Option<String>],
) -> Option<(Vec<Bson>, Vec<Bson>)> {
    let mut a = Vec::with_capacity(params.len());
    let mut b = Vec::with_capacity(params.len());
    for (i, p) in params.iter().enumerate() {
        let i32_ = i as i32;
        let (x, y) = match p {
            // Inside int2's range, so a smallint column's range check passes
            // for both, and distinct from each other and from every index.
            Bson::Int32(_) => (
                Bson::Int32(23_011 + 2 * i32_),
                Bson::Int32(23_012 + 2 * i32_),
            ),
            Bson::Int64(_) => (
                Bson::Int64(23_011 + 2 * i64::from(i32_)),
                Bson::Int64(23_012 + 2 * i64::from(i32_)),
            ),
            Bson::Double(_) => (
                Bson::Double(23_011.25 + f64::from(i32_)),
                Bson::Double(23_511.75 + f64::from(i32_)),
            ),
            Bson::String(_) if types.get(i).and_then(|t| t.as_deref()) == Some("uuid") => (
                Bson::String(format!("5a1e0000-0000-4000-8000-{:012x}", 2 * i + 1)),
                Bson::String(format!("5a1e0000-0000-4000-8000-{:012x}", 2 * i + 2)),
            ),
            // What a client that does not know the type sends for a vector.
            Bson::String(s) if vector_written(s).is_some() => {
                let (x, y) = stand_in_vectors(vector_written(s)?);
                let text = |v: &Bson| Bson::String(secantus_pgplan::vector::value_text(v));
                (text(&x), text(&y))
            }
            Bson::String(_) => (
                Bson::String(format!(" Sx{i}a ")),
                Bson::String(format!(" Sx{i}b ")),
            ),
            Bson::Binary(_) => stand_in_vectors(secantus_pgplan::vector::data(p)?.len()),
            _ => return None,
        };
        a.push(x);
        b.push(y);
    }
    Some((a, b))
}

/// Two vectors of `size` bytes of elements.
fn stand_in_vectors(size: usize) -> (Bson, Bson) {
    let of = |x: f32| secantus_pgplan::vector::identity(&x.to_le_bytes().repeat(size / 4));
    (of(23_011.25), of(23_511.75))
}

/// The size of the elements of the vector `s` writes, if it writes one.
fn vector_written(s: &str) -> Option<usize> {
    if !s.starts_with('[') {
        return None;
    }
    let v = secantus_pgplan::vector::parse(s, -1).ok()?;
    Some(secantus_pgplan::vector::data(&v)?.len())
}

/// Do `params` fit a template learned with stand-ins `like`: same BSON type
/// each, none NULL, a vector where one stood in, of as many dimensions?
pub(crate) fn fits(params: &[Bson], like: &[Bson]) -> bool {
    params.len() == like.len()
        && params.iter().zip(like).all(|(p, l)| match (p, l) {
            (Bson::Binary(_), Bson::Binary(_)) => {
                let size = |v| secantus_pgplan::vector::data(v).map(<[u8]>::len);
                size(p).is_some() && size(p) == size(l)
            }
            (Bson::String(p), Bson::String(l)) if l.starts_with('[') => {
                vector_written(p).is_some() && vector_written(p) == vector_written(l)
            }
            _ => std::mem::discriminant(p) == std::mem::discriminant(l),
        })
}

fn sub_bson(v: &mut Bson, from: &[Bson], to: &[Bson], hits: &mut [bool]) {
    match v {
        Bson::Document(d) => sub_doc(d, from, to, hits),
        Bson::Array(items) => {
            for item in items {
                sub_bson(item, from, to, hits);
            }
        }
        other => {
            if let Some(i) = from.iter().position(|f| same(f, other)) {
                *other = to[i].clone();
                hits[i] = true;
            }
        }
    }
}

/// Exact identity: type and value (`Bson`'s `==` is that, except that a
/// double NaN is never equal; the stand-ins are never NaN).
fn same(a: &Bson, b: &Bson) -> bool {
    std::mem::discriminant(a) == std::mem::discriminant(b) && a == b
}

fn sub_doc(d: &mut Document, from: &[Bson], to: &[Bson], hits: &mut [bool]) {
    for (_, v) in d.iter_mut() {
        sub_bson(v, from, to, hits);
    }
}

/// An int32 as the planner stores it in an `int8` column: the same number in
/// 64 bits. `None` for any other value.
fn widened(v: &Bson) -> Option<Bson> {
    match v {
        Bson::Int32(n) => Some(Bson::Int64(i64::from(*n))),
        _ => None,
    }
}

/// Is `v` the stand-in `s` as stored: `s` itself, or `s` widened?
fn stored_form(s: &Bson, v: &Bson) -> bool {
    same(s, v) || widened(s).is_some_and(|w| same(&w, v))
}

/// Can every value of `v`'s BSON type be stored in `column` exactly as it
/// is, with nothing to check? True for the pairings where the column's
/// type holds the whole range of the value's and declares no width, domain,
/// enum or generation: `int4` <- int32, `int8` <- int64, `float8` <- double,
/// `text` and an unbounded `varchar` <- string; and `uuid` <- string, which
/// only a canonical UUID reaches (see the module docs). (`v` is the value in
/// the PLAN, so an int32 the planner widened for an `int8` column arrives
/// here as an int64.)
#[cfg(test)]
fn stores_verbatim(v: &Bson, column: &Column) -> bool {
    matches!(store_check(v, column), Some(StoreCheck::None))
}

/// What an execution must check of a value before a template may store it
/// in a column as it is: nothing, or the one test the planner's own
/// conversion makes before it keeps the value unchanged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StoreCheck {
    /// Every value of the kind is stored as it is.
    None,
    /// A `varchar(n)` keeps a string of at most `n` characters as it is
    /// (`varchar_input`); a longer one is cut to its blanks or refused
    /// (22001), which only planning answers.
    MaxChars(usize),
    /// A `smallint` keeps an int32 in its range as it is (`int2in`'s
    /// range); one outside it is refused (22003).
    Int16,
}

impl StoreCheck {
    /// Does `v` pass, so the template's plan stores it as it is? A value
    /// that does not is planned afresh, and so meets the planner's own
    /// conversion and error.
    pub(crate) fn passes(self, v: &Bson) -> bool {
        match (self, v) {
            (StoreCheck::None, _) => true,
            (StoreCheck::MaxChars(n), Bson::String(s)) => s.chars().count() <= n,
            (StoreCheck::Int16, Bson::Int32(n)) => i16::try_from(*n).is_ok(),
            _ => false,
        }
    }
}

/// The check a template stores `v` in `column` under, or `None` when no
/// check is enough: a column of another type, or one with a domain, enum,
/// generation or field override, whose conversion is the planner's alone.
pub(crate) fn store_check(v: &Bson, column: &Column) -> Option<StoreCheck> {
    if !column.extra.is_empty() || column.field_override.is_some() {
        return None;
    }
    match (v, column.pg_type.as_str(), column.typmod) {
        (Bson::Int32(_), "int4", -1)
        | (Bson::Int64(_), "int8", -1)
        | (Bson::Double(_), "float8", -1)
        | (Bson::String(_), "text" | "uuid" | "varchar", -1) => Some(StoreCheck::None),
        (Bson::String(_), "varchar", m) if m > 4 => {
            usize::try_from(m - 4).ok().map(StoreCheck::MaxChars)
        }
        (Bson::Int32(_), "int2", -1) => Some(StoreCheck::Int16),
        _ => None,
    }
}

/// Do `params` pass each check a template carries, `(parameter, check)`?
pub(crate) fn passes_checks(params: &[Bson], checks: &[(usize, StoreCheck)]) -> bool {
    checks
        .iter()
        .all(|(i, check)| params.get(*i).is_some_and(|v| check.passes(v)))
}

/// Which stand-in of `a` a stored `value` is: the index of the one it is,
/// as it is or widened.
pub(crate) fn stand_in_index(a: &[Bson], value: &Bson) -> Option<usize> {
    a.iter().position(|s| stored_form(s, value))
}

/// The top-level values of `d` only: a stored row's own fields. A stand-in
/// deeper in (an array element, a composite key's part) is left alone, so
/// such a statement never passes the template check.
fn sub_fields(d: &mut Document, from: &[Bson], to: &[Bson], hits: &mut [bool]) {
    for (_, v) in d.iter_mut() {
        if let Some(i) = from.iter().position(|f| same(f, v)) {
            *v = to[i].clone();
            hits[i] = true;
        } else if let Some(i) = from
            .iter()
            .position(|f| widened(f).is_some_and(|w| same(&w, v)))
        {
            // `to[i]` has `from[i]`'s type (`fits`), so it widens too; were it
            // ever otherwise the stand-in stays and the template check fails.
            if let Some(w) = widened(&to[i]) {
                *v = w;
                hits[i] = true;
            }
        }
    }
}

/// A per-row expression carries the statement's values whole (`params`),
/// read by `$n` when it is evaluated. Where they are exactly `from` they
/// become `to`, and each `$n` the expression reads counts as found.
fn sub_expr(e: &mut ColumnExpr, from: &[Bson], to: &[Bson], hits: &mut [bool]) {
    let ColumnExpr::Row { expr, params, .. } = e else {
        return;
    };
    // A value the expression never reads is kept as NULL
    // (`params_read_by`), so it matches any stand-in and stays NULL.
    if params.len() != from.len()
        || !params
            .iter()
            .zip(from)
            .all(|(p, f)| same(p, f) || *p == Bson::Null)
    {
        return;
    }
    for ((p, f), t) in params.iter_mut().zip(from).zip(to) {
        if same(p, f) {
            p.clone_from(t);
        }
    }
    let Some(root) = expr.node.as_ref() else {
        return;
    };
    for (node, ..) in root.nodes() {
        if let pg_query::NodeRef::ParamRef(p) = node {
            if let Some(hit) = usize::try_from(p.number)
                .ok()
                .and_then(|n| n.checked_sub(1))
                .and_then(|i| hits.get_mut(i))
            {
                *hit = true;
            }
        }
    }
}

/// `stmt` with every stand-in in `from` replaced by its value in `to`, in the
/// places a parameter may land; `None` for a statement kind not templated.
pub(crate) fn substitute(stmt: &Statement, from: &[Bson], to: &[Bson]) -> Option<Statement> {
    substitute_counting(stmt, from, to).map(|(s, _)| s)
}

/// `substitute`, and which of `from` were found.
fn substitute_counting(
    stmt: &Statement,
    from: &[Bson],
    to: &[Bson],
) -> Option<(Statement, Vec<bool>)> {
    let mut hits = vec![false; from.len()];
    let h = &mut hits;
    let mut s = stmt.clone();
    match &mut s {
        Statement::Select(sel) => {
            if sel.sub.is_some() || sel.join.is_some() {
                return None;
            }
            sub_doc(&mut sel.filter, from, to, h);
            let keys = sel.order.iter_mut().filter_map(|k| k.expr.as_mut());
            for e in sel
                .casts
                .iter_mut()
                .flatten()
                .chain(&mut sel.residual)
                .chain(keys)
            {
                sub_expr(e, from, to, h);
            }
            if let Some(i) = sel
                .limit
                .and_then(|n| from.iter().position(|f| crate::bson_i64(f) == Some(n)))
            {
                sel.limit = Some(crate::bson_i64(&to[i]).filter(|n| *n > 0)?);
                h[i] = true;
            }
        }
        Statement::Insert(i) => {
            if i.source.is_some() {
                return None;
            }
            for row in &mut i.rows {
                sub_fields(row, from, to, h);
            }
        }
        Statement::Update(u) => {
            sub_fields(&mut u.set, from, to, h);
            for (_, _, _, e) in &mut u.set_exprs {
                sub_expr(e, from, to, h);
            }
            for (_, e) in &mut u.joined {
                sub_expr(e, from, to, h);
            }
            sub_doc(&mut u.filter, from, to, h);
            if let Some(e) = &mut u.residual {
                sub_expr(e, from, to, h);
            }
        }
        Statement::Delete(d) => {
            sub_doc(&mut d.filter, from, to, h);
            if let Some(e) = &mut d.residual {
                sub_expr(e, from, to, h);
            }
            for (_, e) in &mut d.joined {
                sub_expr(e, from, to, h);
            }
        }
        _ => return None,
    }
    Some((s, hits))
}

/// The stand-ins `a` / `b` as `plan_a` holds them: an int32 the plan does
/// not have where substitution looks is taken in 64 bits instead, which is
/// how the planner types an integer literal compared with an `int8` column.
/// (Whether the plan really holds it that way is still `is_template`'s to
/// say.)
pub(crate) fn as_planned(plan_a: &Statement, a: Vec<Bson>, b: Vec<Bson>) -> (Vec<Bson>, Vec<Bson>) {
    let Some((_, hits)) = substitute_counting(plan_a, &a, &b) else {
        return (a, b);
    };
    let wide = |values: Vec<Bson>| {
        values
            .into_iter()
            .zip(&hits)
            .map(|(v, hit)| match (hit, widened(&v)) {
                (false, Some(w)) => w,
                _ => v,
            })
            .collect()
    };
    (wide(a), wide(b))
}

/// Where `plan` STORES one of the stand-ins `a`: `(table, field, value)` for
/// each field of an INSERT's rows or an UPDATE's SET holding one. The caller
/// checks each against its column (`store_check`).
pub(crate) fn stored_stand_ins<'p>(
    plan: &'p Statement,
    a: &[Bson],
) -> Vec<(&'p str, &'p str, &'p Bson)> {
    let (table, docs): (&str, Vec<&Document>) = match plan {
        Statement::Insert(i) => (&i.table, i.rows.iter().collect()),
        Statement::Update(u) => (&u.table, vec![&u.set]),
        _ => return Vec::new(),
    };
    docs.into_iter()
        .flat_map(|d| d.iter())
        .filter(|(_, v)| a.iter().any(|s| stored_form(s, v)))
        .map(|(k, v)| (table, k.as_str(), v))
        .collect()
}

/// Is `plan_a` (planned with stand-ins `a`) a template: does substituting
/// `b` for `a` in it give exactly `plan_b` (planned with `b`)? And does every
/// stand-in actually appear in it, so a value is never silently dropped?
pub(crate) fn is_template(plan_a: &Statement, plan_b: &Statement, a: &[Bson], b: &[Bson]) -> bool {
    if a.is_empty() {
        return plan_a == plan_b;
    }
    let Some((moved, hits)) = substitute_counting(plan_a, a, b) else {
        return false;
    };
    // Every stand-in must have been found where substitution looks: one
    // folded away, or landed anywhere else, is a value this cannot carry.
    moved == *plan_b && hits.into_iter().all(|h| h)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eligibility() {
        assert_eq!(
            eligible_sql("select v from t where k = $1"),
            Some(vec!["t".to_string()])
        );
        assert!(eligible_sql("update t set v = 'x' where k = $1").is_some());
        assert_eq!(eligible_sql("select 1"), Some(Vec::new()));
        assert!(eligible_sql("select now() from t where k = $1").is_none());
        assert!(eligible_sql("select v from t where k = (select 1)").is_none());
        assert!(eligible_sql("select 1; select 2").is_none());
        assert!(eligible_sql("select current_user").is_none());
        assert!(eligible_sql("create table x (a int)").is_none());
    }

    #[test]
    fn a_family_is_the_text_with_its_values_taken_out() {
        let fam = |sql: &str| literal_family(sql).map(|f| (f.text, f.values));
        assert_eq!(
            fam("select v from t where k = 5 and s = 'it''s'"),
            Some((
                "select v from t where k = $1 and s = $2".to_string(),
                vec![Bson::Int32(5), Bson::String("it's".into())]
            ))
        );
        // Typed as the scanner types the digits; a sign is the number's own
        // only where a value is due and nothing else can claim it.
        for (sql, text, value) in [
            ("k = 2147483647", "k = $1", Bson::Int32(i32::MAX)),
            ("k = 2147483648", "k = $1", Bson::Int64(2_147_483_648)),
            ("k = -5", "k = $1", Bson::Int32(-5)),
            ("k = -2147483648", "k = $1", Bson::Int64(-2_147_483_648)),
            ("k in (-5)", "k in ($1)", Bson::Int32(-5)),
            ("values (1, -5)", "values ($1, $2)", Bson::Int32(1)),
            ("k =-5", "k =-$1", Bson::Int32(5)),
            ("k !=-5", "k !=-$1", Bson::Int32(5)),
            ("k - 5", "k - $1", Bson::Int32(5)),
            ("k -5", "k -$1", Bson::Int32(5)),
            ("k = - 5", "k = - $1", Bson::Int32(5)),
            ("k = 007", "k = $1", Bson::Int32(7)),
        ] {
            let (t, v) = fam(sql).expect(sql);
            assert_eq!((t.as_str(), &v[0]), (text, &value), "{sql}");
        }
        // A count stays in the text, and so does a name with digits in it.
        assert_eq!(
            fam("select c1 from t2 where \"k 9\" = 3 limit 10 offset 20"),
            Some((
                "select c1 from t2 where \"k 9\" = $1 limit 10 offset 20".to_string(),
                vec![Bson::Int32(3)]
            ))
        );
        // Nothing to take out, or not plainly readable: planned as before.
        for sql in [
            "select v from t",
            "select v from t limit 5",
            "select 1.5",
            "select 1e5",
            "select 0x10",
            "select 1_000",
            "select .5",
            "select 99999999999999999999",
            "select $1 + 5",
            "select $$a$$, 5",
            "select E'a', 5",
            "select e'a', 5",
            "select B'1', 5",
            "select U&'a', 5",
            "select 'a\\b', 5",
            "select 'a'\n'b', 5",
            "select 5 -- c",
            "select 5 /* c */",
            "select 5; select 6",
            "select 'open, 5",
            "select \"open, 5",
        ] {
            assert!(literal_family(sql).is_none(), "{sql}");
        }
        let many = |n: usize| format!("insert into t values ({})", vec!["1"; n].join(", "));
        assert!(literal_family(&many(MAX_FAMILY_VALUES)).is_some());
        assert!(literal_family(&many(MAX_FAMILY_VALUES + 1)).is_none());
        // Written back, a value is a literal again.
        let sql = "insert into t values (5, 'a', -7)";
        let f = literal_family(sql).unwrap();
        assert_eq!(
            f.with_literals(
                sql,
                &[
                    Bson::Int32(23_011),
                    Bson::String(" S'x ".into()),
                    Bson::Int64(9)
                ]
            )
            .as_deref(),
            Some("insert into t values (23011, ' S''x ', 9)")
        );
    }

    #[test]
    fn a_literal_is_taken_in_the_width_the_plan_holds() {
        assert_eq!(
            as_kinds_of(
                &[Bson::Int32(5), Bson::String("a".into())],
                &[Bson::Int64(1), Bson::String(String::new())]
            ),
            Some(vec![Bson::Int64(5), Bson::String("a".into())])
        );
        assert_eq!(as_kinds_of(&[Bson::Int64(5)], &[Bson::Int32(1)]), None);
        assert_eq!(
            as_kinds_of(&[Bson::Int32(5)], &[Bson::String(String::new())]),
            None
        );
        assert_eq!(as_kinds_of(&[Bson::Int32(5)], &[]), None);
    }

    #[test]
    fn a_parameter_must_stand_alone() {
        for sql in [
            "select v from t where k = $1",
            "select v from t where $1 = k and (v > $2 or not v <= $3)",
            "select v from t where k in ($1, $2)",
            "select v from t where k = $1 limit $2",
            "delete from t where k <> $1",
            "insert into t values ($1, $2), ($3, 4)",
            "insert into t (k, v) values ($1, $2) returning k",
            "update t set v = $1, w = 5 where k = $2",
            "update t set v = v + $1 where k = $2",
            "update t set v = v + 1 where k = $1",
        ] {
            assert!(eligible_sql(sql).is_some(), "{sql}");
        }
        for sql in [
            // Folded while planning: the stand-ins pass through unchanged.
            "select v from t where k = $1 % 100000",
            "select v from t where k = $1 + 0",
            "select v from t where k = -$1",
            "select v from t where k = $1::int2",
            "select v from t where k = case when $1 > 5 then 1 else 2 end",
            "select v from t where k + $1 = 5",
            "select v from t where k between $1 and $2",
            "select v from t where v like $1",
            "select v from t where k in ($1 % 10, 2)",
            "select v from t where k = $1 limit $2 + 1",
            "select v from t where k = $1 offset $2",
            "select $1 from t",
            "insert into t values ($1 % 1000, $2)",
            "insert into t values ($1::int2, 1)",
            "update t set v = $1 % 1000 where k = $2",
            "update t set v = $1 + 1 where k = $2",
            "update t set v = v + $1 % 7 where k = $2",
            "update t set v = v + $1 where k = $2 % 9",
        ] {
            assert!(eligible_sql(sql).is_none(), "{sql}");
        }
    }

    #[test]
    fn an_int32_stored_in_an_int8_column_is_carried_widened() {
        let from = [Bson::Int32(23_011), Bson::Int32(23_013)];
        let to = [Bson::Int32(-7), Bson::Int32(i32::MAX)];
        // A stored row: the first stand-in widened, the second as it is.
        let mut row = bson::doc! { "a": 23_011_i64, "b": 23_013_i32, "c": 23_013_i64 };
        let mut hits = [false; 2];
        sub_fields(&mut row, &from, &to, &mut hits);
        assert_eq!(
            row,
            bson::doc! { "a": -7_i64, "b": i32::MAX, "c": i64::from(i32::MAX) }
        );
        assert_eq!(hits, [true, true]);
        // An int64 stand-in is never matched by a narrower plan value, and a
        // WHERE filter (`sub_doc`) is matched exactly only.
        let mut row = bson::doc! { "a": 23_011_i32 };
        sub_fields(
            &mut row,
            &[Bson::Int64(23_011)],
            &[Bson::Int64(5)],
            &mut [false],
        );
        assert_eq!(row, bson::doc! { "a": 23_011_i32 });
        let mut filter = bson::doc! { "k": 23_011_i64 };
        let mut hit = [false];
        sub_doc(&mut filter, &from[..1], &to[..1], &mut hit);
        assert_eq!((filter, hit), (bson::doc! { "k": 23_011_i64 }, [false]));
    }

    #[test]
    fn a_vector_stands_in_for_one_of_as_many_dimensions() {
        let v = |s: &str| secantus_pgplan::vector::parse(s, -1).unwrap();
        let text = |s: &str| Bson::String(s.into());
        for given in [v("[1,2,3]"), text("[1, 2, 3]")] {
            let (a, b) = sentinels(std::slice::from_ref(&given), &[]).expect("ok");
            assert_ne!(a, b);
            assert!(fits(&[given], &a) && fits(&b, &a));
        }
        let (a, _) = sentinels(&[v("[1,2,3]")], &[]).expect("ok");
        assert!(!fits(&[v("[1,2]")], &a) && !fits(&[text("[1,2,3]")], &a));
        let (a, _) = sentinels(&[text("[1,2,3]")], &[]).expect("ok");
        assert!(!fits(&[text("[1,2]")], &a) && !fits(&[text("[1,2,x]")], &a));
        let near = "select id, 1 - (v <=> $1::vector) as s from t where v <=> $1 < 0.5 \
                    order by v <=> $1 limit $2";
        assert!(eligible_sql(near).is_some());
        assert!(eligible_sql("select $1 from t order by v <-> $1 limit $2").is_none());
    }

    #[test]
    fn sentinels_refuse_null_and_bool() {
        assert!(sentinels(&[Bson::Null], &[]).is_none());
        assert!(sentinels(&[Bson::Boolean(true)], &[]).is_none());
        let (a, b) = sentinels(&[Bson::Int32(5), Bson::String("x".into())], &[]).expect("ok");
        assert_ne!(a, b);
        assert!(fits(&[Bson::Int32(9), Bson::String("y".into())], &a));
        assert!(!fits(&[Bson::Int64(9), Bson::String("y".into())], &a));
    }

    #[test]
    fn a_string_declared_uuid_stands_in_as_canonical_uuids() {
        let types = [Some("uuid".to_string()), None];
        let x = || Bson::String("x".into());
        let (a, b) = sentinels(&[x(), x()], &types).expect("ok");
        for v in [&a[0], &b[0]] {
            let Bson::String(s) = v else { panic!("{v:?}") };
            let canonical = secantus_pgplan::cast_text_to(
                s,
                "uuid",
                &secantus_pgplan::TimeZoneSetting::default(),
            )
            .expect("a valid uuid");
            assert_eq!(&canonical, v);
        }
        assert_ne!(a[0], b[0]);
        // Undeclared, the ordinary string stand-ins.
        assert_eq!(a[1], Bson::String(" Sx1a ".into()));
    }

    #[test]
    fn stores_verbatim_only_where_no_value_can_fail() {
        let col = |t: &str| Column::new("c", t, false);
        let text = || Bson::String("x".into());
        assert!(stores_verbatim(&Bson::Int32(1), &col("int4")));
        assert!(stores_verbatim(&Bson::Int64(1), &col("int8")));
        assert!(stores_verbatim(&Bson::Double(1.0), &col("float8")));
        assert!(stores_verbatim(&text(), &col("text")));
        assert!(stores_verbatim(&text(), &col("uuid")));
        // A narrower range, a conversion, a parse.
        assert!(!stores_verbatim(&Bson::Int32(1), &col("int2")));
        assert_eq!(
            store_check(&Bson::Int32(1), &col("int2")),
            Some(StoreCheck::Int16)
        );
        assert!(StoreCheck::Int16.passes(&Bson::Int32(32767)));
        assert!(!StoreCheck::Int16.passes(&Bson::Int32(32768)));
        assert!(!StoreCheck::Int16.passes(&Bson::Int64(1)));
        let mut vc = col("varchar");
        assert!(stores_verbatim(&text(), &vc));
        vc.typmod = 4 + 3;
        assert_eq!(store_check(&text(), &vc), Some(StoreCheck::MaxChars(3)));
        // Characters, not bytes, as `varchar_input` counts them.
        assert!(StoreCheck::MaxChars(3).passes(&Bson::String("\u{e9}t\u{e9}".into())));
        assert!(!StoreCheck::MaxChars(3).passes(&Bson::String("abc ".into())));
        assert!(!StoreCheck::MaxChars(3).passes(&Bson::Int32(1)));
        assert!(!stores_verbatim(&Bson::Int32(1), &col("int8")));
        assert!(!stores_verbatim(&Bson::Int64(1), &col("int4")));
        assert!(!stores_verbatim(&Bson::Double(1.0), &col("float4")));
        assert!(!stores_verbatim(&text(), &col("date")));
        assert!(!stores_verbatim(&Bson::Boolean(true), &col("bool")));
        // A declared width, and a domain / enum / generated column.
        let mut wide = col("text");
        wide.typmod = 12;
        assert!(!stores_verbatim(&text(), &wide));
        let mut domain = col("text");
        domain.extra.insert("domain_type", "d");
        assert!(!stores_verbatim(&text(), &domain));
    }

    #[test]
    fn stored_stand_ins_are_top_level_fields_only() {
        let a = [Bson::Int32(23_011)];
        let mut row = Document::new();
        row.insert("_id", Bson::Int32(23_011));
        row.insert("arr", Bson::Array(vec![Bson::Int32(23_011)]));
        let mut hits = [false];
        sub_fields(&mut row, &a, &[Bson::Int32(5)], &mut hits);
        assert_eq!(row.get("_id"), Some(&Bson::Int32(5)));
        assert_eq!(
            row.get("arr"),
            Some(&Bson::Array(vec![Bson::Int32(23_011)]))
        );
        assert!(hits[0]);
    }
}
