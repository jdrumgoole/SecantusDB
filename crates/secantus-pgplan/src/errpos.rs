//! The `P` (position) field of an error: the 1-based character offset of the
//! token PostgreSQL's error cursor points at (`LINE 1: select nocol ...`
//! with a caret under `nocol`).
//!
//! PostgreSQL knows the token from the parse tree node the error is about.
//! A raising site here that has the node records its location
//! (`set_error_location`); otherwise the token is found in the statement's
//! own tokens from what the message names -- the column, the function, the
//! literal -- which is the same token PostgreSQL points at whenever the name
//! occurs once, and its first mention otherwise.

use super::*;

struct Tok<'a> {
    start: usize,
    text: &'a str,
    /// An escape-string literal with an escape: the plain literal its
    /// value spells (`E'a\\tb'` as `'a<tab>b'`).
    decoded: Option<String>,
}

/// The plain literal an escape-string literal's body (`a\\tb`, between
/// `E'` and `'`) reads as, its escapes decoded as the scanner decodes them
/// (`scan.l`'s `xe` rules): `\b \f \n \r \t`, octal `\ooo`, hex `\xhh`,
/// `\uXXXX`, `\UXXXXXXXX`, any other `\c` as `c`, and `''` as `'`.
/// `None` when an escape names no character.
fn decode_escape_literal(body: &str) -> Option<String> {
    let mut out = String::with_capacity(body.len());
    let mut it = body.chars().peekable();
    let take = |it: &mut std::iter::Peekable<std::str::Chars>, n: usize, radix: u32| {
        let mut v = 0u32;
        let mut k = 0;
        while k < n {
            match it.peek().and_then(|c| c.to_digit(radix)) {
                Some(d) => {
                    v = v * radix + d;
                    it.next();
                    k += 1;
                }
                None => break,
            }
        }
        (k > 0).then_some(v)
    };
    while let Some(c) = it.next() {
        match c {
            '\'' => {
                it.next_if_eq(&'\'');
                out.push('\'');
            }
            '\\' => match it.next()? {
                'b' => out.push('\x08'),
                'f' => out.push('\x0c'),
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                d @ '0'..='7' => {
                    let mut v = d as u32 - '0' as u32;
                    for _ in 0..2 {
                        match it.peek().and_then(|c| c.to_digit(8)) {
                            Some(x) => {
                                v = v * 8 + x;
                                it.next();
                            }
                            None => break,
                        }
                    }
                    out.push(char::from_u32(v)?);
                }
                'x' => out.push(char::from_u32(take(&mut it, 2, 16)?)?),
                'u' => out.push(char::from_u32(take(&mut it, 4, 16)?)?),
                'U' => out.push(char::from_u32(take(&mut it, 8, 16)?)?),
                other => out.push(other),
            },
            c => out.push(c),
        }
    }
    Some(out)
}

fn unquote_ident(text: &str) -> String {
    match text.strip_prefix('"').and_then(|t| t.strip_suffix('"')) {
        Some(inner) => inner.replace("\"\"", "\""),
        None => text.to_ascii_lowercase(),
    }
}

fn quoted_between<'a>(m: &'a str, prefix: &str) -> Option<&'a str> {
    let rest = m.strip_prefix(prefix)?;
    let rest = rest.strip_prefix('"')?;
    rest.split_once('"').map(|(name, _)| name)
}

/// The string literal a `regprocedure` / `regoperator` cast reads
/// (`'abs(int'::regprocedure`), whose input errors are reported at it.
fn reg_literal(toks: &[Tok]) -> Option<usize> {
    toks.windows(3)
        .find(|w| {
            w[0].text.starts_with('\'')
                && w[1].text == "::"
                && ["regprocedure", "regoperator"]
                    .iter()
                    .any(|k| w[2].text.eq_ignore_ascii_case(k))
        })
        .map(|w| w[0].start)
}

/// The literal an input error's value came from when it is not the whole
/// literal: a dollar-quoted one spelled exactly so (`$$${1}$$`), or the one
/// string literal among whose array or record elements it is
/// (`array_append('{1.5}', 2)` is 22P02 for `"1.5"` at `'{1.5}'`). `None`
/// when no literal, or more than one, holds it.
fn element_literal(toks: &[Tok], value: &str) -> Option<usize> {
    if let Some(i) = toks.iter().position(|t| {
        t.text.starts_with('$')
            && t.text.len() > 2
            && t.text[1..].find('$').is_some_and(|end| {
                let tag = &t.text[..end + 2];
                t.text.len() >= 2 * tag.len()
                    && t.text.ends_with(tag)
                    && &t.text[tag.len()..t.text.len() - tag.len()] == value
            })
    }) {
        return Some(i);
    }
    // An `int2vector` / `oidvector` input error quotes the input from the
    // failing number to its end (`'1 x 2'` is 22P02 for `"x 2"`), or from
    // just after the last number `oidvectorin` read (`'1x'` is for `"x"`).
    let vector_tail = |e: &str| {
        e.strip_suffix(value).is_some_and(|head| {
            head.is_empty()
                || head.ends_with(|c: char| c.is_ascii_digit() || " \t\n\x0b\x0c\r".contains(c))
        })
    };
    let holds = |t: &Tok| -> bool {
        let Some(body) = t.text.strip_prefix('\'').and_then(|r| r.strip_suffix('\'')) else {
            return false;
        };
        let body = body.replace("''", "'");
        let inner = body.trim();
        let inner = match (inner.chars().next(), inner.chars().last()) {
            (Some('{'), Some('}')) | (Some('('), Some(')')) => &inner[1..inner.len() - 1],
            _ => return false,
        };
        // An `int2vector` / `oidvector` element's input error names the rest
        // of the element (`'{"1 x 2"}'::int2vector[]` is 22P02 for `"x 2"`,
        // at the literal).
        inner.split([',', '{', '}', '(', ')']).any(|e| {
            let e = e.trim().trim_matches('"');
            e == value || vector_tail(e)
        })
    };
    // A literal cast to a vector type itself (`'1 x 2'::int2vector`).
    if let Some(i) = toks.windows(3).position(|w| {
        w[1].text == "::"
            && crate::vectors::is_vector(&w[2].text.to_ascii_lowercase())
            && w[0]
                .decoded
                .as_deref()
                .unwrap_or(w[0].text)
                .strip_prefix('\'')
                .and_then(|r| r.strip_suffix('\''))
                .is_some_and(|body| vector_tail(&body.replace("''", "'")))
    }) {
        return Some(i);
    }
    let mut hits = toks.iter().enumerate().filter(|(_, t)| holds(t));
    let (i, _) = hits.next()?;
    hits.next().is_none().then_some(i)
}

/// The token of the literal an input function read `value` from, or `None`
/// when no literal holds it or it reached the function as a text value.
fn input_literal(sql: &str, toks: &[Tok], value: &str) -> Option<usize> {
    let lit = format!("'{}'", value.replace('\'', "''"));
    let i = toks
        .iter()
        .position(|t| t.text == lit || t.decoded.as_deref() == Some(lit.as_str()))
        .or_else(|| element_literal(toks, value))?;
    read_while_parsing(sql, toks, i).then(|| toks[i].start)
}

/// Whether the literal `toks[i]` is read by its target's input function
/// while the statement is parsed, under the literal's parser error position
/// -- rather than as a text value at execution, where there is none.
fn read_while_parsing(sql: &str, toks: &[Tok], i: usize) -> bool {
    // A literal cast to a string type first is a text VALUE when the
    // target's input function reads it, at execution, where there is
    // no position (`int8('x'::text)`, measured on 15.19).
    let string_type = |t: &str| {
        ["text", "varchar", "name", "bpchar"]
            .iter()
            .any(|k| t.eq_ignore_ascii_case(k))
    };
    if toks.get(i + 1).is_some_and(|t| t.text == "::")
        && toks.get(i + 2).is_some_and(|t| string_type(t.text))
        && !toks.get(i + 3).is_some_and(|t| t.text.starts_with('['))
    {
        return false;
    }
    if resolved_to_text(sql, toks[i].start) {
        return false;
    }
    // The argument of an input function called by name (`int4in('x')`) is
    // read when the call runs, where there is no position (15.19, RP-953).
    !(i >= 2
        && toks[i - 1].text == "("
        && crate::builtin_alias::is_input_function(&unquote_ident(toks[i - 2].text)))
}

/// The string a literal token spells: `'...'` (its `''` as `'`), an escape
/// literal by what it decodes to, or a dollar-quoted body.
fn literal_value(t: &Tok) -> Option<String> {
    let quoted = t.decoded.as_deref().unwrap_or(t.text);
    if let Some(body) = quoted.strip_prefix('\'').and_then(|r| r.strip_suffix('\'')) {
        return Some(body.replace("''", "'"));
    }
    let end = t.text.strip_prefix('$')?.find('$')?;
    let tag = &t.text[..end + 2];
    (t.text.len() >= 2 * tag.len() && t.text.ends_with(tag))
        .then(|| t.text[tag.len()..t.text.len() - tag.len()].to_string())
}

/// The literal `jsonb_in` / `json_in` refused, found as [`jsonpath_literal`]
/// finds a path: the message quotes none of the input, so the literal is the
/// one whose read as json fails with this very error (DETAIL included). An
/// untyped literal a jsonb parameter or operand takes is read while parsing,
/// at the literal (`select '{}'::jsonb @> 'x'` is 22P02 at 23, and
/// `jsonb_path_query('{}', '$', 'x')` at 39, on 15.20).
fn json_literal(sql: &str, toks: &[Tok], sqlstate: &str, message: &str) -> Option<usize> {
    let first = message.split('\n').next().unwrap_or("");
    let json_message = match sqlstate {
        "22P02" => first == "invalid input syntax for type json",
        "22P05" => first == "unsupported Unicode escape sequence",
        _ => false,
    };
    if !json_message {
        return None;
    }
    let i = toks.iter().position(|t| {
        let Some(value) = literal_value(t) else {
            return false;
        };
        let Err(e) = crate::json::parse(&value) else {
            return false;
        };
        let text = crate::json_input_error(&value, true, e).to_string();
        text == message || (!message.contains('\n') && text.split('\n').next() == Some(first))
    })?;
    read_while_parsing(sql, toks, i).then(|| toks[i].start)
}

/// The literal `jsonpath_in` refused: an error `jsonpath_in` raises quotes
/// none of its input (`syntax error at or near "?" of jsonpath input`), so
/// the literal is the one whose read as a jsonpath fails with this very
/// error. An untyped literal a jsonpath parameter or operand takes is read
/// while the statement is parsed, under the literal's parser error position
/// (`jsonb_path_query('{}', '$ ?? x')` and `'{}'::jsonb @? '$ ?? x'` point at
/// the path on 15.20, RP-1236); a value of another type cast to jsonpath at
/// execution (`'$ ?? x'::text::jsonpath`) has none.
fn jsonpath_literal(sql: &str, toks: &[Tok], sqlstate: &str, message: &str) -> Option<usize> {
    // The classes `jsonpath_in` raises with a message that does not quote
    // its input (a 22P02 that does is found by its value).
    if !matches!(sqlstate, "42601" | "2201B" | "0A000") {
        return None;
    }
    let first = |s: &str| s.split('\n').next().unwrap_or("").to_string();
    let i = toks.iter().position(|t| {
        let Some(value) = literal_value(t) else {
            return false;
        };
        let Err(e) = crate::jsonpath::parse(&value) else {
            return false;
        };
        let text = e.to_string();
        e.sqlstate() == sqlstate
            && (text == message || (!message.contains('\n') && first(&text) == message))
    })?;
    read_while_parsing(sql, toks, i).then(|| toks[i].start)
}

/// Whether the literal at byte `start` is an arm of a CASE, COALESCE,
/// GREATEST or LEAST whose every arm is an untyped literal or NULL.
/// `select_common_type` resolves such arms to `text`, and the cast over the
/// expression reads that text at execution, where there is no position
/// (`(case when k = 1 then 'x' else '5' end)::int` on 15.19, RP-746). One
/// typed arm makes the literal coerced to it while parsing, at the literal.
fn resolved_to_text(sql: &str, start: usize) -> bool {
    use pg_query::protobuf::a_const::Val;
    use pg_query::NodeRef;
    let Ok(tree) = pg_query::parse(sql) else {
        return false;
    };
    let untyped = |n: &pg_query::protobuf::Node| {
        matches!(n.node.as_ref(), Some(N::AConst(c))
            if c.isnull || matches!(c.val, Some(Val::Sval(_))))
    };
    let at = |n: &pg_query::protobuf::Node| {
        matches!(n.node.as_ref(), Some(N::AConst(c))
            if usize::try_from(c.location).is_ok_and(|l| l == start))
    };
    tree.protobuf.nodes().iter().any(|(n, _, _, _)| {
        let arms: Vec<&pg_query::protobuf::Node> = match n {
            NodeRef::CaseExpr(c) => c
                .args
                .iter()
                .filter_map(|w| match w.node.as_ref() {
                    Some(N::CaseWhen(w)) => w.result.as_deref(),
                    _ => None,
                })
                .chain(c.defresult.as_deref())
                .collect(),
            NodeRef::CoalesceExpr(c) => c.args.iter().collect(),
            NodeRef::MinMaxExpr(m) => m.args.iter().collect(),
            _ => return false,
        };
        arms.iter().any(|a| at(a)) && arms.iter().all(|a| untyped(a))
    })
}

/// `ALTER TABLE | INDEX | VIEW | SEQUENCE | MATERIALIZED VIEW | FOREIGN
/// TABLE | TYPE` (a composite's attributes are altered as a table's
/// columns are), whose missing relation PostgreSQL reports without a position.
fn alter_finds_relation_by_name(sql: &str) -> bool {
    let head: String = sql
        .split_whitespace()
        .take(2)
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    matches!(
        head.as_str(),
        "alter table"
            | "alter index"
            | "alter view"
            | "alter sequence"
            | "alter materialized"
            | "alter foreign"
            | "alter type"
    )
}

/// Does the statement find the relation `name`, which is missing, by name
/// and outside any query (`RangeVarGetRelid`, `relation_openrv`, with no
/// parse state)? PostgreSQL then reports it without a position. A query
/// `COPY` reads and `CREATE TABLE`'s LIKE do have one, as does a literal an
/// expression reads as a `regclass` (`default nextval('nosuch')`); a
/// policy's expressions do not, their parse state having no source text.
pub fn relation_found_by_name(sql: &str, name: &str) -> bool {
    use pg_query::protobuf::RangeVar;
    if alter_finds_relation_by_name(sql) {
        return true;
    }
    // A large query is not parsed again only to place its error.
    let query = ["select", "insert", "update", "delete", "merge", "with"];
    if sql
        .split_whitespace()
        .next()
        .is_none_or(|w| query.iter().any(|q| w.eq_ignore_ascii_case(q)))
    {
        return false;
    }
    let Ok(tree) = pg_query::parse(sql) else {
        return false;
    };
    let Some(node) = tree
        .protobuf
        .stmts
        .first()
        .and_then(|s| s.stmt.as_ref())
        .and_then(|s| s.node.as_ref())
    else {
        return false;
    };
    let bare = name.rsplit('.').next().unwrap_or(name);
    let named = |r: Option<&RangeVar>| r.is_some_and(|r| r.relname == bare);
    let any_named = |l: &[pg_query::protobuf::Node]| {
        l.iter()
            .any(|n| matches!(n.node.as_ref(), Some(N::RangeVar(r)) if named(Some(r))))
    };
    let in_a_literal = || sql.contains(&format!("'{name}'"));
    match node {
        N::TruncateStmt(_)
        | N::LockStmt(_)
        | N::GrantStmt(_)
        | N::ReindexStmt(_)
        | N::VacuumStmt(_)
        | N::ClusterStmt(_)
        | N::RefreshMatViewStmt(_)
        | N::CommentStmt(_)
        | N::DropStmt(_)
        | N::RenameStmt(_)
        | N::CreatePolicyStmt(_)
        | N::AlterPolicyStmt(_) => true,
        N::CopyStmt(c) => named(c.relation.as_ref()),
        N::IndexStmt(i) => named(i.relation.as_ref()),
        N::CreateTrigStmt(t) => named(t.relation.as_ref()) || named(t.constrrel.as_ref()),
        N::RuleStmt(r) => named(r.relation.as_ref()),
        N::CreateStatsStmt(s) => any_named(&s.relations),
        N::CreatePublicationStmt(_) | N::AlterPublicationStmt(_) => !in_a_literal(),
        // LIKE's relation is found first, then INHERITS' and PARTITION OF's,
        // then those the expressions read, and REFERENCES' last.
        N::CreateStmt(c) => {
            let like = c.table_elts.iter().any(|e| {
                matches!(e.node.as_ref(), Some(N::TableLikeClause(l)) if named(l.relation.as_ref()))
            });
            !like && (any_named(&c.inh_relations) || !in_a_literal())
        }
        _ => false,
    }
}

/// Is `message` CREATE FUNCTION / PROCEDURE's 42704 for a type its own
/// signature names? `interpret_function_parameter_list` and
/// `compute_return_type` look those up by name, outside any expression,
/// and report no position (RP-566): `type t does not exist` for a
/// parameter, `type "t" does not exist` for the result, the name as
/// `TypeNameToString` writes it. A body's errors are placed where they
/// were raised.
fn names_a_signature_type(sql: &str, message: &str) -> bool {
    let Some(missing) = message
        .strip_prefix("type ")
        .and_then(|m| m.strip_suffix(" does not exist"))
    else {
        return false;
    };
    let head: Vec<String> = sql
        .split_whitespace()
        .take(4)
        .map(str::to_ascii_lowercase)
        .collect();
    let routine = |w: Option<&String>| w.is_some_and(|w| w == "function" || w == "procedure");
    if head.first().map(String::as_str) != Some("create")
        || !(routine(head.get(1)) || routine(head.get(3)))
    {
        return false;
    }
    let Ok(tree) = pg_query::parse(sql) else {
        return false;
    };
    let Some(N::CreateFunctionStmt(f)) = tree
        .protobuf
        .stmts
        .first()
        .and_then(|s| s.stmt.as_ref())
        .and_then(|s| s.node.as_ref())
    else {
        return false;
    };
    let written = |tn: &pg_query::protobuf::TypeName| {
        let mut t = tn
            .names
            .iter()
            .filter_map(|n| match n.node.as_ref()? {
                N::String(s) => Some(s.sval.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join(".");
        if !tn.array_bounds.is_empty() {
            t.push_str("[]");
        }
        t
    };
    let parameters = f.parameters.iter().filter_map(|p| match p.node.as_ref()? {
        N::FunctionParameter(fp) => fp.arg_type.as_ref(),
        _ => None,
    });
    let mut parameters = parameters;
    parameters.any(|tn| written(tn) == missing)
        || f.return_type
            .as_ref()
            .is_some_and(|tn| format!("\"{}\"", written(tn)) == missing)
}

/// Is this one of the errors `transformFromClauseItem` raises while it
/// matches a JOIN's USING (or NATURAL) column names against its two sides?
/// It works on the names alone and calls no `parser_errposition`, so a
/// missing (42703), ambiguous (42702) or repeated (42701) column has no
/// position (PostgreSQL 15.19, RP-481).
fn is_using_clause_error(sqlstate: &str, message: &str) -> bool {
    let m = message.split('\n').next().unwrap_or("");
    let Some(rest) = m.strip_prefix(match sqlstate {
        "42703" => "column \"",
        "42702" => "common column name \"",
        "42701" => "column name \"",
        _ => return false,
    }) else {
        return false;
    };
    let tail = match sqlstate {
        "42703" => [
            "\" specified in USING clause does not exist in left table",
            "\" specified in USING clause does not exist in right table",
        ],
        "42702" => [
            "\" appears more than once in left table",
            "\" appears more than once in right table",
        ],
        _ => [
            "\" appears more than once in USING clause",
            "\" appears more than once in USING clause",
        ],
    };
    tail.iter().any(|t| rest.ends_with(t))
}

/// The position in `sql` of an error with this SQLSTATE and primary
/// message, when it can be found.
pub fn error_position(sql: &str, sqlstate: &str, message: &str) -> Option<usize> {
    // Raised under a parse state with no source text (RP-811).
    if crate::error_unpositioned() {
        return None;
    }
    let location = take_error_location();
    // A cancelled or terminated statement has no position on PostgreSQL,
    // and looking for one in a large statement would hold the cancel's
    // answer back.
    if matches!(sqlstate, "57014" | "57P01") {
        return None;
    }
    // `CREATE CAST` / `DROP CAST` resolve their types and function by name,
    // outside any expression, and PostgreSQL reports no position for them.
    let head: String = sql
        .split_whitespace()
        .take(2)
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    if head == "create cast" || head == "drop cast" {
        return None;
    }
    if sqlstate == "42704" && names_a_signature_type(sql, message) {
        return None;
    }
    if is_using_clause_error(sqlstate, message) {
        return None;
    }
    // `ALTER TABLE | INDEX | VIEW | SEQUENCE | MATERIALIZED VIEW | FOREIGN
    // TABLE` find their relation by name, outside any expression
    // (`RangeVarGetRelidExtended`), and a missing one has no position.
    if sqlstate == "42P01" {
        let missing = quoted_between(message, "relation ");
        if missing.map_or_else(
            || alter_finds_relation_by_name(sql),
            |name| relation_found_by_name(sql, name),
        ) {
            return None;
        }
    }
    // `ALTER TYPE t ... ATTRIBUTE a`: the type and the attribute are found
    // as a relation and its column, with no position.
    if head == "alter type" && matches!(sqlstate, "42P01" | "42703" | "42701" | "42809") {
        return None;
    }
    // `CREATE TABLE t OF type (...)`: the type and its `WITH OPTIONS`
    // columns are looked up outside any expression, with no position.
    if head == "create table" && matches!(sqlstate, "42704" | "42703" | "42809") {
        let words: Vec<String> = sql
            .split_whitespace()
            .take(7)
            .map(str::to_ascii_lowercase)
            .collect();
        if words.get(3).is_some_and(|w| w == "of") || words.get(6).is_some_and(|w| w == "of") {
            return None;
        }
    }
    // An unterminated string, identifier or comment runs to the end of the
    // text, which then has no tokens to look among: the message quotes it
    // from where it opens.
    if sqlstate == "42601" {
        let m = message.split('\n').next().unwrap_or("");
        if let Some(rest) = m.strip_prefix("unterminated ") {
            let near = rest
                .split_once(" at or near \"")
                .and_then(|(_, n)| n.strip_suffix('"'))?;
            let start = sql.len().checked_sub(near.len())?;
            return (sql.get(start..) == Some(near)).then(|| sql[..start].chars().count() + 1);
        }
    }
    let scanned = pg_query::scan(sql).ok()?;
    let toks: Vec<Tok> = scanned
        .tokens
        .iter()
        .filter_map(|t| {
            let (s, e) = (t.start as usize, t.end as usize);
            let text = sql.get(s..e)?;
            // An escape literal is matched as the plain literal it spells
            // when it has no escapes (`E'x'` is `'x'`), still positioned at
            // its `E`: under `standard_conforming_strings = off` every
            // plain literal reaches here rewritten as one
            // (`escape_strings`), and the `E` maps back to its quote.
            let decoded = text
                .get(..2)
                .filter(|p| p.eq_ignore_ascii_case("E'") && text.contains('\\'))
                .and_then(|_| decode_escape_literal(text.get(2..text.len().checked_sub(1)?)?))
                .map(|v| format!("'{}'", v.replace('\'', "''")));
            let text = match text.get(..2) {
                Some("E'" | "e'") => &text[1..],
                _ => text,
            };
            Some(Tok {
                start: s,
                text,
                decoded,
            })
        })
        .collect();
    let pos = |start: usize| Some(sql.get(..start)?.chars().count() + 1);
    if let Some(loc) = location.and_then(|l| usize::try_from(l).ok()) {
        if toks.iter().any(|t| t.start == loc) {
            return pos(loc);
        }
    }
    let ident_at = |name: &str| toks.iter().position(|t| unquote_ident(t.text) == name);
    if let Some(at) = jsonpath_literal(sql, &toks, sqlstate, message)
        .or_else(|| json_literal(sql, &toks, sqlstate, message))
    {
        return pos(at);
    }
    let m = message.split('\n').next().unwrap_or("");
    // A statistics type's input function refuses its literal, there.
    if sqlstate == "0A000" && m.starts_with("cannot accept a value of type ") {
        let lit = toks.iter().find(|t| t.text.starts_with('\''))?;
        return pos(lit.start);
    }
    // A set operation whose column types cannot be unified points at the
    // RIGHT arm's expression (`select null::text union select 1`, under `1`),
    // in a plain query and in the query an `INSERT ... SELECT` writes
    // (PostgreSQL 15.19: `insert into tct(c) select (1,'x')::ctp union
    // select row(2,'y')` is 42804 at the `row`, RP-1050). The executor
    // records the column pair's own location (RP-1087), which the check
    // above answers; this guess is for a column whose location it did not
    // know (an expression `set_op_locations` does not locate).
    if sqlstate == "42804" && m.contains(" types ") && m.ends_with("cannot be matched") {
        let tree = pg_query::parse(sql).ok()?;
        let mut stmt = tree.protobuf.stmts.first()?.stmt.as_deref()?;
        if let Some(N::InsertStmt(ins)) = stmt.node.as_ref() {
            stmt = ins.select_stmt.as_deref()?;
        }
        let Some(N::SelectStmt(sel)) = stmt.node.as_ref() else {
            return None;
        };
        let right = sel.rarg.as_deref()?;
        let loc = right
            .target_list
            .first()
            .and_then(|t| match t.node.as_ref() {
                Some(N::ResTarget(rt)) => rt.val.as_deref().and_then(crate::expr_location),
                _ => None,
            })?;
        return pos(usize::try_from(loc).ok()?);
    }
    match sqlstate {
        // `could not identify column "b" in record data type`: PostgreSQL
        // points at the record, the `c` of `(c).b` -- and the function name
        // of `(json_each(j)).b` (PostgreSQL 15.19: position 9 of `select
        // (jsonb_each('{"a":1}')).nosuch`, and of `(f()).nosuch` over a
        // function of a composite type, `column "nosuch" not found in data
        // type t`). Any other expression is located by its own node (a
        // cast at its `::`), which this does not try.
        "42703"
            if m.starts_with("could not identify column ")
                || (m.starts_with("column \"") && m.contains("\" not found in data type ")) =>
        {
            let field = m
                .strip_prefix("could not identify column \"")
                .or_else(|| m.strip_prefix("column \""))?
                .split('"')
                .next()?;
            let i = toks.iter().enumerate().position(|(i, t)| {
                unquote_ident(t.text) == field
                    && i >= 4
                    && toks[i - 1].text == "."
                    && toks[i - 2].text == ")"
            })?;
            let mut depth = 0usize;
            let open = (0..i - 1).rev().find(|&j| {
                match toks[j].text {
                    ")" => depth += 1,
                    "(" => depth -= 1,
                    _ => {}
                }
                depth == 0
            })?;
            // The record expression is `toks[open + 1 .. i - 2]`.
            let inner = &toks[open + 1..i - 2];
            let mut depth = 0usize;
            let mut top_cast = None;
            let mut closes_first_call = None;
            for (j, t) in inner.iter().enumerate() {
                match t.text {
                    "(" => depth += 1,
                    ")" => {
                        depth -= 1;
                        if depth == 0 && closes_first_call.is_none() {
                            closes_first_call = Some(j);
                        }
                    }
                    "::" if depth == 0 => top_cast = Some(t.start),
                    _ => {}
                }
            }
            // A cast is located at its (outermost, last) `::`.
            if let Some(at) = top_cast {
                return pos(at);
            }
            // A name (`c`, `t.c`), or a call `f(...)` filling the parentheses.
            let name = inner
                .iter()
                .enumerate()
                .all(|(j, t)| (j % 2 == 1) == (t.text == "."));
            let call = inner.get(1).is_some_and(|t| t.text == "(")
                && closes_first_call == Some(inner.len() - 1);
            if !(name || call) {
                return None;
            }
            pos(inner.first()?.start)
        }
        // `there is no parameter $2`: at its first `$2` (15.19: position 22
        // of `select 1 fetch first $1 rows only`).
        "42P02" if m.starts_with("there is no parameter ") => {
            let n = m.strip_prefix("there is no parameter ")?;
            pos(toks.iter().find(|t| t.text == n)?.start)
        }
        // `ORDER BY position 5 is not in select list`: at the number.
        "42P10" if m.ends_with(" is not in select list") => {
            let (clause, rest) = m.split_once(" position ")?;
            let n = rest.split(' ').next()?;
            // `ORDER BY`, `GROUP BY`, `DISTINCT ON`.
            let words: Vec<&str> = clause.split(' ').collect();
            let i = toks.windows(words.len()).position(|w| {
                w.iter()
                    .zip(&words)
                    .all(|(t, k)| t.text.eq_ignore_ascii_case(k))
            });
            // The number among the clause's items: the first token equal to it
            // after the clause keyword.
            let from = i.map_or(0, |i| i + words.len());
            pos(toks.iter().skip(from).find(|t| t.text == n)?.start)
        }
        // `invalid reference to FROM-clause entry for table "t"`: at `t.`.
        "42P01" if m.starts_with("invalid reference to FROM-clause entry") => {
            let name = quoted_between(m, "invalid reference to FROM-clause entry for table ")?;
            let i = toks.iter().enumerate().position(|(i, t)| {
                unquote_ident(t.text) == name && toks.get(i + 1).is_some_and(|n| n.text == ".")
            })?;
            pos(toks[i].start)
        }
        "42703" | "42803" => {
            // `column "x" does not exist`, or `column t.x does not exist`:
            // a qualified reference points at its qualifier. And `column "x"
            // must appear in the GROUP BY clause ...`: its first mention.
            // And `subquery uses ungrouped column "t.x" from outer query`.
            if sqlstate == "42803"
                && !m.contains(" must appear in the GROUP BY clause")
                && !m.starts_with("subquery uses ungrouped column ")
            {
                return None;
            }
            let name = quoted_between(m, "column ")
                .or_else(|| quoted_between(m, "subquery uses ungrouped column "))
                .map(str::to_string)
                .or_else(|| {
                    m.strip_prefix("column ")?
                        .strip_suffix(" does not exist")
                        .map(str::to_string)
                })?;
            let parts: Vec<&str> = name.split('.').collect();
            let last = parts.last()?;
            let qualified = toks.iter().enumerate().position(|(i, t)| {
                unquote_ident(t.text) == *last
                    && (parts.len() == 1
                        || (i >= 2
                            && toks[i - 1].text == "."
                            && unquote_ident(toks[i - 2].text) == parts[parts.len() - 2]))
            });
            // `(t).x`, a field of t's whole row, is t's column x
            // (`ParseComplexProjection`), referenced where `t` is (RP-532).
            let projected = toks.windows(5).position(|w| {
                parts.len() == 2
                    && w[0].text == "("
                    && unquote_ident(w[1].text) == parts[0]
                    && w[2].text == ")"
                    && w[3].text == "."
                    && unquote_ident(w[4].text) == *last
            });
            match (qualified, projected) {
                (Some(i), _) => pos(toks[if parts.len() > 1 { i - 2 } else { i }].start),
                (None, Some(i)) => pos(toks[i + 1].start),
                // An ungrouped column is NAMED qualified (`t.a`) however it
                // was written: a bare mention is the one PostgreSQL means.
                (None, None) if sqlstate == "42803" => {
                    pos(toks.iter().find(|t| unquote_ident(t.text) == *last)?.start)
                }
                (None, None) => None,
            }
        }
        "42P01" => {
            let relation = quoted_between(m, "relation ");
            // At the name's first part, where its `RangeVar` is.
            if let Some(at) = relation
                .filter(|r| r.contains('.'))
                .and_then(|r| crate::identifier_position(sql, r))
            {
                return Some(at);
            }
            let full =
                relation.or_else(|| quoted_between(m, "missing FROM-clause entry for table "))?;
            let name = full.rsplit('.').next()?;
            match ident_at(name) {
                Some(i) => pos(toks[i].start),
                // A relation named by a string (`'t'::regclass`): at the
                // literal.
                None => {
                    let quoted = format!("'{}'", full.replace('\'', "''"));
                    pos(toks.iter().find(|t| t.text == quoted)?.start)
                }
            }
        }
        // `CALL nosuch.p()`: at the schema, the name's first part.
        "3F000"
            if m.starts_with("schema ")
                && toks
                    .first()
                    .is_some_and(|t| t.text.eq_ignore_ascii_case("call")) =>
        {
            let name = m.split_once('"')?.1.split_once('"')?.0;
            let i = toks.iter().enumerate().position(|(i, t)| {
                unquote_ident(t.text) == name && toks.get(i + 1).is_some_and(|n| n.text == ".")
            })?;
            pos(toks[i].start)
        }
        // An object a `reg*` type's input reads from a string
        // (`'nope'::regconfig`, `to_tsvector('nope', ...)`, `'x'::regrole`,
        // `'s'::regnamespace`): at the literal, as on PostgreSQL 15.19.
        "42704" | "3F000"
            if [
                "text search configuration ",
                "text search dictionary ",
                "role ",
                "schema ",
                "collation ",
            ]
            .iter()
            .any(|p| m.starts_with(p)) =>
        {
            let name = m.split_once('"')?.1.split_once('"')?.0;
            let lit = format!("'{}'", name.replace('\'', "''"));
            // A schema named first in a `'s.t'::regtype` literal, a
            // `'s.f(int)'::regprocedure` one (RP-1401) or a `'s.f'::regproc`
            // one (RP-1957).
            if m.starts_with("schema ") {
                if let Some(i) = toks.windows(3).position(|w| {
                    w[1].text == "::"
                        && ["regtype", "regprocedure", "regproc"]
                            .iter()
                            .any(|k| w[2].text.eq_ignore_ascii_case(k))
                        && w[0].text.starts_with('\'')
                        && w[0].text[1..].trim_start_matches('"').starts_with(name)
                }) {
                    return pos(toks[i].start);
                }
            }
            let i = toks.iter().position(|t| t.text == lit)?;
            // `schema_to_xml('nope', ...)` takes a `name`, not a
            // regnamespace: the lookup is the function's own, with no
            // position (15.19).
            if i >= 2
                && toks[i - 1].text == "("
                && unquote_ident(toks[i - 2].text).starts_with("schema_to_xml")
            {
                return None;
            }
            pos(toks[i].start)
        }
        "42704" => {
            let full = quoted_between(m, "type ")?;
            let name = full.rsplit('.').next()?.trim_end_matches("[]");
            // A type read from a string (`'nosuch'::regtype`): at the
            // literal.
            let lit = format!("'{}'", full.replace('\'', "''"));
            if let Some(i) = toks.windows(3).position(|w| {
                (w[0].text == lit || regtype_literal_names(w[0].text, full))
                    && w[1].text == "::"
                    && w[2].text.eq_ignore_ascii_case("regtype")
            }) {
                return pos(toks[i].start);
            }
            let i = ident_at(name)?;
            // A qualified name (`public.nosuch`): at its first part, as
            // PostgreSQL places it.
            let i = if i >= 2 && toks[i - 1].text == "." {
                i - 2
            } else {
                i
            };
            pos(toks[i].start)
        }
        // A procedure called in an expression: at its name.
        "42809" if m.ends_with(" is a procedure") => {
            let name = m.split('(').next()?.rsplit('.').next()?;
            let i = toks.iter().enumerate().position(|(i, t)| {
                unquote_ident(t.text) == name && toks.get(i + 1).is_some_and(|n| n.text == "(")
            })?;
            // A qualified name: at its schema.
            let i = if i >= 2 && toks[i - 1].text == "." {
                i - 2
            } else {
                i
            };
            pos(toks[i].start)
        }
        // `CALL f()` over a FUNCTION, or over overloads none of which is
        // best: at the name, as a missing procedure.
        "42809" | "42725"
            if m.ends_with(" is not a procedure")
                || (m.starts_with("procedure ") && m.ends_with(" is not unique")) =>
        {
            if !toks
                .first()
                .is_some_and(|t| t.text.eq_ignore_ascii_case("call"))
            {
                return None;
            }
            let name = m.strip_prefix("procedure ").unwrap_or(m);
            let name = name.split('(').next()?.rsplit('.').next()?;
            let i = toks.iter().enumerate().position(|(i, t)| {
                unquote_ident(t.text) == name && toks.get(i + 1).is_some_and(|n| n.text == "(")
            })?;
            // A qualified name: at its schema.
            let i = if i >= 2 && toks[i - 1].text == "." {
                i - 2
            } else {
                i
            };
            pos(toks[i].start)
        }
        // A name read from a string by a `reg*` type's input
        // (`'+'::regoper`, `'f'::regproc`): at the literal.
        "42725" => {
            let name = m
                .strip_prefix("more than one operator named ")
                .map(str::to_string)
                .or_else(|| {
                    quoted_between(m, "more than one function named ").map(str::to_string)
                })?;
            let lit = format!("'{}'", name.replace('\'', "''"));
            pos(toks.iter().find(|t| t.text == lit)?.start)
        }
        "42883" => {
            let literal = |v: &str| {
                let lit = format!("'{}'", v.replace('\'', "''"));
                toks.iter().find(|t| t.text == lit).map(|t| t.start)
            };
            if let Some(at) = quoted_between(m, "function ")
                .or_else(|| m.strip_prefix("operator does not exist: "))
                .and_then(literal)
            {
                return pos(at);
            }
            if let Some(call) = m
                .strip_prefix("function ")
                .or_else(|| m.strip_prefix("procedure "))
            {
                // A function a DROP / ALTER / COMMENT / GRANT / REVOKE names
                // is looked up without a parse position (`LookupFuncWithArgs`;
                // PostgreSQL 15.19, RP-520).
                if toks.first().is_some_and(|t| {
                    ["drop", "alter", "comment", "grant", "revoke"]
                        .iter()
                        .any(|k| t.text.eq_ignore_ascii_case(k))
                }) {
                    return None;
                }
                // Nor is a trigger's `EXECUTE FUNCTION f()`.
                if toks.windows(2).any(|w| {
                    w[0].text.eq_ignore_ascii_case("execute")
                        && ["function", "procedure"]
                            .iter()
                            .any(|k| w[1].text.eq_ignore_ascii_case(k))
                }) {
                    return None;
                }
                let full = call.split('(').next()?;
                let name = full.rsplit('.').next()?;
                let i = toks.iter().enumerate().position(|(i, t)| {
                    unquote_ident(t.text) == name && toks.get(i + 1).is_some_and(|n| n.text == "(")
                })?;
                // A call named with its schema (`pg_catalog.lower(1)`) is
                // reported at the schema, where the name starts (measured).
                let mut i = i;
                for _ in 0..full.matches('.').count() {
                    if i >= 2 && toks[i - 1].text == "." {
                        i -= 2;
                    }
                }
                return pos(toks[i].start);
            }
            let rest = m.strip_prefix("operator does not exist: ")?;
            let op = rest
                .split(' ')
                .find(|w| !w.is_empty() && w.chars().all(|c| "+-*/<>=~!@#%^&|`?".contains(c)))?;
            let mut hits = toks.iter().filter(|t| t.text == op);
            let first = hits.next()?;
            hits.next().is_none().then(|| pos(first.start))?
        }
        // A date/time literal that does not read: at the literal.
        "22007" | "22008" => {
            let (_, value) = m.rsplit_once(": \"")?;
            let value = value.strip_suffix('"')?;
            let lit = format!("'{}'", value.replace('\'', "''"));
            pos(toks.iter().find(|t| t.text == lit)?.start)
        }
        // A `char(n)` field too long for a composite, read from a text
        // literal cast to the type (`'(abcd,x)'::t`): at the literal. An
        // assignment's 22001 (`insert ... values ('abcd')`) has no position.
        // A literal cast to an array of a domain over `char(n)` is read by
        // `array_in` through `domain_in`, and is placed the same way (RP-581).
        "22001" if m.starts_with("value too long for type character") => {
            let i = toks.windows(3).position(|w| {
                w[0].text.starts_with('\'')
                    && w[1].text == "::"
                    && (crate::user_composite_oid(w[2].text).is_some()
                        || crate::domains::user_domain(w[2].text).is_some())
            })?;
            pos(toks[i].start)
        }
        // `'db.s.f(int)'::regprocedure` naming another database: at the
        // literal, as its other input errors are (RP-1401).
        "0A000"
            if m.starts_with("cross-database references are not implemented: ")
                && reg_literal(&toks).is_some() =>
        {
            reg_literal(&toks).and_then(pos)
        }
        // `'(1,x)'::record`: at the literal.
        "0A000" if m == "input of anonymous composite types is not implemented" => {
            let i = toks.windows(3).position(|w| {
                w[0].text.starts_with('\'')
                    && w[1].text == "::"
                    && w[2].text.eq_ignore_ascii_case("record")
            })?;
            pos(toks[i].start)
        }
        "22P02" => {
            if matches!(
                m,
                "expected a left parenthesis" | "expected a right parenthesis"
            ) {
                return reg_literal(&toks).and_then(pos);
            }
            // `invalid input syntax for type integer: "abc"`: the literal.
            let (_, value) = m.rsplit_once(": \"")?;
            let value = value.strip_suffix('"')?;
            input_literal(sql, &toks, value).and_then(pos)
        }
        // An input function's `value "70000" is out of range for type
        // smallint`: at the literal, as its 22P02 is.
        "22003" => {
            let rest = m.strip_prefix("value \"")?;
            let (value, _) = rest.rsplit_once("\" is out of range for type ")?;
            input_literal(sql, &toks, value).and_then(pos)
        }
        // `regoperator`'s own refusals of its input: at the literal.
        "42P02" | "54023" if matches!(m, "missing argument" | "too many arguments") => {
            reg_literal(&toks).and_then(pos)
        }
        "42601" => {
            if m == "syntax error at end of input" {
                return Some(sql.trim_end().chars().count() + 1);
            }
            let near = quoted_between(m, "syntax error at or near ")?;
            // The parser stops at the first token it cannot take, and every
            // token before it was taken. So of the tokens spelled `near`, it
            // is the first whose prefix -- up to and including it -- still
            // fails AT it rather than running out of input: an earlier `,`
            // that was fine leaves its prefix merely unfinished.
            let mut candidates = toks.iter().filter(|t| t.text == near);
            let first = candidates.next()?;
            let fails_here = |t: &Tok| {
                let prefix = sql.get(..t.start + t.text.len()).unwrap_or(sql);
                matches!(pg_query::parse(prefix), Err(e)
                    if !e.to_string().contains("at end of input"))
            };
            let at = std::iter::once(first)
                .chain(candidates)
                .find(|t| fails_here(t))
                .unwrap_or(first);
            pos(at.start)
        }
        "42804" => {
            // `argument of WHERE must be type boolean`: the clause's first
            // token.
            let clause = m.strip_prefix("argument of ")?.split(' ').next()?;
            let mut hits = toks
                .iter()
                .enumerate()
                .filter(|(_, t)| t.text.eq_ignore_ascii_case(clause));
            let (i, _) = hits.next()?;
            if hits.next().is_some() {
                return None;
            }
            pos(toks.get(i + 1)?.start)
        }
        _ => None,
    }
}

/// Does the string literal `tok` read as the type name `full` (its quotes
/// gone: `'"Nosuch"'` names `Nosuch`)?
fn regtype_literal_names(tok: &str, full: &str) -> bool {
    let Some(inner) = tok.strip_prefix('\'').and_then(|t| t.strip_suffix('\'')) else {
        return false;
    };
    // Unquoted, the grammar folds it: `'MyType'` names `mytype`.
    let text = inner.replace("''", "'");
    if text.contains('"') {
        text.replace('"', "") == full
    } else {
        text.to_ascii_lowercase() == full
    }
}

#[cfg(test)]
mod escape_literal_tests {
    use super::*;

    /// RP-1236: a jsonpath error quotes none of its input, so the literal
    /// is the one whose read as a jsonpath fails alike -- at the literal
    /// when an argument or operand takes it untyped, nowhere when it is
    /// read as text first (15.20).
    #[test]
    fn a_jsonpath_error_is_at_the_literal_that_raised_it() {
        let msg = "syntax error at or near \"?\" of jsonpath input";
        let at = |sql: &str| error_position(sql, "42601", msg);
        assert_eq!(at("select 1, jsonb_path_query('{}', '$ ?? x')"), Some(34));
        assert_eq!(
            at("select 1, '{}'::jsonb @? '$.a', '{}'::jsonb @? '$ ?? x'"),
            Some(48)
        );
        assert_eq!(
            at("select 1, jsonb_path_query('{}', $p$$ ?? x$p$)"),
            Some(34)
        );
        assert_eq!(at("select 1, '$ ?? x'::text::jsonpath"), None);
        let flag = "invalid input syntax for type jsonpath\nDetail: Unrecognized flag \
                    character \"z\" in LIKE_REGEX predicate.";
        assert_eq!(
            error_position(
                "select jsonb_path_exists('{}', '$ ? (@ like_regex \"a\" flag \"y\")'), \
                 jsonb_path_exists('{}', '$ ? (@ like_regex \"a\" flag \"z\")')",
                "42601",
                flag
            ),
            Some(92)
        );
    }

    /// RP-1812: `jsonb_in`'s error names the token in DETAIL, which tells
    /// two bad literals apart.
    #[test]
    fn a_json_error_is_at_the_literal_that_raised_it() {
        let msg = "invalid input syntax for type json\nDetail: Token \"x\" is invalid.\n\
                   Context: JSON data, line 1: x";
        assert_eq!(
            error_position("select 'y' as a, '{}'::jsonb @> 'x'", "22P02", msg),
            Some(33)
        );
        assert_eq!(
            error_position("select '{}'::jsonb @> 'x'::text::jsonb", "22P02", msg),
            None
        );
    }

    /// RP-746: arms that are all untyped literals resolve to text, read by
    /// the cast at execution with no position; a typed arm coerces the
    /// literal while parsing, at the literal (15.19).
    #[test]
    fn a_literal_arm_resolved_to_text_has_no_position() {
        let msg = "invalid input syntax for type integer: \"x\"";
        for sql in [
            "select (case when k = 1 then 'x' else '5' end)::int from (values (1)) s(k)",
            "select case when random() < 2 then 'x' end::int",
            "select coalesce(null, 'x')::int",
            "select greatest('x', '5')::int",
        ] {
            assert_eq!(error_position(sql, "22P02", msg), None, "{sql}");
        }
        assert_eq!(
            error_position(
                "select case when random() > 2 then 1 else 'x' end",
                "22P02",
                msg
            ),
            Some(43)
        );
    }

    #[test]
    fn an_escaped_literal_input_error_is_placed_at_its_e() {
        let msg = "invalid input syntax for type integer: \"a\tb\"";
        assert_eq!(
            error_position("select E'a\\tb'::int4", "22P02", msg),
            Some(8)
        );
        let msg = "invalid input syntax for type smallint: \"1\t2\"";
        assert_eq!(
            error_position("select E'1\\t2'::int2vector", "22P02", msg),
            Some(8)
        );
    }

    #[test]
    fn escapes_decode_as_the_scanner_reads_them() {
        assert_eq!(
            decode_escape_literal(r"a\101\x42C\q''").as_deref(),
            Some("aABCq'")
        );
    }
}
