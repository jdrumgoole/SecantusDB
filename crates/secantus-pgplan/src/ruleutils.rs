//! `pg_get_viewdef` as PostgreSQL's `ruleutils.c` prints a view: every
//! column qualified by its relation, each literal with the type the parser
//! resolved for it, each implicit coercion written out as a cast, every
//! operator parenthesised, and the query laid out by `appendContextKeyword`'s
//! indentation rules (`get_basic_select_query`, `get_target_list`,
//! `get_from_clause`, ...), transcribed from PostgreSQL 15.
//!
//! PostgreSQL prints the ANALYSED query, so the types and coercions are
//! resolved here by a small analyser over the parse tree: the operator and
//! function families a view commonly uses. A shape it does not know answers
//! `None`, and the caller keeps the definition as written -- never a wrong
//! reconstruction.

use pg_query::protobuf::a_const::Val;
use pg_query::protobuf::node::Node as N;
use pg_query::protobuf::{
    AExprKind, BoolExprType, BoolTestType, JoinType, NullTestType, SetOperation, SortByDir,
    SortByNulls, SubLinkType,
};

use crate::TableDef;

thread_local! {
    /// The sublinks planned as InitPlans while EXPLAIN prints quals, in
    /// their InitPlan order: each prints as `$n` (RP-440).
    static INIT_PLANS: std::cell::RefCell<Vec<pg_query::protobuf::SubLink>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// The query levels being probed for a Var of their own, each with
    /// whether a column reference has resolved to it yet: what
    /// `contain_vars_of_level(rexpr, 0)` asks of an IN list's member
    /// (RP-1047). A stack, as a member's sublink can hold an IN list too.
    static VAR_PROBES: std::cell::RefCell<Vec<(usize, bool)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// A column reference resolved to query level `scope`: mark every probe of
/// that level.
fn note_var_level(scope: usize) {
    VAR_PROBES.with(|p| {
        for (level, hit) in p.borrow_mut().iter_mut() {
            if *level == scope {
                *hit = true;
            }
        }
    });
}

thread_local! {
    /// The InitPlans numbered ahead of [`INIT_PLANS`]: the select list's
    /// (RP-1332).
    static PARAM_OFFSET: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// The subplans of the statement around the one being planned or
    /// drawn that are numbered ahead of all of its own (RP-1743): a
    /// subquery's own InitPlans are planned, and numbered, before it.
    static SUBPLAN_BASE: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Run `f` with the quals' InitPlans numbered after `n` others of the
/// statement's own.
pub(crate) fn with_param_offset<T>(n: usize, f: impl FnOnce() -> T) -> T {
    let saved = PARAM_OFFSET.with(|o| o.replace(n));
    let out = f();
    PARAM_OFFSET.with(|o| o.set(saved));
    out
}

/// Whether the statement being planned is one whose select list made
/// InitPlans ([`with_param_offset`]): their range table entries make the
/// range table longer than one, so `EXPLAIN VERBOSE` prefixes every Var
/// (`useprefix`, RP-1744).
pub(crate) fn select_list_init_plans() -> bool {
    PARAM_OFFSET.with(std::cell::Cell::get) > 0
}

/// The number of the first subplan of the statement being planned or
/// drawn, zero-based: the subplans a statement around it numbered first.
pub fn subplan_base() -> usize {
    SUBPLAN_BASE.with(std::cell::Cell::get)
}

/// Run `f`, planning or drawing a statement whose subplans are numbered
/// from `base` (zero-based): an InitPlan's subquery, whose own InitPlans
/// `SS_process_sublinks` makes while planning it (RP-1743).
pub fn with_subplan_base<T>(base: usize, f: impl FnOnce() -> T) -> T {
    let saved = SUBPLAN_BASE.with(|o| o.replace(base));
    let offset = PARAM_OFFSET.with(|o| o.replace(0));
    let out = f();
    SUBPLAN_BASE.with(|o| o.set(saved));
    PARAM_OFFSET.with(|o| o.set(offset));
    out
}

/// Run `f` with `plans` printing as their InitPlans' parameters.
pub fn with_init_plans<T>(plans: &[pg_query::protobuf::SubLink], f: impl FnOnce() -> T) -> T {
    let saved = INIT_PLANS.with(|i| std::mem::replace(&mut *i.borrow_mut(), plans.to_vec()));
    let out = f();
    INIT_PLANS.with(|i| *i.borrow_mut() = saved);
    out
}

/// Whether `s` is one of the sublinks EXPLAIN is printing as an
/// InitPlan's parameter: a value fixed before any scan runs (RP-440).
pub(crate) fn is_init_plan(s: &pg_query::protobuf::SubLink) -> bool {
    INIT_PLANS.with(|i| i.borrow().contains(s))
}

type Node = pg_query::protobuf::Node;

const PRETTYINDENT_STD: i32 = 8;
const PRETTYINDENT_JOIN: i32 = 4;
const PRETTYINDENT_VAR: i32 = 4;

/// One relation in a query's FROM, as ruleutils names it: a range-table
/// entry, with its `deparse_columns`. A level's entries are kept in
/// PostgreSQL's range-table order -- a JOIN after both of its inputs.
#[derive(Clone, Debug, Default)]
struct Rte {
    /// The name ruleutils PRINTS: the alias or relation name, made unique
    /// against the enclosing queries' and this level's earlier names
    /// (`t_1`), as `set_rtable_names` does. Empty for an unnamed JOIN.
    refname: String,
    /// The name the query WROTE, which its column references use (empty
    /// for an unnamed JOIN).
    name: String,
    /// A relation's own name, whose row type a whole-row reference has
    /// (empty for the other kinds).
    relname: String,
    /// Each column's name as the query references it (`eref->colnames`),
    /// and its type.
    columns: Vec<(String, String)>,
    /// Named only when qualified: a rule's NEW / OLD, a JOIN's input under
    /// an unnamed JOIN (`setNamespaceColumnVisibility`), a USING alias.
    qualified_only: bool,
    /// Out of the namespace: an input of an aliased JOIN, which hides it
    /// completely. The index is the innermost JOIN that hid it (or whose
    /// unnamed form hid its columns, for `cols_hidden_by`), so that JOIN's
    /// own ON clause still sees it.
    hidden_by: Option<usize>,
    cols_hidden_by: Option<usize>,
    kind: RteKind,
    /// A relation's catalog column names (`real_colnames`); empty for the
    /// other kinds, whose real names are `columns`'.
    real: Vec<String>,
    /// Each column's type modifier, where known (`-1` for none).
    typmods: Vec<Option<i32>>,
    /// The user wrote an alias column list.
    alias_cols: bool,
    /// `colinfo->colnames`, as `set_deparse_for_query` chose them; empty
    /// until then, when the columns' own names stand.
    printed: Vec<String>,
    /// `colinfo->printaliases`.
    print_aliases: bool,
    /// Each column's declared collation, where the relation is a planned
    /// one's ([`def_rte`]); empty for the other kinds.
    collations: Vec<Option<String>>,
    join: Option<Box<JoinRte>>,
    /// A JOIN ... USING's `AS alias`: the JOIN's index in the level. It
    /// names the JOIN's merged columns only.
    using_alias_of: Option<usize>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum RteKind {
    #[default]
    Relation,
    Subquery,
    Function,
    Join,
    /// A CTE, or anything else `set_relation_column_names` treats as
    /// "other".
    Other,
}

/// A JOIN's range-table entry: where each of its columns comes from
/// (`identify_join_columns`).
#[derive(Clone, Debug)]
struct JoinRte {
    /// The first index of the JOIN's inputs in the level (its subtree is
    /// `start..` its own index).
    start: usize,
    left: usize,
    right: usize,
    /// For each column, the input column it is: `leftattnos` /
    /// `rightattnos`, both for a merged one.
    sources: Vec<(Option<usize>, Option<usize>)>,
    /// The USING columns' names as written (or a NATURAL join's common
    /// ones), the join's first columns.
    using: Vec<String>,
    /// For each merged column, the input whose plain column its join alias
    /// variable is (`buildMergedJoinVar`): `Some(false)` left, `Some(true)`
    /// right, `None` when it is a COALESCE or a coercion ("dangerous").
    merged_var: Vec<Option<bool>>,
    named: bool,
    alias_cols: Vec<String>,
    /// `colinfo->usingNames`, as `set_using_names` chose them.
    using_names: Vec<String>,
}

/// A column reference already resolved to a level's entry, which `*`
/// expansion produces: `(scope, entry, column)` encoded in a ColumnRef
/// whose first field is this marker.
const VAR_MARK: &str = "\u{1f}var";

/// A FROM function: (the call, the name the query uses for it, its
/// columns' names and types).
type FunctionItem = (Node, String, Vec<(String, String)>);

fn var_ref(scope: usize, rte: usize, col: usize) -> Node {
    column_ref(&[
        VAR_MARK,
        &scope.to_string(),
        &rte.to_string(),
        &col.to_string(),
    ])
}

/// A type whose modifier is part of the type (`atttypmod`).
fn has_typmod(t: &str) -> bool {
    matches!(
        t.trim_end_matches("[]"),
        "varchar"
            | "bpchar"
            | "numeric"
            | "bit"
            | "varbit"
            | "time"
            | "timetz"
            | "timestamp"
            | "timestamptz"
            | "interval"
    )
}

/// `NAMEDATALEN - 1`.
const MAX_IDENT: usize = 63;

/// Where a query's relations and views come from.
pub struct Catalog<'a> {
    pub lookup: &'a dyn Fn(&str) -> Option<TableDef>,
    /// A view's definition SQL, by name.
    pub view_sql: &'a dyn Fn(&str) -> Option<String>,
    /// The user's own functions named `name` (`pg_proc` rows outside
    /// `pg_catalog`), which `get_func_expr` prints by name like a built-in.
    pub functions: &'a dyn Fn(&str) -> Vec<crate::UserFn>,
}

/// The user functions named `name` the statement being planned was
/// installed with (`set_user_functions`): EXPLAIN, `pg_get_expr` and the
/// other deparsers read the session's `pg_proc`, as PostgreSQL's
/// `get_func_expr` does (RP-1970). None outside a statement.
pub fn installed_functions(name: &str) -> Vec<crate::UserFn> {
    crate::correlated::user_functions()
        .into_iter()
        .filter(|u| u.name == name)
        .collect()
}

struct Printer<'a> {
    cat: &'a Catalog<'a>,
    buf: String,
    indent: i32,
    /// The enclosing queries' relations, innermost last (a correlated
    /// reference resolves outward).
    scopes: Vec<Vec<Rte>>,
    /// CTEs visible by name: their output columns.
    ctes: Vec<(String, Vec<(String, String)>)>,
    depth: usize,
    /// ruleutils' `colNamesVisible`: false inside a sublink, where an
    /// unnamed column shows no `AS "?column?"`.
    col_names_visible: bool,
    /// PRETTYFLAG_PAREN: parentheses only where precedence needs them.
    pretty: bool,
    /// `PRETTYFLAG_INDENT`: each clause keyword on a line of its own,
    /// indented. Set for `pg_get_viewdef` and `pg_get_expr` (pretty or
    /// not); EXPLAIN deparses with no flags at all (RP-1946).
    pretty_indent: bool,
    /// `pg_get_expr` over one relation: columns print bare.
    unqualified: bool,
    /// A scan's own relation, whose columns its quals print bare while
    /// another relation's print prefixed (`show_scan_qual`, RP-966).
    bare_rel: Option<String>,
    /// A USING join's merged columns over joined rows, by their row key,
    /// as EXPLAIN prints each (`joins::merged_column_texts`, RP-1338).
    merged: Vec<(String, String)>,
    /// EXPLAIN prints the planned expression, whose constants
    /// `eval_const_expressions` has folded: an integer literal coerced to
    /// `oid` is the constant `'1259'::oid`, not `(1259)::oid`.
    fold_consts: bool,
    /// Leave each target-list / FROM-list line-wrap decision to
    /// [`render_wrapped`] (the int `wrapColumn` form of `pg_get_viewdef`)
    /// rather than wrapping every item, as the default column (0) does.
    markers: bool,
    /// EXPLAIN's join helpers: a JOIN's inputs stay plain entries of the
    /// level, and an aliased JOIN is not modelled (`None`).
    legacy_joins: bool,
    /// Whether the statement wrote the alias of each `RangeVar` of the text
    /// being printed, by its location there (`rte->alias != NULL`); see
    /// [`Printer::alias_written`].
    written_alias: std::rc::Rc<std::collections::HashMap<i32, bool>>,
    /// EXPLAIN's deparse context carries no window clauses, so a window
    /// call prints its window as `(?)` (`get_windowfunc_expr`).
    explain_windows: bool,
    /// A set operation's leaf: the column types its parent resolved, which
    /// an untyped literal of the leaf's select list takes in place
    /// (`transformSetOperationTree`).
    leaf_types: Option<Vec<String>>,
}

/// An IN list as `transformAExprIn` builds it (RP-1047).
struct InShape {
    /// The ScalarArrayOpExpr's members and their common type.
    array: Option<(Vec<Node>, String)>,
    /// The members compared one at a time, after the array.
    rest: Vec<Node>,
}

impl InShape {
    /// The comparisons the BoolExpr chain joins.
    fn terms(&self) -> usize {
        self.rest.len() + usize::from(self.array.is_some())
    }
}

/// One member's comparison of an IN list: `l = x` (`l <> x` for NOT IN),
/// resolved as `make_op` resolves a written one.
fn in_term(e: &pg_query::protobuf::AExpr, x: Node) -> Node {
    let mut op = e.clone();
    op.kind = AExprKind::AexprOp as i32;
    op.rexpr = Some(Box::new(x));
    Node {
        node: Some(N::AExpr(Box::new(op))),
    }
}

/// The BoolExpr an IN list's comparisons are joined by: OR, or for NOT IN
/// (`<>`) AND.
fn in_chain_type(e: &pg_query::protobuf::AExpr) -> BoolExprType {
    if crate::operator_name(e).is_ok_and(|op| op == "=") {
        BoolExprType::OrExpr
    } else {
        BoolExprType::AndExpr
    }
}

/// What a sub-expression is printed inside, for `isSimpleNode`.
#[derive(Clone, Copy, PartialEq)]
enum Parent<'o> {
    /// Printed with `get_rule_expr`: never parenthesised for its parent.
    Direct,
    /// An operator's operand: the operator, and whether it is the left one.
    Op(&'o str, bool),
    Bool(BoolExprType),
    Cast,
    /// Any other `get_rule_expr_paren` parent.
    Other,
}

/// A sort / group item as `get_rule_sortgroupclause` sees it.
enum SortItem {
    /// A Var or a Const: never parenthesised.
    Bare,
    /// A FuncExpr, Aggref or WindowFunc: always parenthesised.
    Function,
    /// Anything else: parenthesised when pretty.
    Other,
}

fn arith_priority(op: &str) -> u8 {
    match op.chars().next() {
        Some('+' | '-') if op.len() == 1 => 1,
        Some('*' | '/' | '%') if op.len() == 1 => 2,
        _ => 0,
    }
}

/// Whether `from` converts to `to` by a RelabelType (`pg_cast`'s
/// binary-coercible `castmethod = 'b'`), among the string types.
fn binary_coercible(from: &str, to: &str) -> bool {
    matches!((from, to), ("text", "varchar") | ("varchar", "text"))
}

/// An OID alias type (`regclass`, `regtype`, ...): no operators of its own.
fn is_reg_alias(t: &str) -> bool {
    matches!(
        t,
        "regclass"
            | "regtype"
            | "regproc"
            | "regprocedure"
            | "regoper"
            | "regoperator"
            | "regconfig"
            | "regdictionary"
            | "regnamespace"
            | "regrole"
            | "regcollation"
    )
}

/// `format_type` of a type with no modifier: a bare `char` is `bpchar`.
fn display_type(t: &str) -> String {
    match t {
        "bpchar" => "bpchar".into(),
        "bpchar[]" => "bpchar[]".into(),
        // The extension's, under its schema where the search path has it not.
        // Any other keeps the name it is stored by: an index's key is stored
        // as printed, and `stored_names` prints it for each reader.
        other if crate::vector::is_vector_type(other.trim_end_matches("[]")) => {
            crate::format_type_be(other)
        }
        other => crate::display_type(other),
    }
}

fn q(ident: &str) -> String {
    crate::scalar::quote_identifier(ident)
}

fn sval(n: &Node) -> Option<&str> {
    match n.node.as_ref()? {
        N::String(s) => Some(&s.sval),
        _ => None,
    }
}

fn names(nodes: &[Node]) -> Vec<String> {
    nodes
        .iter()
        .filter_map(|n| sval(n).map(str::to_string))
        .collect()
}

/// The type families the analyser distinguishes.
fn is_int(t: &str) -> bool {
    matches!(t, "int2" | "int4" | "int8")
}

fn is_numberish(t: &str) -> bool {
    matches!(
        t,
        "int2" | "int4" | "int8" | "numeric" | "float4" | "float8"
    )
}

fn is_stringish(t: &str) -> bool {
    matches!(t, "text" | "varchar" | "bpchar" | "name" | "unknown")
}

/// The numeric type two numeric operands meet at (int48 operators exist, so
/// integers keep their own widths).
fn numeric_meet(a: &str, b: &str) -> Option<(&'static str, bool)> {
    let rank = |t: &str| match t {
        "int2" | "int4" | "int8" => 1,
        "numeric" => 2,
        "float4" | "float8" => 3,
        _ => 0,
    };
    let (ra, rb) = (rank(a), rank(b));
    if ra == 0 || rb == 0 {
        return None;
    }
    Some(match ra.max(rb) {
        1 => ("", false),
        2 => ("numeric", true),
        _ => ("float8", true),
    })
}

/// ruleutils' `simple_quote_literal` under `standard_conforming_strings`
/// (always on here): quotes doubled, a backslash left as it is and no `E`
/// prefix. `quote_literal()` the SQL function is the one that writes
/// `E'...'` (RP-915).
fn simple_quote_literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// The cast an operand of type `t` takes to an operator over `meet`
/// ([`numeric_meet`]): none when it is that type, and none for a `real`
/// meeting `double precision`, which the cross-type operators
/// (`float48eq`, `float48pl`, ...) take as it is (RP-917).
fn float_side<'m>(t: &str, meet: &'m str) -> &'m str {
    if t == meet || (t == "float4" && meet == "float8") {
        ""
    } else {
        meet
    }
}

/// A `double precision` as `float8out` prints it: the shortest digits that
/// read back exactly, in exponent form (`1e+20`, `1e-05`) below 1e-4 and
/// from 1e15 (`DBL_DIG`).
fn float8_text(v: f64) -> String {
    if v == 0.0 || !v.is_finite() {
        return format!("{v}");
    }
    let sci = format!("{v:e}");
    let (mant, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    if (-4..15).contains(&exp) {
        format!("{v}")
    } else {
        let sign = if exp < 0 { '-' } else { '+' };
        format!("{mant}e{sign}{:02}", exp.abs())
    }
}

/// A function's known signature: `(argument type every argument coerces to,
/// result)`; `None` result means the first argument's type.
fn function_sig(name: &str) -> Option<(Option<&'static str>, Option<&'static str>)> {
    Some(match name {
        "upper" | "lower" | "initcap" | "btrim" | "ltrim" | "rtrim" | "md5" | "reverse"
        | "replace" | "translate" | "repeat" | "lpad" | "rpad" | "split_part" | "left"
        | "right" | "substr" | "quote_ident" | "quote_literal" => (Some("text"), Some("text")),
        "length" | "char_length" | "character_length" | "octet_length" | "strpos" | "ascii" => {
            (Some("text"), Some("int4"))
        }
        "concat" | "concat_ws" | "format" => (None, Some("text")),
        "now" | "transaction_timestamp" | "statement_timestamp" | "clock_timestamp" => {
            (None, Some("timestamptz"))
        }
        "count" | "row_number" | "rank" | "dense_rank" | "ntile" => (None, Some("int8")),
        "percent_rank" | "cume_dist" => (None, Some("float8")),
        "abs" | "max" | "min" | "lag" | "lead" | "first_value" | "last_value" | "nth_value" => {
            (None, None)
        }
        "random" => (None, Some("float8")),
        "pg_typeof" => (None, Some("regtype")),
        "array_agg" | "string_agg" | "json_agg" | "jsonb_agg" | "sum" | "avg" | "bool_and"
        | "bool_or" | "every" | "percentile_cont" | "percentile_disc" | "mode" => (None, None),
        _ => return None,
    })
}

/// Whether argument `i` of a [`function_sig`] function is polymorphic or
/// `"any"`, which takes a domain as it is: `count("any")`,
/// `array_agg(anynonarray)`, `lag(anyelement, int4, anyelement)`,
/// `concat(VARIADIC "any")`, ... Every other argument there is a type of
/// its own (`abs(int4)`, `max(text)`, `string_agg(text, text)`).
fn polymorphic_arg(name: &str, i: usize) -> bool {
    match name {
        "count" | "pg_typeof" | "array_agg" | "json_agg" | "jsonb_agg" | "first_value"
        | "last_value" | "concat" => true,
        "lag" | "lead" => i != 1,
        "nth_value" => i == 0,
        "concat_ws" | "format" => i > 0,
        _ => false,
    }
}

/// Whether argument `i` of a [`function_sig`] function is `"any"`, which
/// takes an `unknown` constant as it is, where a polymorphic
/// `anyelement` resolves it to text: `concat(VARIADIC "any")`,
/// `concat_ws(text, VARIADIC "any")`, `format(text, VARIADIC "any")`,
/// `pg_typeof("any")`, `count("any")` (PostgreSQL 15.20's `pg_proc`).
fn any_arg(name: &str, i: usize) -> bool {
    match name {
        "concat" | "pg_typeof" | "count" => true,
        "concat_ws" | "format" => i > 0,
        _ => false,
    }
}

/// `information_schema`'s SQL helpers over a type's oid and typmod
/// (`information_schema.sql`): `(argument types, result)`, read from
/// PostgreSQL 15.19's `pg_proc` (`pronamespace = 'information_schema'`).
/// `_pg_truetypid` / `_pg_truetypmod` take whole rows of `pg_attribute`
/// and `pg_type` (`is_row_param`); `_pg_expandarray` returns a set and is
/// not here.
fn information_schema_helper(name: &str) -> Option<(&'static [&'static str], &'static str)> {
    const OID_TYPMOD: &[&str] = &["oid", "int4"];
    const ROWS: &[&str] = &["pg_attribute", "pg_type"];
    Some(match name {
        "_pg_truetypid" => (ROWS, "oid"),
        "_pg_truetypmod" => (ROWS, "int4"),
        "_pg_char_max_length"
        | "_pg_char_octet_length"
        | "_pg_numeric_precision"
        | "_pg_numeric_precision_radix"
        | "_pg_numeric_scale"
        | "_pg_datetime_precision" => (OID_TYPMOD, "int4"),
        "_pg_interval_type" => (OID_TYPMOD, "text"),
        "_pg_index_position" => (&["oid", "int2"], "int4"),
        _ => return None,
    })
}

/// A helper parameter that is a catalog's row type, not a scalar.
fn is_row_param(t: &str) -> bool {
    matches!(t, "pg_attribute" | "pg_type")
}

/// A `jsonb` operator over a jsonb left operand: `(the right operand's
/// type, the result's)` -- the overload an untyped literal right operand
/// resolves to (`->` and `->>` take text over integer for one).
fn jsonb_operator(op: &str, r: &str) -> Option<(&'static str, &'static str)> {
    Some(match (op, r) {
        ("->", "int4") => ("int4", "jsonb"),
        ("->>", "int4") => ("int4", "text"),
        ("->", _) => ("text", "jsonb"),
        ("->>", _) => ("text", "text"),
        ("#>", _) => ("text[]", "jsonb"),
        ("#>>", _) => ("text[]", "text"),
        ("?", _) => ("text", "bool"),
        ("?|" | "?&", _) => ("text[]", "bool"),
        ("@>" | "<@", _) => ("jsonb", "bool"),
        ("@?" | "@@", _) => ("jsonpath", "bool"),
        _ => return None,
    })
}

/// A text-search operator of PostgreSQL 15's `pg_operator`
/// (`pg_binary_operators.tsv`) over operands of types `l` and `r`
/// (`unknown` for an untyped literal): the input types it takes and its
/// result type. The candidates are the operator's rows over `tsvector` or
/// `tsquery`, and `text @@ text` (`ts_match_tt`); `@@@` has none over text
/// (`text @@@ tsquery` is 42883 on 15.20). An exact match wins; else an
/// untyped literal takes the one candidate the other side's type leaves,
/// a string-category one preferred (`oper_select_candidate`,
/// `func_select_candidate`). `None` where neither operand is a
/// text-search type.
fn text_search_operator(
    op: &str,
    l: &str,
    r: &str,
) -> Option<(&'static str, &'static str, &'static str)> {
    let ts = |t: &str| matches!(t, "tsvector" | "tsquery");
    let ops: Vec<(&'static str, &'static str, &'static str)> =
        crate::funcsig::binary_operator_rows(op)
            .iter()
            .filter(|(a, b, _)| ts(a) || ts(b) || (op == "@@" && a == "text" && b == "text"))
            .map(|(a, b, c)| (a.as_str(), b.as_str(), c.as_str()))
            .collect();
    // A string type coerces to text implicitly; `text @@ text` is a
    // text-search match too.
    let string = |t: &str| matches!(t, "text" | "varchar" | "bpchar" | "name");
    let matching = ops.iter().any(|o| o.0 == "text" && o.1 == "text")
        && (string(l) || string(r))
        && (string(l) || l == "unknown")
        && (string(r) || r == "unknown");
    if !ts(l) && !ts(r) && !matching {
        return None;
    }
    let (l, r) = (
        if string(l) { "text" } else { l },
        if string(r) { "text" } else { r },
    );
    if let Some(o) = ops.iter().find(|o| o.0 == l && o.1 == r) {
        return Some(*o);
    }
    let pick = |c: Vec<&(&'static str, &'static str, &'static str)>, left: bool| {
        let o = match c.as_slice() {
            [one] => *one,
            many => *many
                .iter()
                .find(|o| (if left { o.0 } else { o.1 }) == "text")?,
        };
        Some(*o)
    };
    match (l, r) {
        ("unknown", _) => pick(ops.iter().filter(|o| o.1 == r).collect(), true),
        (_, "unknown") => pick(ops.iter().filter(|o| o.0 == l).collect(), false),
        _ => None,
    }
}

/// The built-ins taking `VARIADIC "any"`, by result type: each argument is
/// taken as it is, an untyped literal printed bare.
fn variadic_any(name: &str) -> Option<&'static str> {
    Some(match name {
        "jsonb_build_object" | "jsonb_build_array" => "jsonb",
        "json_build_object" | "json_build_array" => "json",
        "num_nulls" | "num_nonnulls" => "int4",
        _ => return None,
    })
}

/// A `json` operator over a json left operand, as [`jsonb_operator`].
fn json_operator(op: &str, r: &str) -> Option<(&'static str, &'static str)> {
    Some(match (op, r) {
        ("->", "int4") => ("int4", "json"),
        ("->>", "int4") => ("int4", "text"),
        ("->", _) => ("text", "json"),
        ("->>", _) => ("text", "text"),
        ("#>", _) => ("text[]", "json"),
        ("#>>", _) => ("text[]", "text"),
        _ => return None,
    })
}

/// Is `t` an array type?
fn is_array(t: &str) -> bool {
    t.ends_with("[]")
}

impl<'a> Printer<'a> {
    fn new(cat: &'a Catalog<'a>, indent: i32) -> Self {
        Self {
            cat,
            buf: String::new(),
            indent,
            scopes: Vec::new(),
            ctes: Vec::new(),
            depth: 0,
            col_names_visible: true,
            pretty: false,
            pretty_indent: true,
            unqualified: false,
            bare_rel: None,
            merged: Vec::new(),
            fold_consts: false,
            markers: false,
            legacy_joins: false,
            written_alias: std::rc::Rc::default(),
            explain_windows: false,
            leaf_types: None,
        }
    }

    /// `rte->alias != NULL` for a FROM reference of the printed text. A
    /// reference qualification folded to its `schema.name` key carries its
    /// bare name as an alias that was not written (`schemas::add_alias`),
    /// which the text cannot tell from one that was: the definition's
    /// [`crate::schemas::written_aliases`], when known, says which. Without
    /// them (a definition stored before they were kept), an alias that is
    /// the bare name of a `schema.name` key is taken for the added one.
    fn alias_written(&self, rv: &pg_query::protobuf::RangeVar) -> bool {
        let Some(alias) = rv.alias.as_ref() else {
            return false;
        };
        if let Some(&written) = self.written_alias.get(&rv.location) {
            return written;
        }
        !(alias.colnames.is_empty()
            && rv
                .relname
                .split_once('.')
                .is_some_and(|(_, bare)| bare == alias.aliasname))
    }

    /// A list item whose line wrap [`render_wrapped`] decides: `kind` is
    /// `T` / `t` for the first / a later target-list entry, `f` for a later
    /// FROM item; the newline-and-indent a wrap would add rides along.
    fn mark(&mut self, kind: char, item: &str) {
        let saved = std::mem::take(&mut self.buf);
        self.keyword("", -PRETTYINDENT_STD, PRETTYINDENT_STD, PRETTYINDENT_VAR);
        let nl = std::mem::replace(&mut self.buf, saved);
        self.buf.push(MARK_OPEN);
        self.buf.push(kind);
        self.buf.push_str(&nl);
        self.buf.push(MARK_ITEM);
        self.buf.push_str(item);
        self.buf.push(MARK_CLOSE);
    }

    fn remove_trailing_spaces(&mut self) {
        while self.buf.ends_with(' ') {
            self.buf.pop();
        }
    }

    /// ruleutils' `appendContextKeyword` under PRETTYFLAG_INDENT.
    fn keyword(&mut self, s: &str, before: i32, after: i32, plus: i32) {
        // `appendContextKeyword` without `PRETTYFLAG_INDENT` (EXPLAIN's
        // `deparse_expression`, `prettyFlags` 0): the keyword as written,
        // on the line (RP-1946).
        if !self.pretty_indent {
            self.buf.push_str(s);
            return;
        }
        self.indent += before;
        self.remove_trailing_spaces();
        self.buf.push('\n');
        let amount = self.indent.max(0) + plus;
        self.buf.push_str(&" ".repeat(amount as usize));
        self.buf.push_str(s);
        self.indent += after;
        if self.indent < 0 {
            self.indent = 0;
        }
    }

    // ------------------------------------------------------------------
    // Name resolution and types
    // ------------------------------------------------------------------

    /// The collation a bare reference to a table's string column compares
    /// under: the column's declared one, else the database's `default`.
    /// `None` for any other expression (RP-1502).
    fn column_ref_collation(&self, n: &Node) -> Option<(String, String)> {
        let Some(N::ColumnRef(c)) = n.node.as_ref() else {
            return None;
        };
        let (scope, rte, col) = self.lookup_entry(&names(&c.fields))?;
        let r = self.scopes.get(scope)?.get(rte)?;
        if r.kind != RteKind::Relation || r.relname.is_empty() || r.join.is_some() {
            return None;
        }
        let name = r
            .real
            .get(col)
            .or_else(|| r.columns.get(col).map(|c| &c.0))?;
        let def = (self.cat.lookup)(&r.relname)?;
        let column = def.columns.iter().find(|c| c.name == *name)?;
        if column.extra.get_str("domain_type").is_ok() {
            return None;
        }
        let ty = match base_type(&column.pg_type).as_str() {
            "text" | "varchar" | "character varying" => "text",
            "bpchar" | "character" => "bpchar",
            _ => return None,
        };
        let collation = crate::collation::column_collation(column).map_or_else(
            || "default".to_string(),
            |c| c.trim_matches('"').to_string(),
        );
        Some((ty.to_string(), collation))
    }

    /// A COLLATE as the planner holds it (RP-1971): `eval_const_expressions`
    /// folds a CollateExpr over a constant into the Const's
    /// `constcollid`, which `get_const_expr` prints after it when it is not
    /// the type's own (`'v3'::text COLLATE "C"`), drops one whose
    /// collation its argument already has, and makes any other a
    /// RelabelType, shown where implicit coercions are (an operator's or a
    /// function's argument: `(b)::text`), the argument bare elsewhere.
    fn planned_collate(
        &mut self,
        c: &pg_query::protobuf::CollateClause,
        want: &str,
        parent: Parent<'_>,
        show_implicit: bool,
    ) -> Option<()> {
        let name = crate::collation::clause_name(c);
        let arg = c.arg.as_deref()?;
        if folded_constant(arg) {
            self.child(arg, want, parent)?;
            if name != "default" {
                self.buf.push_str(" COLLATE ");
                self.buf.push_str(&crate::scalar::quote_identifier(&name));
            }
            return Some(());
        }
        let own = self.typ(arg)?;
        let ty = if want.is_empty() {
            own
        } else {
            want.to_string()
        };
        if !show_implicit || self.expr_collation(arg).as_deref() == Some(name.as_str()) {
            return self.child(arg, want, parent);
        }
        // `get_coercion_expr`, its argument parenthesised as no pretty
        // printing leaves out.
        self.buf.push('(');
        self.expr(arg)?;
        self.buf.push_str(&format!(")::{}", display_type(&ty)));
        Some(())
    }

    /// The collation `assign_collations_walker` derives for `n`: a
    /// column's declared one (`default` without), a COLLATE's, and over an
    /// expression the one non-default collation its inputs carry, the
    /// database's `default` yielding to any other. `None` where two
    /// differ (indeterminate).
    fn expr_collation(&self, n: &Node) -> Option<String> {
        let merge = |ns: &mut dyn Iterator<Item = &Node>| -> Option<String> {
            let mut found: Option<String> = None;
            for x in ns {
                let c = self.expr_collation(x)?;
                if c == "default" {
                    continue;
                }
                match &found {
                    Some(f) if *f != c => return None,
                    _ => found = Some(c),
                }
            }
            Some(found.unwrap_or_else(|| "default".to_string()))
        };
        match n.node.as_ref()? {
            N::ColumnRef(c) => {
                let (scope, rte, col) = self.lookup_entry(&names(&c.fields))?;
                let r = self.scopes.get(scope)?.get(rte)?;
                if let Some(coll) = r.collations.get(col) {
                    return Some(coll.clone().unwrap_or_else(|| "default".to_string()));
                }
                Some(
                    self.column_ref_collation(n)
                        .map_or_else(|| "default".to_string(), |x| x.1),
                )
            }
            N::CollateClause(c) => Some(crate::collation::clause_name(c)),
            N::TypeCast(t) => self.expr_collation(t.arg.as_deref()?),
            N::AExpr(e) => merge(&mut e.lexpr.as_deref().into_iter().chain(e.rexpr.as_deref())),
            N::FuncCall(f) => merge(&mut f.args.iter()),
            _ => Some("default".to_string()),
        }
    }

    /// A relation's columns: a table, a view (its own output), a CTE.
    fn relation_columns(&mut self, name: &str) -> Option<Vec<(String, String)>> {
        if let Some((_, cols)) = self.ctes.iter().rev().find(|(n, _)| n == name) {
            return Some(cols.clone());
        }
        if let Some(def) = (self.cat.lookup)(name) {
            return Some(
                def.columns
                    .iter()
                    .map(|c| {
                        // A column over a domain is typed as the domain,
                        // which an operator or a function over it relabels
                        // to its base (`(t.cn)::integer > 2`, RP-798,
                        // RP-1095).
                        let domain = c.extra.get_str("domain_type").ok();
                        let ty = match domain {
                            Some(d) => match information_schema_domain(d) {
                                Some((d, _)) => format!("information_schema.{d}"),
                                None if domain_base(d).is_some() => d.to_string(),
                                None => base_type(&c.pg_type),
                            },
                            None => base_type(&c.pg_type),
                        };
                        (c.name.clone(), ty)
                    })
                    .collect(),
            );
        }
        let sql = (self.cat.view_sql)(name)?;
        if self.depth > 16 {
            return None;
        }
        let node = parse_select(&sql)?;
        let mut inner = Printer::new(self.cat, 0);
        inner.depth = self.depth + 1;
        inner.pretty = self.pretty;
        inner.markers = self.markers;
        inner.query_columns(&node)
    }

    /// Resolve a column reference as ruleutils prints it: `(refname,
    /// column, type)`, the refname empty where the column prints
    /// unqualified (a "dangerous" merged USING column of an unnamed JOIN).
    /// A whole-row reference `rel.*` to a relation in scope: the name it
    /// prints as and its row type (`get_variable` of a whole-row Var).
    fn whole_row(&self, c: &pg_query::protobuf::ColumnRef) -> Option<(String, String)> {
        let [rel, star] = c.fields.as_slice() else {
            return None;
        };
        if !matches!(star.node.as_ref(), Some(N::AStar(_))) {
            return None;
        }
        let rel = sval(rel)?;
        self.relation_named(rel)
            .map(|(refname, _)| (refname, rel.to_string()))
    }

    /// The relation in scope a query names `rel`: the name it prints as and
    /// the relation's own name (`refnameNamespaceItem`).
    fn relation_named(&self, rel: &str) -> Option<(String, String)> {
        self.scopes
            .iter()
            .enumerate()
            .rev()
            .find_map(|(si, scope)| {
                scope
                    .iter()
                    .find(|r| {
                        r.kind == RteKind::Relation
                            && r.hidden_by.is_none()
                            && !r.name.is_empty()
                            && r.name == rel
                    })
                    .map(|r| {
                        note_var_level(si);
                        (r.refname.clone(), r.relname.clone())
                    })
            })
    }

    fn resolve(&self, fields: &[String]) -> Option<(String, String, String)> {
        let (scope, rte, col) = self.lookup(fields)?;
        self.var_name(scope, rte, col, 0)
    }

    /// The entry a column reference names: `(scope, entry, column)`.
    fn lookup(&self, fields: &[String]) -> Option<(usize, usize, usize)> {
        let found = self.lookup_entry(fields)?;
        note_var_level(found.0);
        Some(found)
    }

    fn lookup_entry(&self, fields: &[String]) -> Option<(usize, usize, usize)> {
        if let [mark, scope, rte, col] = fields {
            if mark == VAR_MARK {
                return Some((scope.parse().ok()?, rte.parse().ok()?, col.parse().ok()?));
            }
        }
        // A column named once in the entry (twice is ambiguous).
        let position = |r: &Rte, c: &str| -> Option<Option<usize>> {
            let mut hits = r.columns.iter().enumerate().filter(|(_, (n, _))| n == c);
            match (hits.next(), hits.next()) {
                (Some((i, _)), None) => Some(Some(i)),
                (None, _) => Some(None),
                _ => None,
            }
        };
        for (si, scope) in self.scopes.iter().enumerate().rev() {
            match fields {
                [col] => {
                    let mut found = None;
                    for (ri, r) in scope.iter().enumerate() {
                        if r.qualified_only || r.hidden_by.is_some() || r.cols_hidden_by.is_some() {
                            continue;
                        }
                        if let Some(ci) = position(r, col)? {
                            if found.is_some() {
                                return None;
                            }
                            found = Some((si, ri, ci));
                        }
                    }
                    if found.is_some() {
                        return found;
                    }
                }
                [.., rel, col] => {
                    if let Some(ri) = scope
                        .iter()
                        .position(|r| r.hidden_by.is_none() && !r.name.is_empty() && r.name == *rel)
                    {
                        return Some((si, ri, position(&scope[ri], col)??));
                    }
                }
                _ => return None,
            }
        }
        None
    }

    /// `get_variable`: an unnamed JOIN's column prints as the input column
    /// its join alias variable is, and any other as `refname.colname` with
    /// the name `set_deparse_for_query` chose.
    fn var_name(
        &self,
        scope: usize,
        rte: usize,
        col: usize,
        depth: usize,
    ) -> Option<(String, String, String)> {
        let r = self.scopes.get(scope)?.get(rte)?;
        if depth > 64 {
            return None;
        }
        if let Some(j) = r.using_alias_of {
            return self.var_name(scope, j, col, depth + 1);
        }
        let printed = |r: &Rte, c: usize| {
            r.printed
                .get(c)
                .cloned()
                .or_else(|| r.columns.get(c).map(|x| x.0.clone()))
        };
        if let Some(j) = r.join.as_deref().filter(|j| !j.named) {
            let (l, rr) = *j.sources.get(col)?;
            let side = if col < j.using.len() {
                match j.merged_var.get(col)? {
                    Some(right) => Some(*right),
                    None => {
                        let ty = r.columns.get(col)?.1.clone();
                        return Some((String::new(), printed(r, col)?, ty));
                    }
                }
            } else {
                Some(l.is_none())
            };
            return match side {
                Some(false) => self.var_name(scope, j.left, l?, depth + 1),
                _ => self.var_name(scope, j.right, rr?, depth + 1),
            };
        }
        Some((
            r.refname.clone(),
            printed(r, col)?,
            r.columns.get(col)?.1.clone(),
        ))
    }

    /// The type operator and function resolution sees for an expression:
    /// its analysed type with a domain reduced to its base, as
    /// `binary_oper_exact`, `func_select_candidate` and
    /// `select_common_type` reduce one (`getBaseType`), and an array of a
    /// domain reduced to its base's array type, as `make_scalar_array_op`
    /// reads its element (`get_base_element_type`).
    fn typ(&mut self, n: &Node) -> Option<String> {
        let t = self.typ_dom(n)?;
        Some(
            domain_array_base(&t)
                .or_else(|| domain_base(&t))
                .unwrap_or(t),
        )
    }

    /// `make_fn_arguments` / `coerce_to_common_type` over an argument:
    /// the type it is coerced to, `want`, or where the argument keeps its
    /// own type (`""`) but that type is a domain, its base --
    /// `coerce_type` relabels a domain to its base type, and ruleutils
    /// shows the RelabelType: `(u.dd)::integer > 2` over a domain over
    /// integer (PostgreSQL 15.20, RP-1095).
    fn coerced(&mut self, n: &Node, want: &str) -> Option<String> {
        if !want.is_empty() {
            return Some(want.to_string());
        }
        let own = self.typ_dom(n)?;
        Some(domain_base(&own).unwrap_or_default())
    }

    /// The analysed type of an expression, a domain kept as the domain;
    /// `unknown` for an untyped string literal or NULL.
    fn typ_dom(&mut self, n: &Node) -> Option<String> {
        Some(match n.node.as_ref()? {
            N::ColumnRef(c) => match self.whole_row(c) {
                Some((_, rowtype)) => rowtype,
                None => self.resolve(&names(&c.fields))?.2,
            },
            N::AConst(c) => match c.val.as_ref() {
                Some(Val::Ival(_)) => "int4".into(),
                Some(Val::Fval(f)) => {
                    // An integer too wide for int4 is int8, then numeric.
                    if f.fval.contains(['.', 'e', 'E']) {
                        "numeric".into()
                    } else if f.fval.parse::<i64>().is_ok() {
                        "int8".into()
                    } else {
                        "numeric".into()
                    }
                }
                Some(Val::Boolval(_)) => "bool".into(),
                Some(Val::Sval(_)) | None => "unknown".into(),
                Some(Val::Bsval(_)) => "bit".into(),
            },
            N::TypeCast(tc) => base_type(&crate::type_name_of(tc.type_name.as_ref()?)),
            N::AExpr(e) => {
                let kind = AExprKind::try_from(e.kind).ok()?;
                match kind {
                    AExprKind::AexprOp => {
                        let op = crate::operator_name(e).ok()?.to_string();
                        if let (Some(l), Some(r)) = (e.lexpr.as_deref(), e.rexpr.as_deref()) {
                            let (l, r) = (self.typ(l)?, self.typ(r)?);
                            if let Some((_, _, result)) = text_search_operator(&op, &l, &r) {
                                return Some(result.into());
                            }
                        }
                        if matches!(
                            op.as_str(),
                            "=" | "<>"
                                | "!="
                                | "<"
                                | ">"
                                | "<="
                                | ">="
                                | "~~"
                                | "!~~"
                                | "~~*"
                                | "!~~*"
                                | "~"
                                | "~*"
                                | "!~"
                                | "!~*"
                                | "&&"
                        ) {
                            return Some("bool".into());
                        }
                        if matches!(op.as_str(), "@>" | "<@") {
                            let l = self.typ(e.lexpr.as_deref()?)?;
                            if is_array(&l) || l == "jsonb" {
                                return Some("bool".into());
                            }
                        }
                        let r = self.typ(e.rexpr.as_deref()?)?;
                        let Some(l) = e.lexpr.as_deref() else {
                            return Some(r);
                        };
                        let l = self.typ(l)?;
                        if l == "jsonb" {
                            if let Some((_, result)) = jsonb_operator(&op, &r) {
                                return Some(result.into());
                            }
                        }
                        if l == "json" {
                            if let Some((_, result)) = json_operator(&op, &r) {
                                return Some(result.into());
                            }
                        }
                        // `typ` reduced a domain operand to its base.
                        Self::arith_result(&op, &l, &r)?.2
                    }
                    AExprKind::AexprLike
                    | AExprKind::AexprIlike
                    | AExprKind::AexprIn
                    | AExprKind::AexprBetween
                    | AExprKind::AexprNotBetween
                    | AExprKind::AexprDistinct
                    | AExprKind::AexprNotDistinct
                    | AExprKind::AexprOpAny
                    | AExprKind::AexprOpAll
                    | AExprKind::AexprSimilar
                    | AExprKind::AexprBetweenSym
                    | AExprKind::AexprNotBetweenSym => "bool".into(),
                    AExprKind::AexprNullif => self.typ(e.lexpr.as_deref()?)?,
                    _ => return None,
                }
            }
            N::CollateClause(c) => self.typ_dom(c.arg.as_deref()?)?,
            N::BoolExpr(_) | N::NullTest(_) | N::BooleanTest(_) => "bool".into(),
            N::FuncCall(f) => {
                if let Some((_, _, ret)) = self.schema_helper(f) {
                    return Some(ret.into());
                }
                let name = crate::func_name(f)?;
                if let Some(t) = variadic_any(&name) {
                    return Some(t.into());
                }
                let parts = names(&f.funcname);
                if parts.len() == 1 || parts[0] != "pg_catalog" {
                    if let Some(u) = self.user_function(f, parts.last()?) {
                        return Some(base_type(&u.return_type));
                    }
                }
                let Some((_, result)) = function_sig(&name) else {
                    // A domain argument resolves on its base type (`typ`),
                    // as `call_by_signature` prints it.
                    let types = f
                        .args
                        .iter()
                        .map(|a| self.typ(a))
                        .collect::<Option<Vec<String>>>()?;
                    if let Some(t) = crate::vector::declared_result(&name, &types) {
                        return Some(t.into());
                    }
                    return crate::funcsig::selected_result_type(&name, &types)
                        .or_else(|| crate::funcsig::resolved_result_type(&name, &types))
                        .or_else(|| crate::funcsig::session_reader_result_type(&name, types.len()))
                        .or_else(|| {
                            types
                                .is_empty()
                                .then(|| crate::funcsig::zero_arg_result_type(&name))
                                .flatten()
                        });
                };
                match result {
                    Some(r) => r.to_string(),
                    None => match name.as_str() {
                        "percentile_cont" => {
                            let sort = f.agg_order.first().and_then(|o| match o.node.as_ref() {
                                Some(N::SortBy(sb)) => sb.node.as_deref(),
                                _ => None,
                            })?;
                            let t = self.typ(sort)?;
                            let elem = if t == "interval" {
                                "interval"
                            } else {
                                "float8"
                            };
                            if is_array(&self.typ(f.args.first()?)?) {
                                format!("{elem}[]")
                            } else {
                                elem.into()
                            }
                        }
                        "percentile_disc" | "mode" => {
                            let sort = f.agg_order.first().and_then(|o| match o.node.as_ref() {
                                Some(N::SortBy(sb)) => sb.node.as_deref(),
                                _ => None,
                            })?;
                            let t = self.typ(sort)?;
                            if name == "percentile_disc" && is_array(&self.typ(f.args.first()?)?) {
                                format!("{t}[]")
                            } else {
                                t
                            }
                        }
                        "sum" => match self.typ(f.args.first()?)?.as_str() {
                            "int2" | "int4" => "int8".into(),
                            "int8" | "numeric" => "numeric".into(),
                            other => other.to_string(),
                        },
                        "avg" => match self.typ(f.args.first()?)?.as_str() {
                            "float4" | "float8" => "float8".into(),
                            _ => "numeric".into(),
                        },
                        "array_agg" => format!("{}[]", self.typ(f.args.first()?)?),
                        "string_agg" => "text".into(),
                        "json_agg" => "json".into(),
                        "jsonb_agg" => "jsonb".into(),
                        "bool_and" | "bool_or" | "every" => "bool".into(),
                        _ => {
                            let t = self.typ(f.args.first()?)?;
                            if t == "unknown" {
                                "text".into()
                            } else {
                                t
                            }
                        }
                    },
                }
            }
            N::CoalesceExpr(c) => self.common_type_dom(&c.args)?,
            N::MinMaxExpr(m) => self.common_type_dom(&m.args)?,
            N::CaseExpr(c) => {
                let mut results: Vec<Node> = c
                    .args
                    .iter()
                    .filter_map(|w| match w.node.as_ref() {
                        Some(N::CaseWhen(cw)) => cw.result.as_deref().cloned(),
                        _ => None,
                    })
                    .collect();
                // No ELSE is an ELSE NULL, which `select_common_type` counts:
                // `CASE ... THEN u.dd END` resolves to the domain's base.
                // It comes first there (`transformCaseExpr`'s `lcons`).
                results.insert(
                    0,
                    c.defresult.as_deref().cloned().unwrap_or_else(null_const),
                );
                self.common_type_dom(&results)?
            }
            N::SubLink(s) => match SubLinkType::try_from(s.sub_link_type).ok()? {
                SubLinkType::ExistsSublink | SubLinkType::AnySublink | SubLinkType::AllSublink => {
                    "bool".into()
                }
                SubLinkType::ExprSublink => {
                    let cols = self.subquery_columns(s.subselect.as_deref()?)?;
                    cols.first()?.1.clone()
                }
                SubLinkType::ArraySublink => {
                    let cols = self.subquery_columns(s.subselect.as_deref()?)?;
                    format!("{}[]", cols.first()?.1)
                }
                _ => return None,
            },
            // `transformArrayExpr` types the array by `select_common_type`
            // of its members, so members all of one domain make an array
            // of that domain (`_dint`), printed with no relabel (RP-1226).
            // An element that is itself an `ARRAY[...]` makes the array
            // multi-dimensional, of its sub-arrays' common type
            // (`multidims`): `ARRAY[ARRAY[k]]` is an int4[].
            N::AArrayExpr(a) => {
                let t = self.common_type_dom(&a.elements)?;
                if multidims(a) {
                    t
                } else {
                    format!("{t}[]")
                }
            }
            // `arr[i]`: the element type (a slice keeps the array's).
            // A FieldSelect: the field's type in the argument's row type,
            // a built-in call's OUT column or a composite's attribute
            // (RP-1429).
            N::AIndirection(ind) if field_names(ind).is_some() => {
                if let Some((fname, nargs, field)) = field_of_call(ind) {
                    let out = crate::builtin_out_columns(&fname, nargs)
                        .and_then(|cols| cols.into_iter().find(|(c, _)| *c == field));
                    if let Some((_, t)) = out {
                        return Some(t);
                    }
                }
                let mut t = self.typ(ind.arg.as_deref()?)?;
                for field in field_names(ind)? {
                    t = crate::user_composite_fields(&t)?
                        .into_iter()
                        .find(|(c, _)| *c == field)?
                        .1;
                }
                t
            }
            N::AIndirection(ind) => {
                let t = self.typ(ind.arg.as_deref()?)?;
                // A jsonb subscript's result is jsonb, and it takes no slice.
                if t == "jsonb" {
                    return ind
                        .indirection
                        .iter()
                        .all(|i| matches!(i.node.as_ref(), Some(N::AIndices(x)) if !x.is_slice))
                        .then_some(t);
                }
                let elem = t.strip_suffix("[]")?.to_string();
                let mut slice = false;
                for i in &ind.indirection {
                    match i.node.as_ref()? {
                        N::AIndices(x) => slice |= x.is_slice,
                        _ => return None,
                    }
                }
                if slice {
                    t
                } else {
                    elem
                }
            }
            N::RowExpr(_) => "record".into(),
            N::SqlvalueFunction(v) => {
                use pg_query::protobuf::SqlValueFunctionOp as Op;
                match Op::try_from(v.op).ok()? {
                    Op::SvfopCurrentDate => "date".into(),
                    Op::SvfopCurrentTimestamp | Op::SvfopCurrentTimestampN => "timestamptz".into(),
                    Op::SvfopLocaltimestamp | Op::SvfopLocaltimestampN => "timestamp".into(),
                    Op::SvfopCurrentTime | Op::SvfopCurrentTimeN => "timetz".into(),
                    Op::SvfopLocaltime | Op::SvfopLocaltimeN => "time".into(),
                    _ => "name".into(),
                }
            }
            _ => return None,
        })
    }

    /// `select_common_type` where the result may be a domain: expressions
    /// all of exactly one type resolve to it, a domain included -- "the
    /// only way that we will resolve the result as being a domain type" --
    /// and any other mix to [`Self::common_type`] over their base types,
    /// to which `coerce_to_common_type` relabels a domain member
    /// (`COALESCE((u.dd)::integer, 0)`, RP-1095).
    fn common_type_dom(&mut self, nodes: &[Node]) -> Option<String> {
        let mut first: Option<String> = None;
        let mut same = true;
        for n in nodes {
            let t = self.typ_dom(n)?;
            match &first {
                None => first = Some(t),
                Some(f) => same &= *f == t,
            }
        }
        match first {
            Some(t)
                if same
                    && t != "unknown"
                    && (domain_base(&t).is_some() || domain_array_base(&t).is_some()) =>
            {
                Some(t)
            }
            _ => self.common_type(nodes),
        }
    }

    /// The type several expressions resolve to (`select_common_type`), with
    /// an untyped literal taking the others' type, and all-unknown as text.
    /// A domain is reduced to its base (`getBaseType`), an array of one is
    /// not: it is no domain itself (RP-1353).
    fn common_type(&mut self, nodes: &[Node]) -> Option<String> {
        let mut out: Option<String> = None;
        for n in nodes {
            let t = self.typ_dom(n)?;
            let t = domain_base(&t).unwrap_or(t);
            if t == "unknown" {
                continue;
            }
            out = Some(match out {
                None => t,
                Some(o) => meet_types(&o, &t)?,
            });
        }
        Some(out.unwrap_or_else(|| "text".into()))
    }

    /// An arithmetic or string operator: `(left coerced to, right coerced
    /// to, result)`, empty meaning "as is".
    fn arith_result(op: &str, l: &str, r: &str) -> Option<(String, String, String)> {
        // An operator of the `vector` extension: an untyped literal beside a
        // vector is one.
        if crate::vector::is_vector_type(l) || crate::vector::is_vector_type(r) {
            let result = crate::vector::static_operator_type(op, Some(l), Some(r))?;
            let side = |own: &str, other: &str| match own {
                "unknown" => other.to_string(),
                _ => String::new(),
            };
            return Some((side(l, r), side(r, l), result.into()));
        }
        if op == "||" {
            // Arrays: `anyarray || anyarray`, `anyarray || anyelement`,
            // `anyelement || anyarray` -- the element types must agree.
            if is_array(l) || is_array(r) {
                let el = |t: &str| t.strip_suffix("[]").unwrap_or(t).to_string();
                if el(l) != el(r) {
                    return None;
                }
                let res = if is_array(l) { l } else { r };
                return Some((String::new(), String::new(), res.to_string()));
            }
            // `text || anynonarray` / `anynonarray || text`: the non-string
            // side is taken as it is (`textanycat`), a string one as text,
            // an untyped literal included (`a || 'x'` is `anytextcat`),
            // unless the other side's type has a `||` of its own, which
            // the literal takes (`bytea || 'x'` is `byteacat`).
            let side = |t: &str, other: &str| -> Option<&'static str> {
                if t == "text" {
                    Some("")
                } else if is_stringish(t) {
                    Some("text")
                } else if is_stringish(other)
                    && !(other == "unknown" && crate::funcsig::has_own_concat(t))
                {
                    Some("")
                } else {
                    None
                }
            };
            let lt = side(l, r)?;
            let rt = side(r, l)?;
            return Some((lt.into(), rt.into(), "text".into()));
        }
        if op == "^" {
            // `numeric ^ numeric` when either side is numeric, else float8.
            let meet = if (l == "numeric" || r == "numeric")
                && !l.starts_with("float")
                && !r.starts_with("float")
            {
                "numeric"
            } else {
                "float8"
            };
            if !is_numberish(l) || !is_numberish(r) {
                return None;
            }
            let lt = if l == meet { "" } else { meet };
            let rt = if r == meet { "" } else { meet };
            return Some((lt.into(), rt.into(), meet.into()));
        }
        // The integer bitwise operators exist per width only (`int4and`
        // ...): mixed widths meet at the wider, which the narrower side is
        // cast to; an untyped literal takes the other side's type.
        if matches!(op, "&" | "|" | "#") {
            let rank = |t: &str| match t {
                "int2" => Some(0),
                "int4" => Some(1),
                "int8" => Some(2),
                _ => None,
            };
            if r == "unknown" && rank(l).is_some() {
                return Some((String::new(), l.into(), l.into()));
            }
            if l == "unknown" && rank(r).is_some() {
                return Some((r.into(), String::new(), r.into()));
            }
            let wide = if rank(l)? >= rank(r)? { l } else { r };
            let lt = if l == wide { "" } else { wide };
            let rt = if r == wide { "" } else { wide };
            return Some((lt.into(), rt.into(), wide.into()));
        }
        if matches!(op, "+" | "-" | "*" | "/" | "%") {
            if let Some((meet, cast)) = numeric_meet(l, r) {
                if !cast {
                    let w = |x: &str| match x {
                        "int2" => 1,
                        "int4" => 2,
                        _ => 3,
                    };
                    let res = if w(l) >= w(r) { l } else { r };
                    return Some((String::new(), String::new(), res.to_string()));
                }
                return Some((
                    float_side(l, meet).into(),
                    float_side(r, meet).into(),
                    meet.into(),
                ));
            }
            // date +/- integer is a date; date - date an integer.
            return match (l, r, op) {
                ("date", "int4", "+" | "-") | ("int4", "date", "+") => {
                    Some((String::new(), String::new(), "date".into()))
                }
                ("date", "date", "-") => Some((String::new(), String::new(), "int4".into())),
                ("timestamptz" | "timestamp", "interval", "+" | "-") => {
                    Some((String::new(), String::new(), l.into()))
                }
                ("interval", "timestamptz" | "timestamp", "+") => {
                    Some((String::new(), String::new(), r.into()))
                }
                // date +/- interval is a timestamp (`date_pl_interval`).
                ("date", "interval", "+" | "-") | ("interval", "date", "+") => {
                    Some((String::new(), String::new(), "timestamp".into()))
                }
                ("interval", "interval", "+" | "-") => {
                    Some((String::new(), String::new(), "interval".into()))
                }
                // interval * / number: `interval_mul(interval, float8)`.
                ("interval", n, "*" | "/") if is_numberish(n) => {
                    let nt = if n == "float8" { "" } else { "float8" };
                    Some((String::new(), nt.into(), "interval".into()))
                }
                (n, "interval", "*") if is_numberish(n) => {
                    let nt = if n == "float8" { "" } else { "float8" };
                    Some((nt.into(), String::new(), "interval".into()))
                }
                // A difference of two instants is an interval, the
                // narrower side widened (date -> timestamp -> timestamptz).
                (l, r, "-")
                    if matches!(l, "date" | "timestamp" | "timestamptz")
                        && matches!(r, "date" | "timestamp" | "timestamptz")
                        && (l != "date" || r != "date") =>
                {
                    let rank = |t: &str| match t {
                        "date" => 0,
                        "timestamp" => 1,
                        _ => 2,
                    };
                    let wide = if rank(l) >= rank(r) { l } else { r };
                    let lt = if l == wide { "" } else { wide };
                    let rt = if r == wide { "" } else { wide };
                    Some((lt.into(), rt.into(), "interval".into()))
                }
                (_, "unknown", _) if is_numberish(l) => Some((String::new(), l.into(), l.into())),
                _ => None,
            };
        }
        None
    }

    /// The coercions a comparison puts on its operands.
    fn compare_coercion(l: &str, r: &str) -> Option<(String, String)> {
        if l == r {
            if l == "varchar" {
                return Some(("text".into(), "text".into()));
            }
            if l == "unknown" {
                return Some(("text".into(), "text".into()));
            }
            // The `reg*` alias types have no `=` of their own: two of them
            // meet as `oid` (`oideq`) over binary-coercible casts, which
            // ruleutils prints (PostgreSQL 15.19, RP-941).
            if is_reg_alias(l) {
                return Some(("oid".into(), "oid".into()));
            }
            return Some((String::new(), String::new()));
        }
        // An untyped literal takes the other side's type when that type has
        // an `=` of its own (`binary_oper_exact`): `name = name` exists, so
        // a name stays a name; `varchar` has none and meets as text.
        if l == "unknown" {
            let t = match r {
                "varchar" => "text",
                other => other,
            };
            let rt = if t == r { "" } else { t };
            return Some((t.into(), rt.into()));
        }
        if r == "unknown" {
            let t = match l {
                "varchar" => "text",
                other => other,
            };
            let lt = if t == l { "" } else { t };
            return Some((lt.into(), t.into()));
        }
        // `oid` meets an integer through the implicit cast to `oid`
        // (`oideq`): the integer side is coerced, a constant folded into
        // an `oid` literal (`'1259'::oid`).
        if l == "oid" && is_int(r) {
            return Some((String::new(), "oid".into()));
        }
        // An `oid` meets a `reg*` alias at `oideq`, the alias relabelled
        // to `oid`: `(d.classid = ('pg_proc'::regclass)::oid)`.
        if l == "oid" && is_reg_alias(r) {
            return Some((String::new(), "oid".into()));
        }
        if r == "oid" && is_reg_alias(l) {
            return Some(("oid".into(), String::new()));
        }
        if r == "oid" && is_int(l) {
            return Some(("oid".into(), String::new()));
        }
        if let Some((meet, cast)) = numeric_meet(l, r) {
            if !cast || (is_int(l) && is_int(r)) {
                return Some((String::new(), String::new()));
            }
            return Some((float_side(l, meet).into(), float_side(r, meet).into()));
        }
        if is_stringish(l) && is_stringish(r) {
            // `text = name` and `name = text` are operators of their own
            // (PostgreSQL 12+): a name meeting text, or varchar-as-text,
            // stays a name.
            let keep = |t: &str| t == "text" || t == "name";
            // A `char(n)` meets a name through them too, cast to `text`
            // (`(c)::text >= 'x'::name`, RP-1586).
            let text_side = |t: &str| matches!(t, "text" | "varchar" | "bpchar");
            // `varchar` meets `char(n)` through `bpchareq`, the varchar
            // side relabelled to `bpchar` (PostgreSQL 15.19, RP-738).
            if l == "varchar" && r == "bpchar" {
                return Some(("bpchar".into(), String::new()));
            }
            if l == "bpchar" && r == "varchar" {
                return Some((String::new(), "bpchar".into()));
            }
            let (lt, rt) = if (l == "name" && text_side(r)) || (r == "name" && text_side(l)) {
                (
                    if keep(l) { "" } else { "text" },
                    if keep(r) { "" } else { "text" },
                )
            } else {
                (
                    if l == "text" { "" } else { "text" },
                    if r == "text" { "" } else { "text" },
                )
            };
            return Some((lt.into(), rt.into()));
        }
        // date / timestamp / timestamptz compare across one another with
        // operators of their own (`date_lt_timestamp` ...): no cast.
        let datetime = |t: &str| matches!(t, "date" | "timestamp" | "timestamptz");
        if datetime(l) && datetime(r) {
            return Some((String::new(), String::new()));
        }
        None
    }

    // ------------------------------------------------------------------
    // Expressions
    // ------------------------------------------------------------------

    /// Print `n`, coerced to `want` when that differs from its own type,
    /// directly (as `get_rule_expr` does).
    fn expr_as(&mut self, n: &Node, want: &str) -> Option<()> {
        self.child(n, want, Parent::Direct)
    }

    /// One subscript of `printSubscripts`, coerced to `want`: the coercion
    /// is an implicit cast, which `get_rule_expr(.., false)` leaves out
    /// (`arr[s]` over a smallint, where an operator's shows). A constant is
    /// of the wanted type: an untyped literal always, a number once
    /// `eval_const_expressions` has folded its cast.
    fn subscript(&mut self, n: &Node, want: &str) -> Option<()> {
        if self.typ_dom(n)? == "unknown" {
            return self.const_as(n, want);
        }
        if self.fold_consts && want == "int4" {
            let constant = match n.node.as_ref() {
                Some(N::TypeCast(tc)) if matches!(self.typ(n)?.as_str(), "int2" | "int8") => {
                    tc.arg.as_deref()?
                }
                _ => n,
            };
            if let Some(text) = folded_numeric_cast(constant, want) {
                self.const_number(&text, want);
                return Some(());
            }
        }
        self.expr(n)
    }

    /// `get_rule_expr_paren`: `n` inside `parent`, coerced to `want`.
    fn child(&mut self, n: &Node, want: &str, parent: Parent<'_>) -> Option<()> {
        // A planned COLLATE is no CollateExpr (RP-1971).
        if self.fold_consts {
            if let Some(N::CollateClause(c)) = n.node.as_ref() {
                return self.planned_collate(c, want, parent, true);
            }
        }
        // Integer arithmetic over constants is folded by
        // `eval_const_expressions` into one constant (`e.a + 2 * 3` plans
        // as `e.a + 6`), and so is its coercion to the operator's type
        // (RP-1391).
        if self.fold_consts {
            if let Some(text) = self.folded_int_text(n, want) {
                self.buf.push_str(&text);
                return Some(());
            }
            // So is any other operator of the folded types over constants
            // (`1.5 * 2` is `3.0`, `'v' || '1'` is `'v1'::text`, RP-1937).
            if let Some(text) = self.folded_op_text(n, want) {
                self.buf.push_str(&text);
                return Some(());
            }
        }
        if !want.is_empty() {
            // A domain coerced to its base is a RelabelType that prints.
            let own = self.typ_dom(n)?;
            if own == "unknown" {
                // An untyped literal or NULL takes the wanted type directly.
                return self.const_as(n, want);
            }
            // A cast between binary-compatible types is a RelabelType, and
            // `eval_const_expressions` collapses a chain of them into one
            // relabel to the wanted type, none when the innermost operand
            // already has it: `b::varchar <> 'x'` over a text `b` plans
            // as `b <> 'x'::text` (RP-912).
            if self.fold_consts && own != want && binary_coercible(&own, want) {
                if let Some(N::TypeCast(tc)) = n.node.as_ref() {
                    let typmod = tc
                        .type_name
                        .as_ref()
                        .map_or(0, crate::declared_typmod_public);
                    if let (Some(arg), true) = (tc.arg.as_deref(), typmod < 0) {
                        if self
                            .typ(arg)
                            .is_some_and(|t| t == want || binary_coercible(&t, want))
                        {
                            return self.child(arg, want, parent);
                        }
                    }
                }
            }
            if own != want {
                // `eval_const_expressions` folds a relabelled `reg*`
                // constant into an `oid` one, which is not modelled here.
                if self.fold_consts && want == "oid" && is_reg_alias(&own) {
                    return None;
                }
                if self.fold_consts && want == "oid" {
                    if let Some(N::AConst(c)) = n.node.as_ref() {
                        if let Some(Val::Ival(i)) = c.val.as_ref() {
                            self.buf.push_str(&format!("'{}'::oid", i.ival));
                            return Some(());
                        }
                    }
                }
                // A cast constant coerced to its operator's type is one
                // constant of that type, the coercion folded with the cast
                // (`c >= 'x19'::varchar` over a `char(5)` is `c >=
                // 'x19'::bpchar`, PostgreSQL 15.20).
                if self.fold_consts && matches!(n.node.as_ref(), Some(N::TypeCast(_))) {
                    let coerced = Node {
                        node: Some(N::TypeCast(Box::new(pg_query::protobuf::TypeCast {
                            arg: Some(Box::new(n.clone())),
                            type_name: Some(crate::type_name_node(want)),
                            location: -1,
                        }))),
                    };
                    let label = crate::scalar::format_type_text_public(want, Some(-1));
                    if self.folded_const_cast(&coerced, want, -1, &label)? {
                        return Some(());
                    }
                }
                // A constant coerced to its operator's type is folded by
                // `eval_const_expressions` into a constant of that type
                // (RP-407), as a cast written on it is (RP-370).
                if self.fold_consts {
                    if let Some(text) = folded_numeric_cast(n, want) {
                        match want {
                            "int4" => self.const_number(&text, want),
                            _ => self.buf.push_str(&format!(
                                "{}::{}",
                                simple_quote_literal(&text),
                                display_type(want)
                            )),
                        }
                        return Some(());
                    }
                }
                if self.pretty {
                    self.child(n, "", Parent::Cast)?;
                    self.buf.push_str(&format!("::{}", display_type(want)));
                } else {
                    self.buf.push('(');
                    self.expr(n)?;
                    self.buf.push_str(&format!(")::{}", display_type(want)));
                }
                return Some(());
            }
        }
        if self.pretty && parent != Parent::Direct && !self.simple(n, parent) {
            self.buf.push('(');
            self.expr(n)?;
            self.buf.push(')');
            return Some(());
        }
        self.expr(n)
    }

    /// ruleutils' `isSimpleNode`: can `n` go inside `parent` unparenthesised?
    fn simple(&mut self, n: &Node, parent: Parent<'_>) -> bool {
        // The parents under which an operator-like node needs none.
        let group = |parent: Parent<'_>| matches!(parent, Parent::Bool(_));
        match n.node.as_ref() {
            Some(
                N::ColumnRef(_)
                | N::AConst(_)
                | N::ParamRef(_)
                | N::FuncCall(_)
                | N::CoalesceExpr(_)
                | N::MinMaxExpr(_)
                | N::CaseExpr(_)
                | N::AArrayExpr(_)
                | N::SqlvalueFunction(_)
                | N::AIndirection(_)
                | N::TypeCast(_),
            ) => true,
            // A row comparison by an ordering operator is a RowCompareExpr,
            // which no parent takes bare.
            Some(N::AExpr(e))
                if matches!(
                    (
                        e.lexpr.as_deref().and_then(|x| x.node.as_ref()),
                        e.rexpr.as_deref().and_then(|x| x.node.as_ref())
                    ),
                    (Some(N::RowExpr(_)), Some(N::RowExpr(_)))
                ) && matches!(
                    crate::operator_name(e).unwrap_or(""),
                    "<" | "<=" | ">" | ">="
                ) =>
            {
                false
            }
            // A row `=` (`<>`) of several fields is an AND (OR) of the
            // pairs (`make_row_comparison_op`).
            Some(N::AExpr(e))
                if matches!(
                    (
                        e.lexpr.as_deref().and_then(|x| x.node.as_ref()),
                        e.rexpr.as_deref().and_then(|x| x.node.as_ref())
                    ),
                    (Some(N::RowExpr(l)), Some(N::RowExpr(_))) if l.args.len() > 1
                ) && e.kind == AExprKind::AexprOp as i32 =>
            {
                match crate::operator_name(e).unwrap_or("") {
                    "=" => bool_simple(BoolExprType::AndExpr, parent),
                    "<>" | "!=" => bool_simple(BoolExprType::OrExpr, parent),
                    _ => false,
                }
            }
            Some(N::AExpr(e)) => match AExprKind::try_from(e.kind) {
                Ok(AExprKind::AexprNullif) => true,
                Ok(AExprKind::AexprOp | AExprKind::AexprLike | AExprKind::AexprIlike) => {
                    if let Parent::Op(pop, first) = parent {
                        let op = crate::operator_name(e).unwrap_or("");
                        let (c, p) = (arith_priority(op), arith_priority(pop));
                        if c == 0 || p == 0 || e.lexpr.is_none() {
                            return false;
                        }
                        return match c.cmp(&p) {
                            std::cmp::Ordering::Greater => true,
                            std::cmp::Ordering::Less => false,
                            std::cmp::Ordering::Equal => first,
                        };
                    }
                    group(parent)
                }
                Ok(AExprKind::AexprDistinct) => group(parent),
                // An IN list is what `transformAExprIn` made of it: a
                // BoolExpr of several comparisons, a lone ScalarArrayOpExpr
                // (simple under nothing), or one plain operator.
                Ok(AExprKind::AexprIn) => match self.in_shape(e) {
                    Some(shape) if shape.terms() > 1 => bool_simple(in_chain_type(e), parent),
                    Some(InShape { array: None, rest }) => match rest.as_slice() {
                        [only] => {
                            let term = in_term(e, only.clone());
                            self.simple(&term, parent)
                        }
                        _ => false,
                    },
                    _ => false,
                },
                Ok(AExprKind::AexprNotDistinct) => bool_simple(BoolExprType::NotExpr, parent),
                Ok(AExprKind::AexprSimilar) => group(parent),
                Ok(AExprKind::AexprBetweenSym) => bool_simple(BoolExprType::OrExpr, parent),
                Ok(AExprKind::AexprNotBetweenSym) => bool_simple(BoolExprType::AndExpr, parent),
                Ok(AExprKind::AexprBetween | AExprKind::AexprNotBetween) => {
                    // An AND (or OR) of two comparisons.
                    let own = if e.kind == AExprKind::AexprBetween as i32 {
                        BoolExprType::AndExpr
                    } else {
                        BoolExprType::OrExpr
                    };
                    bool_simple(own, parent)
                }
                _ => false,
            },
            Some(N::SubLink(_) | N::NullTest(_) | N::BooleanTest(_)) => group(parent),
            Some(N::BoolExpr(b)) => match BoolExprType::try_from(b.boolop) {
                Ok(t) => bool_simple(t, parent),
                Err(_) => false,
            },
            _ => false,
        }
    }

    /// An untyped literal or NULL, as a constant of type `t`.
    fn const_as(&mut self, n: &Node, t: &str) -> Option<()> {
        match n.node.as_ref()? {
            N::AConst(c) => match c.val.as_ref() {
                None => self.buf.push_str(&format!("NULL::{}", display_type(t))),
                Some(Val::Sval(s)) => {
                    let lit = s.sval.clone();
                    match t {
                        "int2" | "int4" | "int8" => {
                            let v: i64 = lit.trim().parse().ok()?;
                            self.const_number(&v.to_string(), t);
                        }
                        "numeric" => {
                            lit.trim().parse::<f64>().ok()?;
                            self.const_number(lit.trim(), t);
                        }
                        "bool" => {
                            let b = match lit.trim().to_ascii_lowercase().as_str() {
                                "t" | "true" | "yes" | "on" | "1" => "true",
                                "f" | "false" | "no" | "off" | "0" => "false",
                                _ => return None,
                            };
                            self.buf.push_str(b);
                        }
                        // A `regtype` constant prints as `regtypeout` does,
                        // the type's canonical name (`'int4'` is `'integer'`);
                        // a `regclass` one as `regclassout`, qualified only
                        // when the search path does not find it
                        // (`'pg_catalog.pg_proc'` is `'pg_proc'`).
                        "regtype" | "regclass" => {
                            let v = crate::cast_value(bson::Bson::String(lit.clone()), t).ok()?;
                            let text = match crate::cast_value(v, "text").ok()? {
                                bson::Bson::String(text) => text,
                                _ => return None,
                            };
                            self.buf
                                .push_str(&format!("{}::{t}", simple_quote_literal(&text)));
                        }
                        // A date / time constant prints in its type's output
                        // form (`'2020-01-01 00:00:00'::timestamp ...`).
                        "timestamp" | "date" | "time" => {
                            let v = crate::cast_value(bson::Bson::String(lit.clone()), t).ok()?;
                            let text = crate::cast_value(v, "text").ok()?;
                            let bson::Bson::String(text) = text else {
                                return None;
                            };
                            self.buf.push_str(&format!(
                                "{}::{}",
                                simple_quote_literal(&text),
                                display_type(t)
                            ));
                        }
                        // A text-search constant prints as `tsqueryout` /
                        // `tsvectorout` give it, quoted again (`'a'::tsquery`
                        // is `'''a'''::tsquery`, RP-1781).
                        "tsquery" | "tsvector" => {
                            let v = crate::cast_value(bson::Bson::String(lit.clone()), t).ok()?;
                            let bson::Bson::String(text) = v else {
                                return None;
                            };
                            self.buf
                                .push_str(&format!("{}::{t}", simple_quote_literal(&text)));
                        }
                        // An interval constant prints as interval's output.
                        "interval" => {
                            let v = crate::cast_value(bson::Bson::String(lit.clone()), "interval")
                                .ok()?;
                            self.buf.push_str(&format!(
                                "{}::interval",
                                simple_quote_literal(&crate::value_text(&v))
                            ));
                        }
                        // An array constant prints as `array_out` gives it
                        // (`'{ 1 }'` is `'{1}'::integer[]`).
                        _ if is_array(t) => {
                            let v = crate::cast_value(bson::Bson::String(lit.clone()), t).ok()?;
                            let text = crate::cast_value(v, "text").ok()?;
                            let bson::Bson::String(text) = text else {
                                return None;
                            };
                            self.buf.push_str(&format!(
                                "{}::{}",
                                simple_quote_literal(&text),
                                display_type(t)
                            ));
                        }
                        // A jsonb constant prints as jsonb's output form.
                        "jsonb" => {
                            let v = crate::json::parse(&lit).ok()?;
                            self.buf.push_str(&format!(
                                "{}::jsonb",
                                simple_quote_literal(&crate::json::render_jsonb(&v))
                            ));
                        }
                        // And a jsonpath one as `jsonpath_out`'s
                        // (`'$."a"?(@ > 5)'::jsonpath`).
                        "jsonpath" => {
                            let p = crate::jsonpath::parse(&lit).ok()?;
                            self.buf.push_str(&format!(
                                "{}::jsonpath",
                                simple_quote_literal(&crate::jsonpath::render(&p))
                            ));
                        }
                        _ => self.buf.push_str(&format!(
                            "{}::{}",
                            simple_quote_literal(&lit),
                            display_type(t)
                        )),
                    }
                }
                _ => return None,
            },
            _ => return None,
        }
        Some(())
    }

    /// `get_const_expr` for a number: bare when it reads back as its type,
    /// quoted and labelled otherwise (a `bigint`, `smallint` or integral
    /// `numeric` too, RP-1601).
    /// The constant an integer operator tree over constants folds to
    /// ([`crate::int_fold`]), coerced to `want` (its own type when empty),
    /// as `get_const_expr` prints it: `6`, `'6'::bigint`, `'-6'::integer`.
    /// `None` when `n` does not fold, or `want` is a type its coercion is
    /// not reproduced for.
    fn folded_int_text(&self, n: &Node, want: &str) -> Option<String> {
        let (v, own) = crate::int_fold::folded_int_op(n)?;
        let t = if want.is_empty() { own.name() } else { want };
        let text = match t {
            "int2" => i16::try_from(v).ok()?.to_string(),
            "int4" => i32::try_from(v).ok()?.to_string(),
            "int8" | "numeric" => v.to_string(),
            "float8" => float8_text(v as f64),
            _ => return None,
        };
        let bare = match t {
            "int4" => true,
            "numeric" => text.contains(['.', 'e', 'E']),
            _ => false,
        };
        Some(if bare && !text.starts_with('-') {
            text
        } else {
            format!("'{text}'::{}", display_type(t))
        })
    }

    /// The constant an operator tree over constants folds to
    /// ([`crate::int_fold::folded_const_op`]), coerced to `want` (its own
    /// type when empty), as `get_const_expr` prints a Const of that type:
    /// an `integer` bare unless negative, a `numeric` bare where it reads
    /// as a float and is not negative, a `boolean` as `true` / `false`,
    /// anything else quoted and labelled (`'v1'::text`, `'3'::double
    /// precision`).
    fn folded_op_text(&mut self, n: &Node, want: &str) -> Option<String> {
        let v = crate::int_fold::folded_const_op(n)?;
        let own = self.typ(n)?;
        let t = if want.is_empty() {
            own.clone()
        } else {
            want.to_string()
        };
        let v = if t == own {
            v
        } else {
            crate::cast_value(v, &t).ok()?
        };
        if matches!(v, bson::Bson::Null) {
            return None;
        }
        let text = match &v {
            bson::Bson::String(s) => s.clone(),
            v => crate::typeout::iso_output_text(v, &t),
        };
        let bare = match t.as_str() {
            "int4" => !text.starts_with('-'),
            "numeric" => {
                text.starts_with(|c: char| c.is_ascii_digit()) && text.contains(['.', 'e', 'E'])
            }
            "bool" => return Some(text),
            _ => false,
        };
        Some(if bare {
            text
        } else {
            format!("{}::{}", simple_quote_literal(&text), display_type(&t))
        })
    }

    /// A chain of casts over a literal as the one constant
    /// `eval_const_expressions` folds it to, the last cast's modifier
    /// applied (`coerce_type_typmod`, explicit: a `char(n)` truncated and
    /// padded, a `numeric(p,s)` rounded), printed as `get_const_expr`
    /// prints a Const of the last cast's type and modifier: `'x19
    /// '::character(5)` for `'x19'::char(5)`, `'x1'::bpchar` for
    /// `'x19'::varchar(2)::bpchar`, `1.2::numeric(5,1)` (PostgreSQL 15.20).
    /// False for a shape it leaves to the other cases: a single cast with
    /// no modifier, which they already fold, or a type outside the strings
    /// and numbers.
    fn folded_const_cast(
        &mut self,
        n: &Node,
        target: &str,
        typmod: i32,
        label: &str,
    ) -> Option<bool> {
        const FOLDED: &[&str] = &[
            "bpchar", "varchar", "text", "name", "numeric", "int2", "int4", "int8",
        ];
        if !self.fold_consts || !FOLDED.contains(&target) {
            return Some(false);
        }
        let mut depth = 0;
        let mut leaf = n;
        while let Some(N::TypeCast(tc)) = leaf.node.as_ref() {
            let tn = tc.type_name.as_ref()?;
            if !FOLDED.contains(&base_type(&crate::type_name_of(tn)).as_str()) {
                return Some(false);
            }
            depth += 1;
            leaf = tc.arg.as_deref()?;
        }
        let Some(N::AConst(c)) = leaf.node.as_ref() else {
            return Some(false);
        };
        if c.isnull || (depth < 2 && typmod < 0) {
            return Some(false);
        }
        let Ok(value) = crate::const_value(n, &[]) else {
            return Some(false);
        };
        let text = match value {
            bson::Bson::String(s) => s,
            bson::Bson::Int32(v) => v.to_string(),
            bson::Bson::Int64(v) => v.to_string(),
            v @ bson::Bson::Decimal128(_) => match crate::cast_value(v, "text") {
                Ok(bson::Bson::String(s)) => s,
                _ => return Some(false),
            },
            _ => return Some(false),
        };
        match target {
            "int4" => self.const_number(&text, target),
            // `get_const_expr`: a numeric reading as a float is written
            // bare, and labelled where it carries a modifier.
            "numeric"
                if text.starts_with(|c: char| c.is_ascii_digit())
                    && text.contains(['.', 'e', 'E']) =>
            {
                self.buf.push_str(&text);
                if typmod >= 0 {
                    self.buf.push_str(&format!("::{label}"));
                }
            }
            _ => self
                .buf
                .push_str(&format!("{}::{label}", simple_quote_literal(&text))),
        }
        Some(true)
    }

    fn const_number(&mut self, text: &str, t: &str) {
        let label = display_type(t);
        let bare = match t {
            "int4" => true,
            "numeric" => text.contains(['.', 'e', 'E']),
            _ => false,
        };
        if bare && !text.starts_with('-') {
            self.buf.push_str(text);
        } else {
            self.buf.push_str(&format!("'{text}'::{label}"));
        }
    }

    fn expr(&mut self, n: &Node) -> Option<()> {
        // A vector no row changes is one constant in a plan.
        if self.fold_consts && crate::vector::in_use() {
            if let Some(text) = crate::vector::fixed_text(n) {
                let label = display_type(crate::vector::type_ref());
                self.buf.push_str(&format!("'{text}'::{label}"));
                return Some(());
            }
        }
        match n.node.as_ref()? {
            N::ColumnRef(c) => {
                // A whole-row Var prints qualified even where columns do not.
                if let Some((rel, _)) = self.whole_row(c) {
                    self.buf.push_str(&format!("{}.*", q(&rel)));
                    return Some(());
                }
                let fields = names(&c.fields);
                let (rel, col, _) = self.resolve(&fields)?;
                // A joined row's column, `alias<US>column`, is a Var of
                // that relation, which `get_variable` qualifies, the plan's
                // range table holding more than one (RP-1338). A USING
                // join's merged column (no alias) is no Var printed here.
                if let Some((alias, name)) = col.split_once(crate::joins::SEP) {
                    if alias.is_empty() {
                        let (_, text) = self.merged.iter().find(|(k, _)| *k == col)?;
                        self.buf.push_str(text);
                        return Some(());
                    }
                    if name.contains(crate::joins::SEP) {
                        return None;
                    }
                    self.buf.push_str(&format!("{}.{}", q(alias), q(name)));
                    return Some(());
                }
                if self.unqualified || rel.is_empty() || self.bare_rel.as_ref() == Some(&rel) {
                    self.buf.push_str(&q(&col));
                } else {
                    self.buf.push_str(&format!("{}.{}", q(&rel), q(&col)));
                }
            }
            N::AConst(c) => match c.val.as_ref() {
                None => self.buf.push_str("NULL::text"),
                Some(Val::Ival(i)) => self.const_number(&i.ival.to_string(), "int4"),
                Some(Val::Fval(f)) => {
                    let t = self.typ(n)?;
                    self.const_number(&f.fval, &t)
                }
                Some(Val::Boolval(b)) => {
                    self.buf.push_str(if b.boolval { "true" } else { "false" })
                }
                Some(Val::Sval(s)) => self
                    .buf
                    .push_str(&format!("{}::text", simple_quote_literal(&s.sval))),
                Some(Val::Bsval(_)) => return None,
            },
            // A select list's InitPlan output prints as its parameter
            // (RP-1332).
            N::TypeCast(_) if crate::init_plan_param(n).is_some() => {
                let p = crate::init_plan_param(n)?;
                self.buf.push_str(&format!("${p}"));
            }
            N::TypeCast(tc) => {
                let tn = tc.type_name.as_ref()?;
                let target = base_type(&crate::type_name_of(tn));
                let typmod = crate::declared_typmod_public(tn);
                let label = crate::scalar::format_type_text_public(&target, Some(typmod));
                let arg = tc.arg.as_deref()?;
                // A cast of a domain to its base is a RelabelType, never
                // dropped as a cast to the type the input has.
                let own = self.typ_dom(arg)?;
                // A cast to a domain is a `CoerceToDomain` over its input:
                // a literal is first folded into a constant of the base
                // type, and the domain prints as `format_type` names it,
                // qualified when not on the search path. A cast to the
                // type the input already has is no node at all
                // (`coerce_type`): `t::dtxt` over a `dtxt` column is `u.t`.
                if let Some(base) = domain_base(&target) {
                    if own == target {
                        return self.expr(arg);
                    }
                    let label = match information_schema_domain(&target) {
                        Some((domain, _)) => format!("information_schema.{domain}"),
                        None => label,
                    };
                    if !self.pretty {
                        self.buf.push('(');
                    }
                    if own == "unknown" {
                        self.const_as(arg, &base)?;
                    } else if self.pretty {
                        self.child(arg, "", Parent::Cast)?;
                    } else {
                        self.expr(arg)?;
                    }
                    if !self.pretty {
                        self.buf.push(')');
                    }
                    self.buf.push_str(&format!("::{label}"));
                    return Some(());
                }
                if self.folded_const_cast(n, &target, typmod, &label)? {
                    return Some(());
                }
                // A row of constants cast to a composite is the Const of
                // that type `eval_const_expressions` folds it to
                // (`'(1,x)'::w`, RP-1961).
                if let Some(N::RowExpr(r)) = arg.node.as_ref() {
                    if let Some(Some(text)) = self.folded_record(r) {
                        self.buf
                            .push_str(&format!("{}::{label}", simple_quote_literal(&text)));
                        return Some(());
                    }
                    // A RowExpr of an explicit cast prints its type after
                    // it, unparenthesised (`get_rule_expr`'s
                    // `COERCE_EXPLICIT_CAST`): `ROW(a, b)::w`.
                    if target != "record" {
                        // `coerce_record_to_complex` coerces each field
                        // to its column's type: an untyped literal is a
                        // Const of it (`ROW(1, 'x'::text)::w`).
                        let fields = crate::user_composite_fields(&target)
                            .filter(|f| f.len() == r.args.len());
                        match fields {
                            Some(fields) => {
                                self.buf.push_str("ROW(");
                                for (i, (x, (_, ty))) in r.args.iter().zip(&fields).enumerate() {
                                    if i > 0 {
                                        self.buf.push_str(", ");
                                    }
                                    let untyped = matches!(
                                        x.node.as_ref(),
                                        Some(N::AConst(c)) if matches!(c.val, Some(Val::Sval(_)))
                                    );
                                    if untyped {
                                        self.const_as(x, ty)?;
                                    } else {
                                        self.expr(x)?;
                                    }
                                }
                                self.buf.push(')');
                            }
                            None => self.expr(arg)?,
                        }
                        self.buf.push_str(&format!("::{label}"));
                        return Some(());
                    }
                }
                if own == "unknown" {
                    // The parser folds a literal into a constant of the
                    // target type.
                    if typmod >= 0 {
                        if let Some(N::AConst(ac)) = arg.node.as_ref() {
                            if let Some(Val::Sval(s)) = ac.val.as_ref() {
                                self.buf.push_str(&format!(
                                    "{}::{label}",
                                    simple_quote_literal(&s.sval)
                                ));
                                return Some(());
                            }
                        }
                    }
                    return self.const_as(arg, &target);
                }
                if self.folded_array_const(n)? {
                    return Some(());
                }
                // `transformTypeCast` hands an `ARRAY[...]` cast to an array
                // type the target's element type, to which
                // `transformArrayExpr` coerces each member: there is no
                // cast of the whole array (`ARRAY[(u.dd)::integer, ...]`
                // for `array[dd, dd]::int[]`, PostgreSQL 15.20).
                if typmod < 0 {
                    if let (Some(N::AArrayExpr(a)), Some(elem)) =
                        (arg.node.as_ref(), target.strip_suffix("[]"))
                    {
                        // An empty one is an ArrayExpr of the target type,
                        // which `get_rule_expr` labels: `ARRAY[]::integer[]`.
                        if a.elements.is_empty() {
                            self.buf.push_str(&format!("ARRAY[]::{label}"));
                            return Some(());
                        }
                        if !elem.ends_with("[]") {
                            return self.array_expr(a, &target, true);
                        }
                    }
                }
                if own == target && typmod < 0 {
                    return self.expr(arg);
                }
                // `eval_const_expressions` runs a cast of a constant and
                // leaves a Const of the target type, which `get_const_expr`
                // prints in that type's output form: `1::bigint` is the
                // constant `'1'::bigint`, not `(1)::bigint` (RP-370).
                if self.fold_consts && typmod < 0 {
                    if let Some(text) = folded_numeric_cast(arg, &target) {
                        match target.as_str() {
                            "int4" => self.const_number(&text, &target),
                            _ => self
                                .buf
                                .push_str(&format!("{}::{label}", simple_quote_literal(&text))),
                        }
                        return Some(());
                    }
                }
                // `get_coercion_expr`: a constant already of the cast's
                // type, unmodified, prints bare under its length coercion,
                // `1.234::numeric(5,1)` (PostgreSQL 15.20).
                if let Some(N::AConst(c)) = arg.node.as_ref() {
                    if let (Some(Val::Fval(f)), "numeric", "numeric") =
                        (c.val.as_ref(), own.as_str(), target.as_str())
                    {
                        if f.fval.starts_with(|c: char| c.is_ascii_digit()) {
                            self.buf.push_str(&format!("{}::{label}", f.fval));
                        } else {
                            self.buf.push_str(&format!("'{}'::{label}", f.fval));
                        }
                        return Some(());
                    }
                }
                if self.pretty {
                    self.child(arg, "", Parent::Cast)?;
                    self.buf.push_str(&format!("::{label}"));
                } else {
                    self.buf.push('(');
                    self.expr(arg)?;
                    self.buf.push_str(&format!(")::{label}"));
                }
            }
            N::AExpr(e) => self.a_expr(e)?,
            N::BoolExpr(b) => {
                let op = BoolExprType::try_from(b.boolop).ok()?;
                let open = !self.pretty;
                if op == BoolExprType::NotExpr {
                    self.buf.push_str(if open { "(NOT " } else { "NOT " });
                    self.child(b.args.first()?, "", Parent::Bool(op))?;
                    if open {
                        self.buf.push(')');
                    }
                    return Some(());
                }
                let word = if op == BoolExprType::AndExpr {
                    " AND "
                } else {
                    " OR "
                };
                // The analyser flattens nested ANDs (and ORs).
                let mut flat = Vec::new();
                flatten_bool(b, op, &mut flat);
                // The planner flattens an IN list's chain of the same kind
                // into it too (`simplify_or_arguments` / `_and_`).
                let flat: Vec<std::borrow::Cow<'_, Node>> = if self.fold_consts {
                    let mut out = Vec::with_capacity(flat.len());
                    for a in flat {
                        match a.node.as_ref() {
                            Some(N::AExpr(e))
                                if e.kind == AExprKind::AexprIn as i32
                                    && in_chain_type(e) == op =>
                            {
                                match self.in_shape(e) {
                                    Some(shape) if shape.terms() > 1 => out.extend(
                                        self.in_terms(e, shape)
                                            .into_iter()
                                            .map(std::borrow::Cow::Owned),
                                    ),
                                    _ => out.push(std::borrow::Cow::Borrowed(a)),
                                }
                            }
                            _ => out.push(std::borrow::Cow::Borrowed(a)),
                        }
                    }
                    out
                } else {
                    flat.into_iter().map(std::borrow::Cow::Borrowed).collect()
                };
                if open {
                    self.buf.push('(');
                }
                for (i, a) in flat.iter().enumerate() {
                    if i > 0 {
                        self.buf.push_str(word);
                    }
                    self.child(a, "", Parent::Bool(op))?;
                }
                if open {
                    self.buf.push(')');
                }
            }
            // `get_rule_expr`'s CollateExpr: the argument, parenthesised
            // unless simple, then the collation's quoted name, the whole
            // wrapped unless pretty.
            N::CollateClause(c) if self.fold_consts => {
                self.planned_collate(c, "", Parent::Direct, false)?;
            }
            N::CollateClause(c) => {
                let name = c.collname.last().and_then(|n| match n.node.as_ref() {
                    Some(N::String(s)) => Some(s.sval.clone()),
                    _ => None,
                })?;
                let open = !self.pretty;
                if open {
                    self.buf.push('(');
                }
                self.child(c.arg.as_deref()?, "", Parent::Other)?;
                self.buf.push_str(" COLLATE ");
                self.buf.push_str(&crate::scalar::quote_identifier(&name));
                if open {
                    self.buf.push(')');
                }
            }
            N::NullTest(t) => {
                let open = !self.pretty;
                if open {
                    self.buf.push('(');
                }
                self.child(t.arg.as_deref()?, "", Parent::Other)?;
                self.buf.push_str(
                    if NullTestType::try_from(t.nulltesttype).ok()? == NullTestType::IsNull {
                        " IS NULL"
                    } else {
                        " IS NOT NULL"
                    },
                );
                if open {
                    self.buf.push(')');
                }
            }
            N::BooleanTest(t) => {
                let open = !self.pretty;
                if open {
                    self.buf.push('(');
                }
                self.child(t.arg.as_deref()?, "", Parent::Other)?;
                self.buf
                    .push_str(match BoolTestType::try_from(t.booltesttype).ok()? {
                        BoolTestType::IsTrue => " IS TRUE",
                        BoolTestType::IsNotTrue => " IS NOT TRUE",
                        BoolTestType::IsFalse => " IS FALSE",
                        BoolTestType::IsNotFalse => " IS NOT FALSE",
                        BoolTestType::IsUnknown => " IS UNKNOWN",
                        BoolTestType::IsNotUnknown => " IS NOT UNKNOWN",
                        _ => return None,
                    });
                if open {
                    self.buf.push(')');
                }
            }
            N::FuncCall(f) => self.func_call(f)?,
            N::CoalesceExpr(c) => self.variadic_call("COALESCE", &c.args)?,
            N::MinMaxExpr(m) => {
                let word = if m.op == pg_query::protobuf::MinMaxOp::IsGreatest as i32 {
                    "GREATEST"
                } else {
                    "LEAST"
                };
                self.variadic_call(word, &m.args)?
            }
            N::CaseExpr(c) => self.case_expr(c)?,
            N::SubLink(s) => self.sublink(s)?,
            // A row: `eval_const_expressions` folds one of constants to a
            // record Const, which prints as `record_out` gives it
            // (`'(3,x)'::record`); any other is `ROW(...)`, an untyped
            // literal in it bare (`get_rule_expr`'s T_RowExpr, RP-1961).
            N::RowExpr(r) => match self.folded_record(r)? {
                Some(text) => self
                    .buf
                    .push_str(&format!("{}::record", simple_quote_literal(&text))),
                None => {
                    self.buf.push_str("ROW(");
                    for (i, x) in r.args.iter().enumerate() {
                        if i > 0 {
                            self.buf.push_str(", ");
                        }
                        match x.node.as_ref() {
                            Some(N::AConst(c)) if matches!(c.val, Some(Val::Sval(_))) => {
                                let Some(Val::Sval(s)) = c.val.as_ref() else {
                                    return None;
                                };
                                self.buf.push_str(&simple_quote_literal(&s.sval));
                            }
                            _ => self.expr(x)?,
                        }
                    }
                    self.buf.push(')');
                }
            },
            N::AArrayExpr(a) => {
                if self.folded_array_const(n)? {
                    return Some(());
                }
                // An array of one domain keeps its members as they are.
                let t = self.typ_dom(n)?;
                self.array_expr(a, &t, false)?;
            }
            // A FieldSelect: the argument always parenthesised, as
            // ruleutils does unless it is a subscript or another field.
            N::AIndirection(ind) if field_names(ind).is_some() => {
                self.typ(n)?;
                self.buf.push('(');
                self.expr(ind.arg.as_deref()?)?;
                self.buf.push(')');
                for field in field_names(ind)? {
                    self.buf.push_str(&format!(".{}", q(field)));
                }
            }
            N::AIndirection(ind) => {
                let arg = ind.arg.as_deref()?;
                self.typ(n)?;
                let jsonb = self.typ(arg)? == "jsonb";
                // `need_parens` is false over a Var or a FieldSelect:
                // `(t.c).b[2]` (RP-1605).
                let bare = match arg.node.as_ref() {
                    Some(N::ColumnRef(_)) => true,
                    Some(N::AIndirection(f)) => field_names(f).is_some(),
                    _ => false,
                };
                if !bare {
                    self.buf.push('(');
                }
                self.expr(arg)?;
                if !bare {
                    self.buf.push(')');
                }
                for i in &ind.indirection {
                    let Some(N::AIndices(x)) = i.node.as_ref() else {
                        return None;
                    };
                    self.buf.push('[');
                    if x.is_slice {
                        if let Some(lo) = x.lidx.as_deref() {
                            self.subscript(lo, "int4")?;
                        }
                        self.buf.push(':');
                        if let Some(hi) = x.uidx.as_deref() {
                            self.subscript(hi, "int4")?;
                        }
                    } else {
                        use crate::jsonb_subs::{subscript_kind, SubscriptKind};
                        let sub = x.uidx.as_deref()?;
                        let text =
                            jsonb && subscript_kind(&self.typ(sub)?).ok()? == SubscriptKind::Text;
                        self.subscript(sub, if text { "text" } else { "int4" })?;
                    }
                    self.buf.push(']');
                }
            }
            N::SqlvalueFunction(v) => {
                use pg_query::protobuf::SqlValueFunctionOp as Op;
                self.buf.push_str(match Op::try_from(v.op).ok()? {
                    Op::SvfopCurrentDate => "CURRENT_DATE",
                    Op::SvfopCurrentTimestamp => "CURRENT_TIMESTAMP",
                    Op::SvfopLocaltimestamp => "LOCALTIMESTAMP",
                    Op::SvfopCurrentTime => "CURRENT_TIME",
                    Op::SvfopLocaltime => "LOCALTIME",
                    Op::SvfopCurrentUser => "CURRENT_USER",
                    Op::SvfopSessionUser => "SESSION_USER",
                    Op::SvfopUser => "CURRENT_USER",
                    Op::SvfopCurrentRole => "CURRENT_ROLE",
                    _ => return None,
                });
            }
            _ => return None,
        }
        Some(())
    }

    /// The types a binary operator's operands are coerced to, `""` where
    /// one keeps its own: a comparison, a pattern match, else arithmetic.
    fn operator_coercion(op: &str, lt: &str, rt: &str) -> Option<(String, String)> {
        if matches!(op, "=" | "<>" | "!=" | "<" | ">" | "<=" | ">=") {
            Self::compare_coercion(lt, rt)
        } else if matches!(
            op,
            "~~" | "!~~" | "~~*" | "!~~*" | "~" | "~*" | "!~" | "!~*"
        ) {
            Self::string_match_coercion(lt, rt)
        } else {
            let (a, b, _) = Self::arith_result(op, lt, rt)?;
            Some((a, b))
        }
    }

    /// An `ARRAY[...]` of constants, bare or under a cast to a
    /// one-dimensional array type, as the members `eval_const_expressions`
    /// folds it to (RP-1312): its element type, the cast's typmod and the
    /// members' output text. `Some(None)` for any other shape, or when
    /// constants are not folded.
    #[allow(clippy::type_complexity)]
    fn folded_array(&mut self, n: &Node) -> Option<Option<(String, i32, Vec<Option<String>>)>> {
        if !self.fold_consts {
            return Some(None);
        }
        let (a, elem, typmod) = match n.node.as_ref() {
            Some(N::AArrayExpr(a)) => (a, self.typ(n)?.strip_suffix("[]").map(str::to_string), -1),
            Some(N::TypeCast(tc)) => {
                let tn = tc.type_name.as_ref()?;
                let target = base_type(&crate::type_name_of(tn));
                let Some(N::AArrayExpr(a)) = tc.arg.as_deref().and_then(|x| x.node.as_ref()) else {
                    return Some(None);
                };
                (
                    a,
                    target.strip_suffix("[]").map(str::to_string),
                    crate::declared_typmod_public(tn),
                )
            }
            _ => return Some(None),
        };
        let Some(elem) = elem else {
            return Some(None);
        };
        if multidims(a) || elem.ends_with("[]") {
            return Some(None);
        }
        Some(folded_array_values(&a.elements, &elem, typmod).map(|v| (elem, typmod, v)))
    }

    /// A multi-dimensional `ARRAY[...]` of constants, bare or under a
    /// cast, as the one array constant `eval_const_expressions` folds it
    /// to (`ExecEvalArrayExpr` over Consts, RP-1817): `ARRAY[[1, 1], [2,
    /// 2]]` is `'{{1,1},{2,2}}'::integer[]`. Its element type, the cast's
    /// typmod and `array_out`'s text. `Some(None)` for any other shape:
    /// a one-dimensional array, a sub-array that is not an `ARRAY[...]`,
    /// or sub-arrays of different dimensions, which is an error when the
    /// statement runs ("multidimensional arrays must have array
    /// expressions with matching dimensions").
    fn folded_multidim_array(&mut self, n: &Node) -> Option<Option<(String, i32, String)>> {
        if !self.fold_consts {
            return Some(None);
        }
        let (a, elem, typmod) = match n.node.as_ref() {
            Some(N::AArrayExpr(a)) => (a, self.typ(n)?.strip_suffix("[]").map(str::to_string), -1),
            Some(N::TypeCast(tc)) => {
                let tn = tc.type_name.as_ref()?;
                let target = base_type(&crate::type_name_of(tn));
                let Some(N::AArrayExpr(a)) = tc.arg.as_deref().and_then(|x| x.node.as_ref()) else {
                    return Some(None);
                };
                (
                    a,
                    target.strip_suffix("[]").map(str::to_string),
                    crate::declared_typmod_public(tn),
                )
            }
            _ => return Some(None),
        };
        let Some(elem) = elem else {
            return Some(None);
        };
        if !multidims(a) || elem.ends_with("[]") {
            return Some(None);
        }
        Some(multidim_text(a, &elem, typmod).map(|(text, _)| (elem, typmod, text)))
    }

    /// A row of constants as the record Const `eval_const_expressions`
    /// folds it to, in `record_out`'s form (`(3,"x y")`, a NULL field
    /// empty): `Some(None)` for a row that reads anything else, `None` for
    /// a constant whose output is not reproduced here.
    fn folded_record(&mut self, r: &pg_query::protobuf::RowExpr) -> Option<Option<String>> {
        // A stored expression (a view, a CHECK, a default) is printed as
        // parse analysis left it, never folded.
        if !self.fold_consts {
            return Some(None);
        }
        let mut fields: Vec<Option<String>> = Vec::with_capacity(r.args.len());
        for x in &r.args {
            match x.node.as_ref() {
                Some(N::RowExpr(inner)) => match self.folded_record(inner)? {
                    Some(text) => fields.push(Some(text)),
                    None => return Some(None),
                },
                Some(N::AConst(c)) if c.isnull || c.val.is_none() => fields.push(None),
                // An untyped literal stays `unknown`, its text as written.
                Some(N::AConst(c)) if matches!(c.val, Some(Val::Sval(_))) => {
                    let Some(Val::Sval(s)) = c.val.as_ref() else {
                        return None;
                    };
                    fields.push(Some(s.sval.clone()));
                }
                _ if !folded_constant(x) => return Some(None),
                _ => {
                    let ty = self.typ(x)?;
                    let mut v = folded_array_values(std::slice::from_ref(x), &ty, -1)?;
                    fields.push(v.pop()?);
                }
            }
        }
        if fields.is_empty() {
            return Some(None);
        }
        // `record_out`: a field that is empty or holds a quote, a
        // backslash, a parenthesis, a comma or white space is quoted, its
        // quotes and backslashes doubled.
        let field = |f: &Option<String>| match f {
            None => String::new(),
            Some(v)
                if v.is_empty()
                    || v.chars().any(|c| {
                        matches!(c, '"' | '\\' | '(' | ')' | ',') || c.is_ascii_whitespace()
                    }) =>
            {
                format!("\"{}\"", v.replace('\\', "\\\\").replace('"', "\"\""))
            }
            Some(v) => v.clone(),
        };
        Some(Some(format!(
            "({})",
            fields.iter().map(field).collect::<Vec<_>>().join(",")
        )))
    }

    /// Prints `n` as the array constant [`Self::folded_array`] folds it
    /// to, `'{x1,x2}'::bpchar[]`; false when it does not fold.
    fn folded_array_const(&mut self, n: &Node) -> Option<bool> {
        if let Some((elem, typmod, text)) = self.folded_multidim_array(n)? {
            let label = crate::scalar::format_type_text_public(&format!("{elem}[]"), Some(typmod));
            self.buf
                .push_str(&format!("'{}'::{label}", text.replace('\'', "''")));
            return Some(true);
        }
        let Some((elem, typmod, values)) = self.folded_array(n)? else {
            return Some(false);
        };
        let label = crate::scalar::format_type_text_public(&format!("{elem}[]"), Some(typmod));
        self.buf
            .push_str(&format!("{}::{label}", array_literal(&values)));
        Some(true)
    }

    /// `ARRAY[...]` of `array_type` (`transformArrayExpr`): each member
    /// coerced to its element type, a sub-array to the array type itself.
    /// Under a cast (`cast`) the sub-arrays are built of its type, their
    /// members coerced; otherwise each is of its own type and coerced
    /// whole: `ARRAY[ARRAY[u.dd], (ARRAY[u.k])::dint[]]` (RP-1353).
    fn array_expr(
        &mut self,
        a: &pg_query::protobuf::AArrayExpr,
        array_type: &str,
        cast: bool,
    ) -> Option<()> {
        // With a sub-array among them, every member is of the array type.
        let multi = multidims(a);
        let elem = array_type.strip_suffix("[]")?.to_string();
        self.buf.push_str("ARRAY[");
        for (i, x) in a.elements.iter().enumerate() {
            if i > 0 {
                self.buf.push_str(", ");
            }
            match x.node.as_ref() {
                Some(N::AArrayExpr(sub)) if cast => self.array_expr(sub, array_type, true)?,
                _ if multi => self.expr_as(x, array_type)?,
                _ => self.expr_as(x, &elem)?,
            }
        }
        self.buf.push(']');
        Some(())
    }

    /// An operator expression: parenthesised unless pretty. An operand
    /// that keeps its own type relabels a domain to its base, as
    /// `make_fn_arguments` coerces it to the operator's input
    /// (`(u.dd)::integer = u.k`).
    /// Is `n`, printed as a `want` when that says one, a vector?
    fn is_vector(&mut self, n: &Node, want: &str) -> bool {
        let is = crate::vector::is_vector_type;
        is(want) || self.typ(n).is_some_and(|t| is(&t))
    }

    fn binary(&mut self, l: &Node, lw: &str, op: &str, r: &Node, rw: &str) -> Option<()> {
        let (lw, rw) = (self.coerced(l, lw)?, self.coerced(r, rw)?);
        let (lw, rw) = (lw.as_str(), rw.as_str());
        let open = !self.pretty;
        if open {
            self.buf.push('(');
        }
        self.child(l, lw, Parent::Op(op, true))?;
        // `generate_operator_name`.
        match crate::vector::hidden_schema() {
            Some(schema) if self.is_vector(l, lw) && self.is_vector(r, rw) => {
                let schema = q(&schema);
                self.buf.push_str(&format!(" OPERATOR({schema}.{op}) "));
            }
            _ => self.buf.push_str(&format!(" {op} ")),
        }
        self.child(r, rw, Parent::Op(op, false))?;
        if open {
            self.buf.push(')');
        }
        Some(())
    }

    fn a_expr(&mut self, e: &pg_query::protobuf::AExpr) -> Option<()> {
        let kind = AExprKind::try_from(e.kind).ok()?;
        match kind {
            AExprKind::AexprOp => {
                let op = crate::operator_name(e).ok()?.to_string();
                let r = e.rexpr.as_deref()?;
                let Some(l) = e.lexpr.as_deref() else {
                    // A prefix operator: parenthesised unless pretty.
                    let open = !self.pretty;
                    if open {
                        self.buf.push('(');
                    }
                    self.buf.push_str(&format!("{op} "));
                    let rw = self.coerced(r, "")?;
                    self.child(r, &rw, Parent::Op(&op, false))?;
                    if open {
                        self.buf.push(')');
                    }
                    return Some(());
                };
                // Two row constructors: `=` / `<>` compare field by field
                // (an AND / OR of the pairs), the ordering operators as a
                // row comparison printed `ROW(...) op ROW(...)`.
                if let (Some(N::RowExpr(lr)), Some(N::RowExpr(rr))) =
                    (l.node.as_ref(), r.node.as_ref())
                {
                    return self.row_compare(&op, &lr.args, &rr.args);
                }
                // An operator over a domain resolves on its base type
                // (`binary_oper_exact`, `func_select_candidate` reduce a
                // domain to its base, as `typ` does), and
                // `make_fn_arguments` relabels the operand to the
                // operator's input type, which `get_oper_expr` shows
                // (`binary`): `(x)::text = 'YES'::text`, and `(x)::integer`
                // even when the base is already the input.
                let (lt, rt) = (self.typ(l)?, self.typ(r)?);
                // Array containment / overlap: same element types, no cast.
                if matches!(op.as_str(), "@>" | "<@" | "&&") && is_array(&lt) && is_array(&rt) {
                    if lt != rt {
                        return None;
                    }
                    return self.binary(l, "", &op, r, "");
                }
                // An untyped literal against an array takes the array's
                // type (`anyarray` resolution), printed as its constant.
                if matches!(op.as_str(), "@>" | "<@" | "&&") {
                    if is_array(&lt) && rt == "unknown" {
                        return self.binary(l, "", &op, r, &lt);
                    }
                    if lt == "unknown" && is_array(&rt) {
                        return self.binary(l, &rt, &op, r, "");
                    }
                }
                // An untyped literal contained in, or containing, a jsonb
                // is a jsonb (`'{"a": 3}'::jsonb <@ j`).
                if lt == "unknown" && rt == "jsonb" && matches!(op.as_str(), "@>" | "<@") {
                    return self.binary(l, "jsonb", &op, r, "");
                }
                // A text-search operator: an operand of another type than
                // its input is coerced to it (`'a'::tsquery` for an untyped
                // literal, `(c)::text` for a varchar).
                if let Some((lw, rw, _)) = text_search_operator(&op, &lt, &rt) {
                    let lw = if lt == lw { "" } else { lw };
                    let rw = if rt == rw { "" } else { rw };
                    return self.binary(l, lw, &op, r, rw);
                }
                let json_op = match lt.as_str() {
                    "jsonb" => jsonb_operator(&op, &rt),
                    "json" => json_operator(&op, &rt),
                    _ => None,
                };
                if let Some((want, _)) = json_op {
                    let rw = if rt == want { "" } else { want };
                    return self.binary(l, "", &op, r, rw);
                }
                // The array `||`s are `anycompatiblearray` /
                // `anycompatible`: when both sides' element types are one
                // type, a domain included, `select_common_type` keeps it
                // and neither side is relabelled (`(u.ad || u.dd)` over
                // `dint[]` and `dint`, PostgreSQL 15.20).
                if op == "||" && (is_array(&lt) || is_array(&rt)) {
                    let (ld, rd) = (self.typ_dom(l)?, self.typ_dom(r)?);
                    let el = |t: &str| t.strip_suffix("[]").unwrap_or(t).to_string();
                    if el(&ld) == el(&rd)
                        && domain_base(&el(&ld)).is_some()
                        && Self::operator_coercion(&op, &lt, &rt)
                            .is_some_and(|(a, b)| a.is_empty() && b.is_empty())
                    {
                        let open = !self.pretty;
                        if open {
                            self.buf.push('(');
                        }
                        self.child(l, "", Parent::Op(&op, true))?;
                        self.buf.push_str(&format!(" {op} "));
                        self.child(r, "", Parent::Op(&op, false))?;
                        if open {
                            self.buf.push(')');
                        }
                        return Some(());
                    }
                    // Otherwise the common type is the base, and an array
                    // of a domain is relabelled to the base's array
                    // (`((u.ad)::integer[] || u.k)`, PostgreSQL 15.20).
                    if let Some((a, b)) = Self::operator_coercion(&op, &lt, &rt) {
                        if a.is_empty() && b.is_empty() {
                            let lw = domain_array_base(&ld).unwrap_or_default();
                            let rw = domain_array_base(&rd).unwrap_or_default();
                            return self.binary(l, &lw, &op, r, &rw);
                        }
                    }
                }
                let (mut lw, mut rw) = Self::operator_coercion(&op, &lt, &rt)?;
                // `anytextcat` / `textanycat` are SQL functions, `select
                // $1::text || $2` and `select $1 || $2::text`, which
                // `eval_const_expressions` inlines: the planned
                // expression is `textcat` over the non-string side cast to
                // text (RP-1390), `((a)::text || 'x'::text)`.
                if self.fold_consts && op == "||" && !is_array(&lt) && !is_array(&rt) {
                    for (own, want) in [(&lt, &mut lw), (&rt, &mut rw)] {
                        if want.is_empty() && !is_stringish(own) {
                            *want = "text".into();
                        }
                    }
                }
                let op = if op == "!=" { "<>".to_string() } else { op };
                self.binary(l, &lw, &op, r, &rw)?;
            }
            AExprKind::AexprLike | AExprKind::AexprIlike => {
                let op = crate::operator_name(e).ok()?.to_string();
                let op = match (kind, op.as_str()) {
                    (AExprKind::AexprLike, "~~") => "~~",
                    (AExprKind::AexprLike, "!~~") => "!~~",
                    (AExprKind::AexprIlike, "~~*") => "~~*",
                    (AExprKind::AexprIlike, "!~~*") => "!~~*",
                    _ => return None,
                };
                let (l, r) = (e.lexpr.as_deref()?, e.rexpr.as_deref()?);
                let (lt, rt) = (self.typ(l)?, self.typ(r)?);
                let (lw, rw) = Self::string_match_coercion(&lt, &rt)?;
                self.binary(l, &lw, op, r, &rw)?;
            }
            AExprKind::AexprIn => {
                let op = crate::operator_name(e).ok()?.to_string();
                let shape = self.in_shape(e)?;
                if shape.terms() == 1 {
                    if let Some((items, common)) = &shape.array {
                        return self.in_array(e.lexpr.as_deref()?, &op, items, common);
                    }
                    return self.expr(&in_term(e, shape.rest.first()?.clone()));
                }
                // `makeBoolExpr` of two at a time, left to right: each OR
                // (AND) a BoolExpr of its own, parenthesised unless pretty,
                // where none needs it under another of its kind. The
                // planned expression EXPLAIN prints has them flattened to
                // one (`simplify_or_arguments` / `_and_`).
                let chain = in_chain_type(e);
                let word = if chain == BoolExprType::OrExpr {
                    " OR "
                } else {
                    " AND "
                };
                let terms = self.in_terms(e, shape);
                let open = !self.pretty;
                let opens = match (open, self.fold_consts) {
                    (false, _) => 0,
                    (true, true) => 1,
                    (true, false) => terms.len() - 1,
                };
                for _ in 0..opens {
                    self.buf.push('(');
                }
                for (i, t) in terms.iter().enumerate() {
                    if i > 0 {
                        self.buf.push_str(word);
                    }
                    self.child(t, "", Parent::Bool(chain))?;
                    if i > 0 && open && !self.fold_consts {
                        self.buf.push(')');
                    }
                }
                if open && self.fold_consts {
                    self.buf.push(')');
                }
            }
            AExprKind::AexprBetween | AExprKind::AexprNotBetween => {
                let x = e.lexpr.as_deref()?;
                let Some(N::List(list)) = e.rexpr.as_deref().and_then(|r| r.node.as_ref()) else {
                    return None;
                };
                let [lo, hi] = list.items.as_slice() else {
                    return None;
                };
                let xt = self.typ(x)?;
                let (xl, lw) = Self::compare_coercion(&xt, &self.typ(lo)?)?;
                let (xh, hw) = Self::compare_coercion(&xt, &self.typ(hi)?)?;
                let not = kind == AExprKind::AexprNotBetween;
                let (a, b, join) = if not {
                    ("<", ">", " OR ")
                } else {
                    (">=", "<=", " AND ")
                };
                let open = !self.pretty;
                if open {
                    self.buf.push('(');
                }
                self.binary(x, &xl, a, lo, &lw)?;
                self.buf.push_str(join);
                self.binary(x, &xh, b, hi, &hw)?;
                if open {
                    self.buf.push(')');
                }
            }
            AExprKind::AexprDistinct | AExprKind::AexprNotDistinct => {
                let (l, r) = (e.lexpr.as_deref()?, e.rexpr.as_deref()?);
                let (lw, rw) = Self::compare_coercion(&self.typ(l)?, &self.typ(r)?)?;
                let (lw, rw) = (self.coerced(l, &lw)?, self.coerced(r, &rw)?);
                let open = !self.pretty;
                // IS NOT DISTINCT FROM is NOT over a DistinctExpr.
                let not = kind == AExprKind::AexprNotDistinct;
                if not {
                    self.buf.push_str(if open { "(NOT " } else { "NOT " });
                }
                if open {
                    self.buf.push('(');
                }
                self.child(l, &lw, Parent::Other)?;
                self.buf.push_str(" IS DISTINCT FROM ");
                self.child(r, &rw, Parent::Other)?;
                if open {
                    self.buf.push(')');
                }
                if not && open {
                    self.buf.push(')');
                }
            }
            AExprKind::AexprSimilar => {
                let op = crate::operator_name(e).ok()?.to_string();
                if !matches!(op.as_str(), "~" | "!~") {
                    return None;
                }
                let (l, r) = (e.lexpr.as_deref()?, e.rexpr.as_deref()?);
                let (lw, rw) = Self::string_match_coercion(&self.typ(l)?, &self.typ(r)?)?;
                self.binary(l, &lw, &op, r, &rw)?;
            }
            AExprKind::AexprBetweenSym | AExprKind::AexprNotBetweenSym => {
                let x = e.lexpr.as_deref()?;
                let Some(N::List(list)) = e.rexpr.as_deref().and_then(|r| r.node.as_ref()) else {
                    return None;
                };
                let [lo, hi] = list.items.as_slice() else {
                    return None;
                };
                let xt = self.typ(x)?;
                let (xl, lw) = Self::compare_coercion(&xt, &self.typ(lo)?)?;
                let (xh, hw) = Self::compare_coercion(&xt, &self.typ(hi)?)?;
                let not = kind == AExprKind::AexprNotBetweenSym;
                let (a, b, inner, outer) = if not {
                    ("<", ">", " OR ", " AND ")
                } else {
                    (">=", "<=", " AND ", " OR ")
                };
                let open = !self.pretty;
                // In pretty form an OR inside the AND needs its parentheses.
                let group = open || not;
                if open {
                    self.buf.push('(');
                }
                for (k, (first, fw, second, sw)) in [
                    (lo, (&xl, &lw), hi, (&xh, &hw)),
                    (hi, (&xh, &hw), lo, (&xl, &lw)),
                ]
                .into_iter()
                .enumerate()
                {
                    if k > 0 {
                        self.buf.push_str(outer);
                    }
                    if group {
                        self.buf.push('(');
                    }
                    self.binary(x, fw.0, a, first, fw.1)?;
                    self.buf.push_str(inner);
                    self.binary(x, sw.0, b, second, sw.1)?;
                    if group {
                        self.buf.push(')');
                    }
                }
                if open {
                    self.buf.push(')');
                }
            }
            AExprKind::AexprOpAny | AExprKind::AexprOpAll => {
                let op = crate::operator_name(e).ok()?.to_string();
                if !matches!(op.as_str(), "=" | "<>" | "!=" | "<" | ">" | "<=" | ">=") {
                    return None;
                }
                let (l, mut r) = (e.lexpr.as_deref()?, e.rexpr.as_deref()?);
                let lt = self.typ(l)?;
                // An untyped literal on the right is the array of the
                // operator's right input, resolved against an unknown
                // (`make_scalar_array_op`), and folded to a constant of
                // that array type: `n = ANY ('{1,2}'::integer[])`.
                let cast;
                if self.typ(r)? == "unknown" {
                    let (_, input) = Self::compare_coercion(&lt, "unknown")?;
                    cast = Node {
                        node: Some(N::TypeCast(Box::new(pg_query::protobuf::TypeCast {
                            arg: Some(Box::new(r.clone())),
                            type_name: Some(crate::type_name_node(&format!("{input}[]"))),
                            location: -1,
                        }))),
                    };
                    r = &cast;
                }
                let at = self.typ(r)?;
                let elem = at.strip_suffix("[]")?.to_string();
                let (lw, ew) = Self::compare_coercion(&lt, &elem)?;
                // An array coerced whole to the operator's input type, an
                // ArrayCoerceExpr ruleutils shows as a cast, is folded with
                // its constants: `n = any(array[1, 2])` over a numeric is
                // `'{1,2}'::numeric[]`, and `(ARRAY[1, b])::numeric[]`
                // unfolded (RP-1312).
                let folded = if ew.is_empty() {
                    None
                } else {
                    self.folded_array(r)?
                        .and_then(|(from, _, values)| coerce_folded(values, &from, &ew))
                };
                let lw = self.coerced(l, &lw)?;
                let op = if op == "!=" { "<>".to_string() } else { op };
                let quant = if kind == AExprKind::AexprOpAny {
                    "ANY"
                } else {
                    "ALL"
                };
                let open = !self.pretty;
                if open {
                    self.buf.push('(');
                }
                self.child(l, &lw, Parent::Other)?;
                self.buf.push_str(&format!(" {op} {quant} ("));
                // An array of a domain is coerced to its base's array type,
                // the operator's right input, and ruleutils shows the
                // coercion: `= ANY ((ARRAY[u.dd, u.dd])::integer[])`.
                if let Some(values) = folded {
                    let label =
                        crate::scalar::format_type_text_public(&format!("{ew}[]"), Some(-1));
                    self.buf
                        .push_str(&format!("{}::{label}", array_literal(&values)));
                } else if !ew.is_empty() {
                    self.expr_as(r, &format!("{ew}[]"))?;
                } else {
                    match domain_array_base(&self.typ_dom(r)?) {
                        Some(base) => self.expr_as(r, &base)?,
                        None => self.expr(r)?,
                    }
                }
                self.buf.push(')');
                if open {
                    self.buf.push(')');
                }
            }
            AExprKind::AexprNullif => {
                let (l, r) = (e.lexpr.as_deref()?, e.rexpr.as_deref()?);
                let (lw, rw) = Self::compare_coercion(&self.typ(l)?, &self.typ(r)?)?;
                let (lw, rw) = (self.coerced(l, &lw)?, self.coerced(r, &rw)?);
                self.buf.push_str("NULLIF(");
                self.expr_as(l, &lw)?;
                self.buf.push_str(", ");
                self.expr_as(r, &rw)?;
                self.buf.push(')');
            }
            _ => return None,
        }
        Some(())
    }

    /// `ROW(a, b) op ROW(c, d)`: `=` is the AND of the pairs' equalities,
    /// `<>` the OR of their inequalities (the parser expands both), and an
    /// ordering operator stays a row comparison.
    /// `transformAExprIn`'s reading of `l IN (...)` (RP-1047): the members
    /// holding no Var of this query, when there are more than one and their
    /// common type with `l` has an array type (not a row, a record or an
    /// array), become one ScalarArrayOpExpr over that type; every other
    /// member, in the list's order, is a comparison of its own, ORed (for
    /// NOT IN, ANDed) after it.
    fn in_shape(&mut self, e: &pg_query::protobuf::AExpr) -> Option<InShape> {
        let l = e.lexpr.as_deref()?;
        let Some(N::List(list)) = e.rexpr.as_deref().and_then(|r| r.node.as_ref()) else {
            return None;
        };
        let mut has_var = Vec::with_capacity(list.items.len());
        for x in &list.items {
            has_var.push(self.has_own_var(x)?);
        }
        let nonvars: Vec<Node> = list
            .items
            .iter()
            .zip(&has_var)
            .filter(|(_, v)| !**v)
            .map(|(x, _)| x.clone())
            .collect();
        if nonvars.len() > 1 && !matches!(l.node.as_ref(), Some(N::RowExpr(_))) {
            let mut all = vec![l.clone()];
            all.extend(nonvars.iter().cloned());
            let common = self.common_type(&all)?;
            if !is_array(&common) && common != "record" {
                let rest = list
                    .items
                    .iter()
                    .zip(&has_var)
                    .filter(|(_, v)| **v)
                    .map(|(x, _)| x.clone())
                    .collect();
                return Some(InShape {
                    array: Some((nonvars, common)),
                    rest,
                });
            }
        }
        Some(InShape {
            array: None,
            rest: list.items.clone(),
        })
    }

    /// The comparisons an IN list of several terms chains, as nodes of
    /// their own: the array of its non-Var members first, as an IN list of
    /// only those, then an operator expression per other member.
    fn in_terms(&self, e: &pg_query::protobuf::AExpr, shape: InShape) -> Vec<Node> {
        let mut out = Vec::with_capacity(shape.terms());
        if let Some((items, _)) = shape.array {
            let mut only = e.clone();
            only.rexpr = Some(Box::new(Node {
                node: Some(N::List(pg_query::protobuf::List { items })),
            }));
            out.push(Node {
                node: Some(N::AExpr(Box::new(only))),
            });
        }
        out.extend(shape.rest.into_iter().map(|x| in_term(e, x)));
        out
    }

    /// `contain_vars_of_level(n, 0)`: whether `n` reads a column of the
    /// query being printed, counting a correlated reference from inside
    /// one of its sublinks and not a reference to an enclosing query.
    /// Found by printing `n` and noting where its columns resolve; `None`
    /// where `n` does not print.
    fn has_own_var(&mut self, n: &Node) -> Option<bool> {
        let column = |n: &Node| {
            matches!(n.node.as_ref(), Some(N::ColumnRef(_)))
                || n.node.as_ref().is_some_and(|x| {
                    x.nodes()
                        .iter()
                        .any(|(r, _, _, _)| matches!(r, pg_query::NodeRef::ColumnRef(_)))
                })
        };
        if !column(n) {
            return Some(false);
        }
        // A row prints only as an operand: probe its fields.
        if let Some(N::RowExpr(r)) = n.node.as_ref() {
            for a in &r.args {
                if self.has_own_var(a)? {
                    return Some(true);
                }
            }
            return Some(false);
        }
        let level = self.scopes.len().checked_sub(1)?;
        VAR_PROBES.with(|p| p.borrow_mut().push((level, false)));
        let mark = self.buf.len();
        let printed = self.child(n, "", Parent::Other);
        self.buf.truncate(mark);
        let hit = VAR_PROBES
            .with(|p| p.borrow_mut().pop())
            .is_some_and(|(_, hit)| hit);
        printed?;
        Some(hit)
    }

    /// The ScalarArrayOpExpr of an IN list's non-Var members, coerced to
    /// their common type `common` (`make_scalar_array_op`).
    fn in_array(&mut self, l: &Node, op: &str, items: &[Node], common: &str) -> Option<()> {
        let lt = self.typ(l)?;
        // The integer comparison operators take mixed widths
        // (`int24eq`): an integer left side keeps its own type.
        let lw = if lt == common || (is_int(&lt) && is_int(common)) {
            String::new()
        } else {
            common.to_string()
        };
        let (word, quant) = if op == "=" {
            ("=", "ANY")
        } else {
            ("<>", "ALL")
        };
        // varchar has no `=` of its own: the operator is text's, so
        // the column and the whole array are cast to text. `name`
        // has `nameeq` / `namene` and keeps its type.
        let via_text = common == "varchar";
        let lw = if via_text { "text".to_string() } else { lw };
        let lw = self.coerced(l, &lw)?;
        let open = !self.pretty;
        if open {
            self.buf.push('(');
        }
        self.child(l, &lw, Parent::Other)?;
        self.buf.push_str(&format!(" {word} {quant} ("));
        // `eval_const_expressions` folds an ARRAY of constants (and
        // varchar's coercion of it to text[]) to one array constant,
        // printed as its `array_out` text (RP-348).
        if self.fold_consts {
            let elem = if via_text { "text" } else { common };
            if let Some(lit) = folded_array_literal(items, elem) {
                self.buf.push_str(&lit);
                self.buf.push_str(&format!("::{}[]", display_type(elem)));
                self.buf.push(')');
                if open {
                    self.buf.push(')');
                }
                return Some(());
            }
        }
        if via_text && open {
            self.buf.push('(');
        }
        self.buf.push_str("ARRAY[");
        for (i, x) in items.iter().enumerate() {
            if i > 0 {
                self.buf.push_str(", ");
            }
            self.expr_as(x, common)?;
        }
        self.buf.push(']');
        if via_text {
            if open {
                self.buf.push(')');
            }
            self.buf.push_str("::text[]");
        }
        self.buf.push(')');
        if open {
            self.buf.push(')');
        }
        Some(())
    }

    fn row_compare(&mut self, op: &str, l: &[Node], r: &[Node]) -> Option<()> {
        if l.len() != r.len() || l.is_empty() {
            return None;
        }
        let mut coercions = Vec::new();
        for (a, b) in l.iter().zip(r) {
            coercions.push(Self::compare_coercion(&self.typ(a)?, &self.typ(b)?)?);
        }
        let open = !self.pretty;
        match op {
            "=" | "<>" | "!=" => {
                let (pair_op, join) = if op == "=" {
                    ("=", " AND ")
                } else {
                    ("<>", " OR ")
                };
                if l.len() == 1 {
                    return self.binary(&l[0], &coercions[0].0, pair_op, &r[0], &coercions[0].1);
                }
                if open {
                    self.buf.push('(');
                }
                for (i, ((a, b), (aw, bw))) in l.iter().zip(r).zip(&coercions).enumerate() {
                    if i > 0 {
                        self.buf.push_str(join);
                    }
                    self.binary(a, aw, pair_op, b, bw)?;
                }
                if open {
                    self.buf.push(')');
                }
            }
            "<" | "<=" | ">" | ">=" => {
                // A RowCompareExpr prints its own parentheses, pretty or not.
                self.buf.push('(');
                for (side, (items, first)) in [(l, true), (r, false)].into_iter().enumerate() {
                    if side == 1 {
                        self.buf.push_str(&format!(" {op} "));
                    }
                    self.buf.push_str("ROW(");
                    for (i, (x, (aw, bw))) in items.iter().zip(&coercions).enumerate() {
                        if i > 0 {
                            self.buf.push_str(", ");
                        }
                        let w = self.coerced(x, if first { aw } else { bw })?;
                        self.expr_as(x, &w)?;
                    }
                    self.buf.push(')');
                }
                self.buf.push(')');
            }
            _ => return None,
        }
        Some(())
    }

    /// LIKE and the regex operators take text on both sides (a `char(n)`
    /// keeps its own `bpchar ~~ text`).
    fn string_match_coercion(l: &str, r: &str) -> Option<(String, String)> {
        if !is_stringish(l) || !is_stringish(r) {
            return None;
        }
        // `name` has its own LIKE and regex operators taking a text
        // pattern (`namelike`, `nameregexeq`, ...), as text and bpchar do.
        let lw = if matches!(l, "text" | "bpchar" | "name") {
            ""
        } else {
            "text"
        };
        let rw = if r == "text" { "" } else { "text" };
        Some((lw.into(), rw.into()))
    }

    /// An argument of a function `get_func_sql_syntax` prints as SQL
    /// syntax (`SUBSTRING(x FROM n)`, `TRIM(BOTH FROM x)`, ...), which it
    /// prints with `showimplicit = false`: a domain's relabel to the base
    /// the parameter takes is hidden (`SUBSTRING(u.t FROM 2)` over a
    /// domain over text, PostgreSQL 15.20).
    fn sql_syntax_arg(&mut self, n: &Node, want: &str) -> Option<()> {
        let want = if self.typ(n)? == want { "" } else { want };
        self.expr_as(n, want)
    }

    /// [`Self::sql_syntax_arg`] as a parenthesised operand.
    fn sql_syntax_child(&mut self, n: &Node, want: &str) -> Option<()> {
        let want = if self.typ(n)? == want { "" } else { want };
        self.child(n, want, Parent::Other)
    }

    fn variadic_call(&mut self, word: &str, args: &[Node]) -> Option<()> {
        let common = self.common_type_dom(args)?;
        self.buf.push_str(word);
        self.buf.push('(');
        for (i, a) in args.iter().enumerate() {
            if i > 0 {
                self.buf.push_str(", ");
            }
            self.expr_as(a, &common)?;
        }
        self.buf.push(')');
        Some(())
    }

    fn func_call(&mut self, f: &pg_query::protobuf::FuncCall) -> Option<()> {
        if f.func_variadic {
            return None;
        }
        if let Some((name, params, _)) = self.schema_helper(f) {
            return self.schema_helper_call(f, &name, params);
        }
        let mut parts = names(&f.funcname);
        let name = parts.last()?.clone();
        if parts.len() == 2 && crate::vector::is_own_function(&parts[0], &name) {
            parts.remove(0);
        }
        if parts.len() > 1 && parts[0] != "pg_catalog" {
            // A user function named with its schema, as a stored expression
            // names it.
            let u = self.user_function(f, &name)?;
            return self.user_call(f, &u);
        }
        let sql_syntax = f.funcformat == pg_query::protobuf::CoercionForm::CoerceSqlSyntax as i32;
        // `SUBSTRING(x FROM a FOR b)` and `TRIM(BOTH c FROM x)`: SQL syntax
        // over `substring(text, int, int)` / `btrim(text, text)`, printed as
        // the syntax (`get_func_sql_syntax`).
        if sql_syntax && f.over.is_none() && f.agg_filter.is_none() && f.agg_order.is_empty() {
            match (name.as_str(), f.args.as_slice()) {
                ("substring", [x, from, rest @ ..]) if rest.len() <= 1 => {
                    let ints = [from]
                        .into_iter()
                        .chain(rest.iter())
                        .all(|a| self.typ(a).is_some_and(|t| t == "int4"));
                    if !ints || !is_stringish(&self.typ(x)?) {
                        return None;
                    }
                    self.buf.push_str("SUBSTRING(");
                    self.sql_syntax_arg(x, "text")?;
                    self.buf.push_str(" FROM ");
                    self.expr(from)?;
                    if let [len] = rest {
                        self.buf.push_str(" FOR ");
                        self.expr(len)?;
                    }
                    self.buf.push(')');
                    return Some(());
                }
                // `ts AT TIME ZONE zone`: `timezone(zone, ts)`, always
                // parenthesised.
                ("timezone", [zone, ts]) => {
                    let tt = self.typ(ts)?;
                    if !matches!(tt.as_str(), "timestamp" | "timestamptz" | "timetz") {
                        return None;
                    }
                    let zt = self.typ(zone)?;
                    let zw = if zt == "interval" { "" } else { "text" };
                    if !(zt == "interval" || is_stringish(&zt)) {
                        return None;
                    }
                    self.buf.push('(');
                    self.child(ts, "", Parent::Other)?;
                    self.buf.push_str(" AT TIME ZONE ");
                    self.sql_syntax_child(zone, zw)?;
                    self.buf.push(')');
                    return Some(());
                }
                ("position", [string, sub]) => {
                    if !is_stringish(&self.typ(string)?) || !is_stringish(&self.typ(sub)?) {
                        return None;
                    }
                    self.buf.push_str("POSITION((");
                    self.sql_syntax_arg(sub, "text")?;
                    self.buf.push_str(") IN (");
                    self.sql_syntax_arg(string, "text")?;
                    self.buf.push_str("))");
                    return Some(());
                }
                ("overlay", [x, y, from, rest @ ..]) if rest.len() <= 1 => {
                    let ints = [from]
                        .into_iter()
                        .chain(rest.iter())
                        .all(|a| self.typ(a).is_some_and(|t| t == "int4"));
                    if !ints || !is_stringish(&self.typ(x)?) || !is_stringish(&self.typ(y)?) {
                        return None;
                    }
                    self.buf.push_str("OVERLAY(");
                    self.sql_syntax_arg(x, "text")?;
                    self.buf.push_str(" PLACING ");
                    self.sql_syntax_arg(y, "text")?;
                    self.buf.push_str(" FROM ");
                    self.expr(from)?;
                    if let [len] = rest {
                        self.buf.push_str(" FOR ");
                        self.expr(len)?;
                    }
                    self.buf.push(')');
                    return Some(());
                }
                ("btrim" | "ltrim" | "rtrim", [x, chars @ ..]) if chars.len() <= 1 => {
                    if !is_stringish(&self.typ(x)?) {
                        return None;
                    }
                    let side = match name.as_str() {
                        "btrim" => "BOTH",
                        "ltrim" => "LEADING",
                        _ => "TRAILING",
                    };
                    self.buf.push_str(&format!("TRIM({side}"));
                    if let [c] = chars {
                        if !is_stringish(&self.typ(c)?) {
                            return None;
                        }
                        self.buf.push(' ');
                        self.sql_syntax_arg(c, "text")?;
                    }
                    self.buf.push_str(" FROM ");
                    self.sql_syntax_arg(x, "text")?;
                    self.buf.push(')');
                    return Some(());
                }
                _ => {}
            }
        }
        if variadic_any(&name).is_some()
            && f.over.is_none()
            && f.agg_order.is_empty()
            && f.agg_filter.is_none()
            && !f.agg_star
        {
            self.buf.push_str(&q(&name));
            self.buf.push('(');
            for (i, a) in f.args.iter().enumerate() {
                if i > 0 {
                    self.buf.push_str(", ");
                }
                if !self.untyped_const_as_unknown(a) {
                    self.typ(a)?;
                    self.expr(a)?;
                }
            }
            self.buf.push(')');
            return Some(());
        }
        // `percentile_cont(0.5) WITHIN GROUP (ORDER BY x)`: the fraction is
        // float8 (or float8[]), and percentile_cont orders by float8 or
        // interval.
        if f.agg_within_group {
            if !matches!(
                name.as_str(),
                "percentile_cont" | "percentile_disc" | "mode"
            ) || f.over.is_some()
            {
                return None;
            }
            let [sort] = f.agg_order.as_slice() else {
                return None;
            };
            let Some(N::SortBy(sb)) = sort.node.as_ref() else {
                return None;
            };
            let st = self.typ(sb.node.as_deref()?)?;
            if name == "percentile_cont" && !matches!(st.as_str(), "float8" | "interval") {
                return None;
            }
            self.buf.push_str(&q(&name));
            self.buf.push('(');
            for (i, a) in f.args.iter().enumerate() {
                if i > 0 {
                    self.buf.push_str(", ");
                }
                let want = if is_array(&self.typ(a)?) {
                    "float8[]"
                } else {
                    "float8"
                };
                self.expr_as(a, want)?;
            }
            self.buf.push_str(") WITHIN GROUP (ORDER BY ");
            self.sort_list(&f.agg_order)?;
            self.buf.push(')');
            if let Some(filter) = f.agg_filter.as_deref() {
                self.buf.push_str(" FILTER (WHERE ");
                self.expr(filter)?;
                self.buf.push(')');
            }
            return Some(());
        }
        // `EXTRACT(field FROM x)` is SQL syntax over `extract(text, x)`, and
        // prints as the syntax (`get_func_sql_syntax`).
        if name == "extract"
            && f.funcformat == pg_query::protobuf::CoercionForm::CoerceSqlSyntax as i32
            && f.args.len() == 2
            && f.over.is_none()
        {
            let field = match f.args[0].node.as_ref() {
                Some(N::AConst(c)) => match &c.val {
                    Some(pg_query::protobuf::a_const::Val::Sval(s)) => s.sval.clone(),
                    _ => return None,
                },
                _ => return None,
            };
            let types = vec!["text".to_string(), self.typ(&f.args[1])?];
            let declared = crate::funcsig::selected_args("extract", &types)?;
            self.buf.push_str(&format!("EXTRACT({} FROM ", field));
            self.sql_syntax_arg(&f.args[1], declared.get(1)?)?;
            self.buf.push(')');
            return Some(());
        }
        let Some((arg_type, _)) = function_sig(&name) else {
            if parts.len() == 1 {
                if let Some(u) = self.user_function(f, &name) {
                    return self.user_call(f, &u);
                }
            }
            return self.call_by_signature(f, &name);
        };
        self.buf.push_str(&q(&name));
        self.buf.push('(');
        if f.agg_star {
            self.buf.push('*');
        }
        if f.agg_distinct {
            self.buf.push_str("DISTINCT ");
        }
        for (i, a) in f.args.iter().enumerate() {
            if i > 0 {
                self.buf.push_str(", ");
            }
            // The first argument of a text function is text; the others of
            // `substr` / `lpad` / ... are integers the analyser leaves be.
            let want = match arg_type {
                Some(t) => {
                    let own = self.typ(a)?;
                    // `char(n)` has its own length functions (bpcharlen), and
                    // `length` / `octet_length` have bytea and bit overloads,
                    // `length` a tsvector one (pg_proc): no cast to text.
                    let bpchar_ok = matches!(
                        (own.as_str(), name.as_str()),
                        (
                            "bpchar",
                            "length" | "char_length" | "character_length" | "octet_length"
                        ) | ("bytea" | "bit" | "varbit", "length" | "octet_length")
                            | ("tsvector", "length")
                    );
                    if bpchar_ok {
                        ""
                    } else if i == 0 || is_stringish(&own) {
                        if own == t {
                            ""
                        } else {
                            t
                        }
                    } else {
                        ""
                    }
                }
                None => {
                    // An untyped literal argument of a polymorphic function
                    // (`max('x')`) is text.
                    if self.typ(a)? == "unknown" {
                        "text"
                    } else {
                        ""
                    }
                }
            };
            // An untyped literal at an `"any"` parameter stays `unknown`:
            // `concat(p.t, 'x')`, `pg_typeof(NULL::unknown)`.
            if any_arg(&name, i) && self.untyped_const_as_unknown(a) {
                continue;
            }
            // A domain argument relabels to its base where the parameter
            // is a type of its own, not where it is polymorphic or "any"
            // (`count(u.dd)`, `array_agg(u.dd)`, `lag(u.dd)`, PostgreSQL
            // 15.20).
            let want = if polymorphic_arg(&name, i) {
                want.to_string()
            } else {
                self.coerced(a, want)?
            };
            self.expr_as(a, &want)?;
        }
        if !f.agg_order.is_empty() {
            self.buf.push_str(" ORDER BY ");
            self.sort_list(&f.agg_order)?;
        }
        self.buf.push(')');
        if let Some(filter) = f.agg_filter.as_deref() {
            self.buf.push_str(" FILTER (WHERE ");
            self.expr(filter)?;
            self.buf.push(')');
        }
        if let Some(over) = &f.over {
            self.buf.push_str(" OVER ");
            self.window_spec(over)?;
        }
        Some(())
    }

    /// The one user function in the schema `f` names, else in `public`, a
    /// plain call of `name` with `f`'s arguments resolves to: an overload whose parameters are exactly the
    /// arguments' types (no implied cast), and no built-in of that name
    /// (`pg_catalog` is searched first). Anything else, `None`.
    fn user_function(
        &mut self,
        f: &pg_query::protobuf::FuncCall,
        name: &str,
    ) -> Option<crate::UserFn> {
        if f.agg_star
            || f.agg_distinct
            || f.agg_within_group
            || f.over.is_some()
            || !f.agg_order.is_empty()
            || f.agg_filter.is_some()
        {
            return None;
        }
        // Its schema, where the call names it.
        let parts = names(&f.funcname);
        let schema = match parts.as_slice() {
            [schema, _] => Some(schema.as_str()),
            _ => None,
        };
        if schema.is_none() && crate::funcsig::has_name(name) {
            return None;
        }
        let mut candidates = (self.cat.functions)(name);
        if candidates.is_empty() && schema.is_some() {
            candidates = crate::correlated::user_functions();
            candidates.retain(|u| u.name == name);
        }
        if candidates.is_empty() {
            return None;
        }
        let types = f
            .args
            .iter()
            .map(|a| self.typ(a))
            .collect::<Option<Vec<String>>>()?;
        let mut hits = candidates.into_iter().filter(|u| {
            u.schema == schema.unwrap_or("public")
                && !u.variadic
                && !u.returns_set
                && u.arg_types.len() == types.len()
                && u.arg_types
                    .iter()
                    .zip(&types)
                    .all(|(p, t)| base_type(p) == *t)
        });
        let one = hits.next()?;
        hits.next().is_none().then_some(one)
    }

    /// `get_func_expr` of a call of the user's function `u`: its name, with
    /// its schema unless the search path finds it, and each argument as the
    /// analysed query carries it, `fi(t.k)`.
    fn user_call(&mut self, f: &pg_query::protobuf::FuncCall, u: &crate::UserFn) -> Option<()> {
        self.buf
            .push_str(&crate::stored_names::function_text(&u.schema, &u.name));
        self.buf.push('(');
        for (i, a) in f.args.iter().enumerate() {
            if i > 0 {
                self.buf.push_str(", ");
            }
            self.expr(a)?;
        }
        self.buf.push(')');
        Some(())
    }

    /// Print `a` if it is an untyped literal taken as `unknown` (at an
    /// `"any"` parameter): a string bare, a NULL with its type,
    /// `NULL::unknown` (`get_const_expr`). Whether it was one.
    fn untyped_const_as_unknown(&mut self, a: &Node) -> bool {
        let Some(N::AConst(c)) = a.node.as_ref() else {
            return false;
        };
        match c.val.as_ref() {
            Some(Val::Sval(sv)) => self.buf.push_str(&simple_quote_literal(&sv.sval)),
            None => self.buf.push_str("NULL::unknown"),
            _ => return false,
        }
        true
    }

    /// The `information_schema` helper `f` calls: qualified by its schema,
    /// or bare inside an `information_schema` view, which
    /// `information_schema.sql` creates under `search_path =
    /// information_schema`. Its name, parameter types and result.
    fn schema_helper(
        &self,
        f: &pg_query::protobuf::FuncCall,
    ) -> Option<(String, &'static [&'static str], &'static str)> {
        let parts = names(&f.funcname);
        let name = match parts.as_slice() {
            [s, n] if s == "information_schema" => n,
            _ => return None,
        };
        let (params, ret) = information_schema_helper(name)?;
        Some((name.clone(), params, ret))
    }

    /// A call of an `information_schema` helper, printed with its schema
    /// (`generate_function_name` qualifies a function its search path does
    /// not see), each argument coerced to its parameter's type:
    /// `information_schema._pg_char_max_length(t.typbasetype, t.typtypmod)`.
    fn schema_helper_call(
        &mut self,
        f: &pg_query::protobuf::FuncCall,
        name: &str,
        params: &[&str],
    ) -> Option<()> {
        if f.agg_star
            || f.agg_distinct
            || f.func_variadic
            || f.agg_within_group
            || f.over.is_some()
            || !f.agg_order.is_empty()
            || f.agg_filter.is_some()
            || f.args.len() != params.len()
        {
            return None;
        }
        // A row-typed parameter takes only a whole row of its relation.
        let mut rows = Vec::with_capacity(params.len());
        let (mut types, mut declared) = (Vec::new(), Vec::new());
        for (a, want) in f.args.iter().zip(params) {
            if is_row_param(want) {
                rows.push(Some(self.whole_row_arg(a, want)?));
            } else {
                rows.push(None);
                types.push(self.typ(a)?);
                declared.push(want.to_string());
            }
        }
        if !matches!(
            crate::funcsig::select_routine(&[declared], &types),
            crate::funcsig::RoutineChoice::One(0)
        ) {
            return None;
        }
        self.buf
            .push_str(&format!("information_schema.{}(", q(name)));
        for (i, ((a, want), row)) in f.args.iter().zip(params).zip(rows).enumerate() {
            if i > 0 {
                self.buf.push_str(", ");
            }
            if let Some(refname) = row {
                // `get_variable` of a whole-row Var.
                self.buf.push_str(&format!("{}.*", q(&refname)));
                continue;
            }
            // A domain argument relabels to the parameter's type.
            let own = self.typ_dom(a)?;
            self.expr_as(a, if own == *want { "" } else { want })?;
        }
        self.buf.push(')');
        Some(())
    }

    /// A whole row of `relname` as an argument, `rel.*` or a bare `rel`
    /// naming no column (`transformColumnRef` tries a column first, then
    /// a relation): the name it prints as.
    fn whole_row_arg(&self, a: &Node, relname: &str) -> Option<String> {
        let Some(N::ColumnRef(c)) = a.node.as_ref() else {
            return None;
        };
        let rel = match c.fields.as_slice() {
            [rel, star] if matches!(star.node.as_ref(), Some(N::AStar(_))) => {
                sval(rel)?.to_string()
            }
            [rel] => {
                let rel = sval(rel)?.to_string();
                if self.lookup_entry(std::slice::from_ref(&rel)).is_some() {
                    return None;
                }
                rel
            }
            _ => return None,
        };
        let (refname, own) = self.relation_named(&rel)?;
        (own == relname).then_some(refname)
    }

    /// A built-in outside `function_sig`'s table, printed when one of its
    /// `pg_proc` overloads declares exactly the arguments' types -- so no
    /// cast is implied -- as `int4range(a, (a + 1))`.
    fn call_by_signature(&mut self, f: &pg_query::protobuf::FuncCall, name: &str) -> Option<()> {
        if f.agg_star
            || f.agg_distinct
            || f.over.is_some()
            || !f.agg_order.is_empty()
            || f.agg_filter.is_some()
        {
            return None;
        }
        let own = f
            .args
            .iter()
            .map(|a| self.typ_dom(a))
            .collect::<Option<Vec<String>>>()?;
        // A domain argument resolves on its base type
        // (`func_select_candidate` reduces a domain to its base), and
        // `make_fn_arguments` relabels it to the parameter's type, which
        // `get_func_expr` shows: `pg_has_role((um.srvowner)::name, ...)`,
        // `abs((u.dd)::integer)` (RP-1095).
        let domains: Vec<Option<String>> = own.iter().map(|t| domain_base(t)).collect();
        let types: Vec<String> = own
            .iter()
            .zip(&domains)
            .map(|(t, d)| d.clone().unwrap_or_else(|| t.clone()))
            .collect();
        // Otherwise the overload PostgreSQL's `func_select_candidate` picks,
        // with each argument coerced to its declared type as the analysed
        // query carries it: `to_char(d, 'YYYY')` over a date is
        // `to_char((d)::timestamp with time zone, 'YYYY'::text)`.
        let vector = crate::vector::declared_args(name, &types);
        let of_vector = vector.is_some();
        let declared = if let Some(d) = vector {
            d
        } else if crate::funcsig::has_exact(name, &types) {
            vec![String::new(); types.len()]
        } else {
            let d = crate::funcsig::selected_args(name, &types)
                .or_else(|| crate::funcsig::resolved_args(name, &types))?;
            if d.len() != types.len() || d.iter().any(|t| t == "internal") {
                return None;
            }
            // `select_common_type` returns the first input's type as it is,
            // a domain included, when every input of the `anycompatible`
            // family is that one type (an array argument by its element):
            // `array_append(u.ad, u.dd)` over `dint[]` and `dint` keeps
            // `u.dd` bare (PostgreSQL 15.20).
            let ac_own: Vec<String> = d
                .iter()
                .zip(&own)
                .filter_map(|(want, have)| match want.as_str() {
                    "anycompatible" | "anycompatiblenonarray" => Some(have.clone()),
                    "anycompatiblearray" => have.strip_suffix("[]").map(str::to_string),
                    _ => None,
                })
                .collect();
            let ac_one_type =
                !ac_own.is_empty() && ac_own.iter().all(|t| t == &ac_own[0] && t != "unknown");
            // A polymorphic parameter takes its argument as it is (an
            // untyped literal would need the polymorphic resolution).
            let mut out = Vec::with_capacity(d.len());
            for (((want, have), dom), mine) in d.iter().zip(&types).zip(&domains).zip(&own) {
                // An array of a domain at `anycompatiblearray` whose
                // common type is the base: relabelled to the base's array
                // (`array_append((u.ad)::integer[], u.k)`, PostgreSQL
                // 15.20).
                if want == "anycompatiblearray" && !ac_one_type {
                    if let Some(b) = domain_array_base(mine) {
                        out.push(b);
                        continue;
                    }
                }
                if want.starts_with("any") && dom.is_some() {
                    match want.as_str() {
                        // `"any"` and `anyelement` take a domain as it
                        // is, unrelabelled (`to_jsonb(u.dd)`, `lag(u.dd)`,
                        // PostgreSQL 15.20).
                        "any" | "anyelement" | "anynonarray" => {
                            out.push("\u{0}keep".into());
                            continue;
                        }
                        // The `anycompatible` family takes the common
                        // type of its arguments, domains reduced to their
                        // bases, and relabels a domain to it
                        // (`array_append(ARRAY[1], (u.dd)::integer)`).
                        "anycompatible" | "anycompatiblenonarray" if ac_one_type => {
                            out.push("\u{0}keep".into());
                            continue;
                        }
                        "anycompatible" | "anycompatiblenonarray" => {}
                        // A domain at an array, range or enum
                        // polymorphic parameter: not reproduced.
                        _ => return None,
                    }
                }
                if want == "any" && have == "unknown" {
                    // `"any"` takes an untyped literal as it is: printed
                    // bare (`jsonb_build_object('a', x)`).
                    out.push("\u{0}bare".into());
                } else if want.starts_with("any") {
                    let fits = match want.as_str() {
                        "anyarray" | "anycompatiblearray" => is_array(have),
                        "anynonarray" | "anycompatiblenonarray" => !is_array(have),
                        _ => true,
                    };
                    if have == "unknown" || !fits {
                        return None;
                    }
                    out.push(String::new());
                } else {
                    out.push(want.clone());
                }
            }
            out
        };
        let declared: Vec<String> = declared
            .into_iter()
            .zip(&domains)
            .map(|(d, dom)| match (d.is_empty(), dom) {
                (true, Some(b)) => b.clone(),
                _ => d,
            })
            .collect();
        if let Some(schema) = crate::vector::hidden_schema().filter(|_| of_vector) {
            self.buf.push_str(&format!("{}.", q(&schema)));
        }
        self.buf.push_str(&q(name));
        self.buf.push('(');
        for (i, a) in f.args.iter().enumerate() {
            if i > 0 {
                self.buf.push_str(", ");
            }
            if declared[i] == "\u{0}bare" {
                let Some(N::AConst(c)) = a.node.as_ref() else {
                    return None;
                };
                match c.val.as_ref() {
                    Some(Val::Sval(sv)) => self.buf.push_str(&simple_quote_literal(&sv.sval)),
                    // `get_const_expr` labels a NULL constant with its
                    // type, even `unknown`.
                    None => self.buf.push_str("NULL::unknown"),
                    _ => return None,
                }
                continue;
            }
            if declared[i] == "\u{0}keep" {
                self.expr(a)?;
                continue;
            }
            self.expr_as(a, &declared[i])?;
        }
        self.buf.push(')');
        Some(())
    }

    fn window_spec(&mut self, w: &pg_query::protobuf::WindowDef) -> Option<()> {
        if self.explain_windows {
            self.buf.push_str("(?)");
            return Some(());
        }
        if !w.name.is_empty() && w.partition_clause.is_empty() && w.order_clause.is_empty() {
            self.buf.push_str(&q(&w.name));
            return Some(());
        }
        if !w.refname.is_empty() {
            return None;
        }
        self.buf.push('(');
        let mut need_space = false;
        if !w.partition_clause.is_empty() {
            self.buf.push_str("PARTITION BY ");
            for (i, p) in w.partition_clause.iter().enumerate() {
                if i > 0 {
                    self.buf.push_str(", ");
                }
                // `get_rule_windowspec` prints each through
                // `get_rule_sortgroupclause`, as ORDER BY items are.
                self.sort_expr(p)?;
            }
            need_space = true;
        }
        if !w.order_clause.is_empty() {
            if need_space {
                self.buf.push(' ');
            }
            self.buf.push_str("ORDER BY ");
            self.sort_list(&w.order_clause)?;
            need_space = true;
        }
        self.frame(w, need_space)?;
        self.buf.push(')');
        Some(())
    }

    /// A non-default frame, as `get_rule_windowspec` prints it.
    fn frame(&mut self, w: &pg_query::protobuf::WindowDef, need_space: bool) -> Option<()> {
        let o = w.frame_options;
        if o & 0x00001 == 0 {
            return Some(());
        }
        // A RANGE offset over a NUMBER ordering prints as the constant it
        // is (measured on PostgreSQL 15 over int2 / int4 / int8 / float8 /
        // numeric); an interval offset over a date/time one is not
        // reproduced.
        if o & 0x00002 != 0 && (w.start_offset.is_some() || w.end_offset.is_some()) {
            let ordering = match w.order_clause.as_slice() {
                [one] => match one.node.as_ref() {
                    Some(N::SortBy(b)) => self.typ(b.node.as_deref()?),
                    _ => None,
                },
                _ => None,
            };
            let datetime = ordering
                .as_deref()
                .is_some_and(|t| matches!(t, "date" | "timestamp" | "timestamptz"));
            let interval = |n: Option<&Node>| match n.and_then(|n| n.node.as_ref()) {
                None => true,
                Some(N::TypeCast(tc)) => tc
                    .type_name
                    .as_ref()
                    .is_some_and(|t| crate::type_name_of(t) == "interval"),
                _ => false,
            };
            if datetime && interval(w.start_offset.as_deref()) && interval(w.end_offset.as_deref())
            {
                // `'1 day'::interval`, printed as the cast it is.
            } else if !ordering.as_deref().is_some_and(is_numberish) {
                return None;
            }
        }
        if need_space {
            self.buf.push(' ');
        }
        self.buf.push_str(if o & 0x00002 != 0 {
            "RANGE "
        } else if o & 0x00004 != 0 {
            "ROWS "
        } else if o & 0x00008 != 0 {
            "GROUPS "
        } else {
            return None;
        });
        let between = o & 0x00010 != 0;
        if between {
            self.buf.push_str("BETWEEN ");
        }
        let offset = |p: &mut Self, n: Option<&Node>| -> Option<()> {
            match n?.node.as_ref()? {
                N::AConst(c) if matches!(c.val, Some(Val::Ival(_) | Val::Fval(_))) => p.expr(n?),
                N::TypeCast(tc)
                    if tc
                        .type_name
                        .as_ref()
                        .is_some_and(|t| crate::type_name_of(t) == "interval") =>
                {
                    p.expr(n?)
                }
                _ => None,
            }
        };
        if o & 0x00020 != 0 {
            self.buf.push_str("UNBOUNDED PRECEDING ");
        } else if o & 0x00200 != 0 {
            self.buf.push_str("CURRENT ROW ");
        } else if o & 0x00800 != 0 {
            offset(self, w.start_offset.as_deref())?;
            self.buf.push_str(" PRECEDING ");
        } else if o & 0x02000 != 0 {
            offset(self, w.start_offset.as_deref())?;
            self.buf.push_str(" FOLLOWING ");
        } else {
            return None;
        }
        if between {
            self.buf.push_str("AND ");
            if o & 0x00100 != 0 {
                self.buf.push_str("UNBOUNDED FOLLOWING ");
            } else if o & 0x00040 != 0 {
                self.buf.push_str("UNBOUNDED PRECEDING ");
            } else if o & 0x00400 != 0 {
                self.buf.push_str("CURRENT ROW ");
            } else if o & 0x01000 != 0 {
                offset(self, w.end_offset.as_deref())?;
                self.buf.push_str(" PRECEDING ");
            } else if o & 0x04000 != 0 {
                offset(self, w.end_offset.as_deref())?;
                self.buf.push_str(" FOLLOWING ");
            } else {
                return None;
            }
        }
        if o & 0x08000 != 0 {
            self.buf.push_str("EXCLUDE CURRENT ROW ");
        } else if o & 0x10000 != 0 {
            self.buf.push_str("EXCLUDE GROUP ");
        } else if o & 0x20000 != 0 {
            self.buf.push_str("EXCLUDE TIES ");
        }
        self.buf.pop();
        Some(())
    }

    fn case_expr(&mut self, c: &pg_query::protobuf::CaseExpr) -> Option<()> {
        let mut results: Vec<Node> = c
            .args
            .iter()
            .filter_map(|w| match w.node.as_ref() {
                Some(N::CaseWhen(cw)) => cw.result.as_deref().cloned(),
                _ => None,
            })
            .collect();
        // No ELSE is an ELSE NULL, which `select_common_type` counts:
        // `CASE ... THEN u.dd END` resolves to the domain's base.
        // It comes first there (`transformCaseExpr`'s `lcons`).
        results.insert(
            0,
            c.defresult.as_deref().cloned().unwrap_or_else(null_const),
        );
        let common = self.common_type_dom(&results)?;
        let arg_type = match c.arg.as_deref() {
            Some(a) => Some(self.typ(a)?),
            None => None,
        };
        self.keyword("CASE", 0, PRETTYINDENT_VAR, 0);
        if let Some(a) = c.arg.as_deref() {
            self.buf.push(' ');
            self.expr(a)?;
        }
        for w in &c.args {
            let Some(N::CaseWhen(cw)) = w.node.as_ref() else {
                return None;
            };
            if !self.pretty_indent {
                self.buf.push(' ');
            }
            self.keyword("WHEN ", 0, 0, 0);
            let cond = cw.expr.as_deref()?;
            match &arg_type {
                // `CASE x WHEN v`: the value is compared with x's type.
                Some(t) => {
                    let (_, vw) = Self::compare_coercion(t, &self.typ(cond)?)?;
                    self.expr_as(cond, &vw)?;
                }
                None => self.expr(cond)?,
            }
            self.buf.push_str(" THEN ");
            self.expr_as(cw.result.as_deref()?, &common)?;
        }
        if !self.pretty_indent {
            self.buf.push(' ');
        }
        self.keyword("ELSE ", 0, 0, 0);
        match c.defresult.as_deref() {
            Some(d) => self.expr_as(d, &common)?,
            None => self
                .buf
                .push_str(&format!("NULL::{}", display_type(&common))),
        }
        if !self.pretty_indent {
            self.buf.push(' ');
        }
        self.keyword("END", -PRETTYINDENT_VAR, 0, 0);
        Some(())
    }

    fn sublink(&mut self, s: &pg_query::protobuf::SubLink) -> Option<()> {
        let sub = s.subselect.as_deref()?;
        match SubLinkType::try_from(s.sub_link_type).ok()? {
            SubLinkType::ExistsSublink => {
                self.buf.push_str("(EXISTS (");
                self.subquery(sub)?;
                self.buf.push_str("))");
            }
            // A sublink the planner made an InitPlan prints as its
            // output parameter (RP-440).
            SubLinkType::ExprSublink if INIT_PLANS.with(|i| i.borrow().contains(s)) => {
                let n = INIT_PLANS.with(|i| i.borrow().iter().position(|x| x == s))?
                    + PARAM_OFFSET.with(std::cell::Cell::get)
                    + subplan_base();
                self.buf.push_str(&format!("${n}"));
            }
            SubLinkType::ExprSublink => {
                self.buf.push('(');
                self.subquery(sub)?;
                self.buf.push(')');
            }
            SubLinkType::ArraySublink => {
                self.buf.push_str("ARRAY(");
                self.subquery(sub)?;
                self.buf.push(')');
            }
            kind @ (SubLinkType::AnySublink | SubLinkType::AllSublink) => {
                let test = s.testexpr.as_deref()?;
                let names_ = names(&s.oper_name);
                let op = names_.last().map(String::as_str).unwrap_or("=");
                let lt = self.typ(test)?;
                let cols = self.subquery_columns(sub)?;
                // A domain resolves the operator on its base type, the
                // test expression relabelled to the operator's input,
                // which `get_sublink_expr` shows (`(x)::name IN (...)`).
                // The subquery's column is coerced inside it, unprinted.
                let domain = domain_base(&self.typ_dom(test)?).is_some();
                let col = cols.first()?.1.clone();
                let (lw, _) = Self::compare_coercion(&lt, &domain_base(&col).unwrap_or(col))?;
                if !lw.is_empty() && !domain {
                    return None;
                }
                let lw = self.coerced(test, &lw)?;
                self.buf.push('(');
                self.expr_as(test, &lw)?;
                if kind == SubLinkType::AllSublink {
                    self.buf.push_str(&format!(" {op} ALL ("));
                } else if op == "=" {
                    // `get_sublink_expr` represents `= ANY` as IN, however
                    // the query wrote it (RP-1225).
                    self.buf.push_str(" IN (");
                } else {
                    self.buf.push_str(&format!(" {op} ANY ("));
                }
                self.subquery(sub)?;
                self.buf.push_str("))");
            }
            _ => return None,
        }
        Some(())
    }

    /// A subquery printed at the current indentation, seeing this query's
    /// relations as outer references.
    fn subquery(&mut self, sub: &Node) -> Option<()> {
        let mut inner = Printer::new(self.cat, self.indent);
        inner.col_names_visible = false;
        inner.written_alias = std::rc::Rc::clone(&self.written_alias);
        inner.scopes = self.scopes.clone();
        inner.ctes = self.ctes.clone();
        inner.depth = self.depth + 1;
        inner.pretty = self.pretty;
        inner.markers = self.markers;
        inner.query(sub, None)?;
        self.buf.push_str(&inner.buf);
        Some(())
    }

    fn subquery_visible(&mut self, sub: &Node) -> Option<()> {
        let mut inner = Printer::new(self.cat, self.indent);
        inner.scopes = self.scopes.clone();
        inner.written_alias = std::rc::Rc::clone(&self.written_alias);
        inner.ctes = self.ctes.clone();
        inner.depth = self.depth + 1;
        inner.pretty = self.pretty;
        inner.markers = self.markers;
        inner.query(sub, None)?;
        self.buf.push_str(&inner.buf);
        Some(())
    }

    fn subquery_columns(&mut self, sub: &Node) -> Option<Vec<(String, String)>> {
        let mut inner = Printer::new(self.cat, 0);
        inner.scopes = self.scopes.clone();
        inner.written_alias = std::rc::Rc::clone(&self.written_alias);
        inner.ctes = self.ctes.clone();
        inner.depth = self.depth + 1;
        inner.pretty = self.pretty;
        inner.markers = self.markers;
        inner.query_columns(sub)
    }

    /// `get_rule_sortgroupclause`: a function call, aggregate or window
    /// function is parenthesised in either print mode, anything else but a
    /// Var or a Const when pretty.
    fn sort_expr(&mut self, n: &Node) -> Option<()> {
        let paren = match self.sort_item(n) {
            SortItem::Bare => false,
            SortItem::Function => true,
            SortItem::Other => self.pretty,
        };
        if paren {
            self.buf.push('(');
            self.expr(n)?;
            self.buf.push(')');
            return Some(());
        }
        self.expr(n)
    }

    /// The node the analyser builds for a sort / group item, as far as
    /// `get_rule_sortgroupclause` tells them apart.
    fn sort_item(&mut self, n: &Node) -> SortItem {
        match n.node.as_ref() {
            // A Var, or a Const (a set operation's output position).
            Some(N::ColumnRef(_) | N::AConst(_)) => SortItem::Bare,
            Some(N::FuncCall(_)) => SortItem::Function,
            Some(N::TypeCast(tc)) => self.cast_sort_item(tc).unwrap_or(SortItem::Other),
            _ => SortItem::Other,
        }
    }

    /// A cast's node, in the cases the TypeCast arm of [`Self::expr`]
    /// prints: a literal is folded into a Const (a modifier then runs the
    /// length coercion above it), a same-type cast is its argument's node,
    /// and anything else is what `find_coercion_pathway` builds -- a cast
    /// `pg_cast` runs through a function is a FuncExpr (RP-1094).
    fn cast_sort_item(&mut self, tc: &pg_query::protobuf::TypeCast) -> Option<SortItem> {
        let tn = tc.type_name.as_ref()?;
        let target = base_type(&crate::type_name_of(tn));
        let typmod = crate::declared_typmod_public(tn);
        let arg = tc.arg.as_deref()?;
        if information_schema_domain(&target).is_some() {
            return Some(SortItem::Other);
        }
        let own = self.typ(arg)?;
        if own == "unknown" {
            if typmod < 0 {
                return Some(SortItem::Bare);
            }
            return Some(
                if crate::pg_casts::explicit_cast_is_function(&target, &target, typmod) {
                    SortItem::Function
                } else {
                    SortItem::Other
                },
            );
        }
        if own == target && typmod < 0 {
            return Some(self.sort_item(arg));
        }
        if self.fold_consts && typmod < 0 && folded_numeric_cast(arg, &target).is_some() {
            return Some(SortItem::Bare);
        }
        Some(
            if crate::pg_casts::explicit_cast_is_function(&own, &target, typmod) {
                SortItem::Function
            } else {
                SortItem::Other
            },
        )
    }

    fn sort_list(&mut self, items: &[Node]) -> Option<()> {
        for (i, s) in items.iter().enumerate() {
            let Some(N::SortBy(sb)) = s.node.as_ref() else {
                return None;
            };
            if i > 0 {
                self.buf.push_str(", ");
            }
            if !sb.use_op.is_empty() {
                return None;
            }
            self.sort_expr(sb.node.as_deref()?)?;
            let dir = SortByDir::try_from(sb.sortby_dir).ok()?;
            let desc = dir == SortByDir::SortbyDesc;
            if desc {
                self.buf.push_str(" DESC");
            }
            match SortByNulls::try_from(sb.sortby_nulls).ok()? {
                SortByNulls::SortbyNullsFirst if !desc => self.buf.push_str(" NULLS FIRST"),
                SortByNulls::SortbyNullsLast if desc => self.buf.push_str(" NULLS LAST"),
                _ => {}
            }
        }
        Some(())
    }
}

fn flatten_bool<'n>(
    b: &'n pg_query::protobuf::BoolExpr,
    op: BoolExprType,
    out: &mut Vec<&'n Node>,
) {
    for a in &b.args {
        match a.node.as_ref() {
            Some(N::BoolExpr(inner)) if BoolExprType::try_from(inner.boolop).ok() == Some(op) => {
                flatten_bool(inner, op, out)
            }
            _ => out.push(a),
        }
    }
}

/// A declared type without its modifier, as the analyser compares types.
/// The `information_schema` domains `information_schema.sql` creates, as
/// `(name, base type)`. An unqualified name means one only while no user
/// type of that name would be found first.
fn information_schema_domain(t: &str) -> Option<(&'static str, &'static str)> {
    let bare = match t.strip_prefix("information_schema.") {
        Some(b) => b,
        None if crate::user_type_exists(t) => return None,
        None => t,
    };
    Some(match bare {
        "cardinal_number" => ("cardinal_number", "int4"),
        "character_data" => ("character_data", "varchar"),
        "sql_identifier" => ("sql_identifier", "name"),
        "time_stamp" => ("time_stamp", "timestamptz"),
        "yes_or_no" => ("yes_or_no", "varchar"),
        _ => return None,
    })
}

/// An untyped NULL constant.
fn null_const() -> Node {
    Node {
        node: Some(N::AConst(pg_query::protobuf::AConst {
            isnull: true,
            val: None,
            location: -1,
        })),
    }
}

/// `getBaseType`: the base type of a domain, through a domain over a
/// domain to the first type that is not one (`create domain d2 as d1`
/// relabels to `d1`'s base, PostgreSQL 15.20); `None` for a type that is
/// not a domain. A name a `pg_catalog` type answers to is never a user
/// domain's (`pg_catalog` is searched first).
fn domain_base(t: &str) -> Option<String> {
    if let Some((_, b)) = information_schema_domain(t) {
        return Some(b.to_string());
    }
    let user = |t: &str| {
        (t != "unknown" && !crate::pgtypes::is_catalog_type_name(t))
            .then(|| crate::domains::user_domain(t))
            .flatten()
    };
    let mut d = user(t)?;
    for _ in 0..32 {
        let base = base_type(&d.base);
        if let Some((_, b)) = information_schema_domain(&base) {
            return Some(b.to_string());
        }
        match user(&base) {
            Some(inner) => d = inner,
            None => return Some(base),
        }
    }
    None
}

/// Whether an `ARRAY[...]` is multi-dimensional: an element is itself an
/// `ARRAY[...]` (`transformArrayExpr`'s `multidims`).
fn multidims(a: &pg_query::protobuf::AArrayExpr) -> bool {
    a.elements
        .iter()
        .any(|e| matches!(e.node.as_ref(), Some(N::AArrayExpr(_))))
}

/// The base's array type of an array of a domain (`_dint` -> `int4[]`);
/// `None` for any other type.
fn domain_array_base(t: &str) -> Option<String> {
    let elem = t.strip_suffix("[]")?;
    Some(format!("{}[]", domain_base(elem)?))
}

pub(crate) fn base_type(t: &str) -> String {
    let t = t.trim();
    let base = t.split('(').next().unwrap_or(t).trim();
    match base {
        "int" | "integer" => "int4",
        "smallint" => "int2",
        "bigint" => "int8",
        "real" => "float4",
        "double precision" => "float8",
        "decimal" => "numeric",
        "boolean" => "bool",
        "character varying" => "varchar",
        "character" | "char" => "bpchar",
        "serial" => "int4",
        "bigserial" => "int8",
        "smallserial" => "int2",
        other => other,
    }
    .to_string()
}

/// `(x).f` or `(x).f.g`: the field names of an indirection that selects
/// fields only, no subscript and no `*` (a FieldSelect chain).
fn field_names(ind: &pg_query::protobuf::AIndirection) -> Option<Vec<&str>> {
    if ind.indirection.is_empty() {
        return None;
    }
    ind.indirection
        .iter()
        .map(|i| match i.node.as_ref() {
            Some(N::String(f)) => Some(f.sval.as_str()),
            _ => None,
        })
        .collect()
}

/// `(f(...)).field` over a built-in call: `(function name, argument
/// count, field)`.
fn field_of_call(ind: &pg_query::protobuf::AIndirection) -> Option<(String, usize, String)> {
    let [field] = ind.indirection.as_slice() else {
        return None;
    };
    let Some(N::String(field)) = field.node.as_ref() else {
        return None;
    };
    let Some(N::FuncCall(f)) = ind.arg.as_deref().and_then(|a| a.node.as_ref()) else {
        return None;
    };
    Some((crate::func_name(f)?, f.args.len(), field.sval.clone()))
}

fn parse_select(sql: &str) -> Option<Node> {
    let parsed = pg_query::parse(sql).ok()?;
    let stmt = parsed.protobuf.stmts.first()?.stmt.as_deref()?.clone();
    Some(stmt)
}

/// `FigureColname`: the name the analyser gives an unaliased target.
fn figure_colname(n: &Node) -> String {
    let unnamed = "?column?".to_string();
    match n.node.as_ref() {
        Some(N::ColumnRef(c)) => names(&c.fields).pop().unwrap_or(unnamed),
        Some(N::FuncCall(f)) => names(&f.funcname).pop().unwrap_or(unnamed),
        // A cast keeps a definite name from beneath it (strength 2) and
        // otherwise takes its type's: `(case ... else 2 end)::int8` is `int8`.
        Some(N::TypeCast(tc)) => {
            let inner = tc.arg.as_deref().map(figure_colname).unwrap_or_default();
            let strong = tc
                .arg
                .as_deref()
                .is_some_and(|a| crate::nodetostring::target::figure_colname_strength(a).1 == 2);
            if strong && inner != "?column?" && !inner.is_empty() {
                inner
            } else {
                tc.type_name
                    .as_ref()
                    .and_then(|t| names(&t.names).pop())
                    .unwrap_or(unnamed)
            }
        }
        // Its ELSE result's name when that is definite, `case` otherwise
        // (FigureColnameInternal, RP-1046).
        Some(N::CaseExpr(_)) => crate::nodetostring::target::figure_colname(n),
        Some(N::CoalesceExpr(_)) => "coalesce".into(),
        Some(N::MinMaxExpr(m)) => {
            if m.op == pg_query::protobuf::MinMaxOp::IsGreatest as i32 {
                "greatest".into()
            } else {
                "least".into()
            }
        }
        Some(N::AArrayExpr(_)) => "array".into(),
        // The last field selected, else the name beneath the subscripts:
        // `arr[1]` is `arr`, `(array[1, 2])[1]` is `array` (RP-1602).
        Some(N::AIndirection(_)) => crate::nodetostring::target::figure_colname(n),
        Some(N::AExpr(e)) if e.kind == AExprKind::AexprNullif as i32 => "nullif".into(),
        Some(N::SubLink(s)) => match SubLinkType::try_from(s.sub_link_type) {
            Ok(SubLinkType::ExistsSublink) => "exists".into(),
            Ok(SubLinkType::ArraySublink) => "array".into(),
            Ok(SubLinkType::ExprSublink) => {
                match s.subselect.as_deref().and_then(|x| x.node.as_ref()) {
                    Some(N::SelectStmt(sel)) => sel
                        .target_list
                        .first()
                        .and_then(|t| match t.node.as_ref() {
                            Some(N::ResTarget(rt)) if !rt.name.is_empty() => Some(rt.name.clone()),
                            Some(N::ResTarget(rt)) => rt.val.as_deref().map(figure_colname),
                            _ => None,
                        })
                        .unwrap_or(unnamed),
                    _ => unnamed,
                }
            }
            _ => unnamed,
        },
        Some(N::SqlvalueFunction(v)) => {
            use pg_query::protobuf::SqlValueFunctionOp as Op;
            match Op::try_from(v.op) {
                Ok(Op::SvfopCurrentDate) => "current_date",
                Ok(Op::SvfopCurrentTimestamp) => "current_timestamp",
                Ok(Op::SvfopLocaltimestamp) => "localtimestamp",
                Ok(Op::SvfopCurrentTime) => "current_time",
                Ok(Op::SvfopLocaltime) => "localtime",
                Ok(Op::SvfopCurrentUser) | Ok(Op::SvfopUser) => "current_user",
                Ok(Op::SvfopSessionUser) => "session_user",
                Ok(Op::SvfopCurrentRole) => "current_role",
                _ => "?column?",
            }
            .into()
        }
        _ => unnamed,
    }
}

/// One output column of a select list: its expression, its name, and
/// whether it is a bare column reference of that same name.
struct Target {
    expr: Node,
    name: String,
}

impl Printer<'_> {
    /// The FROM items' relations, each as ruleutils names it: the level's
    /// range table (`set_rtable_names`) and, outside EXPLAIN's helpers, its
    /// columns' names (`set_deparse_for_query`).
    fn collect_rtes(&mut self, items: &[Node], out: &mut Vec<Rte>) -> Option<()> {
        let mut tops = Vec::new();
        for it in items {
            tops.push(self.collect_item(it, out)?);
        }
        if !self.legacy_joins {
            name_columns(out, &tops)?;
        }
        Some(())
    }

    /// One FROM item's entries, in range-table order; the index of its
    /// top entry (`None` for a legacy JOIN, which has none).
    fn collect_item(&mut self, it: &Node, out: &mut Vec<Rte>) -> Option<usize> {
        match it.node.as_ref()? {
            N::RangeVar(rv) => {
                if !rv.schemaname.is_empty() && rv.schemaname != "public" {
                    return None;
                }
                let alias = rv.alias.as_ref();
                let is_cte = self.ctes.iter().any(|(n, _)| *n == rv.relname);
                let mut columns = self.relation_columns(&rv.relname)?;
                let real: Vec<String> = columns.iter().map(|c| c.0.clone()).collect();
                let typmods = match (is_cte, (self.cat.lookup)(&rv.relname)) {
                    (false, Some(def)) if def.columns.len() == columns.len() => {
                        def.columns.iter().map(|c| Some(c.typmod)).collect()
                    }
                    _ => unknown_typmods(&columns),
                };
                let renames = alias.map(|a| names(&a.colnames)).unwrap_or_default();
                if renames.len() > columns.len() {
                    return None;
                }
                for (c, n) in columns.iter_mut().zip(&renames) {
                    c.0 = n.clone();
                }
                let name = alias
                    .map(|a| a.aliasname.clone())
                    .unwrap_or_else(|| rv.relname.clone());
                let refname = self.unique_refname(&name, out);
                out.push(Rte {
                    refname,
                    name,
                    relname: if is_cte {
                        String::new()
                    } else {
                        rv.relname.clone()
                    },
                    columns,
                    kind: if is_cte {
                        RteKind::Other
                    } else {
                        RteKind::Relation
                    },
                    real: if is_cte { Vec::new() } else { real },
                    typmods,
                    alias_cols: !renames.is_empty(),
                    ..Default::default()
                });
            }
            N::JoinExpr(j) if self.legacy_joins => {
                if j.alias.is_some() {
                    return None;
                }
                self.collect_item(j.larg.as_deref()?, out)?;
                self.collect_item(j.rarg.as_deref()?, out)?;
            }
            N::JoinExpr(j) => return self.collect_join(j, out),
            N::RangeFunction(rf) => {
                // A function in FROM sees the items before it, as
                // `transformRangeFunction` lets its arguments name them
                // (and marks the entry LATERAL when they do).
                self.scopes.push(out.clone());
                let item = self.function_item(rf);
                self.scopes.pop();
                let (_, name, columns) = item?;
                let refname = self.unique_refname(&name, out);
                out.push(Rte {
                    refname,
                    name,
                    typmods: unknown_typmods(&columns),
                    columns,
                    kind: RteKind::Function,
                    ..Default::default()
                });
            }
            N::RangeSubselect(rs) => {
                let alias = rs.alias.as_ref()?;
                // A LATERAL subquery sees the items before it.
                if rs.lateral {
                    self.scopes.push(out.clone());
                }
                let columns = self.subquery_columns(rs.subquery.as_deref()?);
                if rs.lateral {
                    self.scopes.pop();
                }
                let mut columns = columns?;
                let renames = names(&alias.colnames);
                if renames.len() > columns.len() {
                    return None;
                }
                for (c, n) in columns.iter_mut().zip(&renames) {
                    c.0 = n.clone();
                }
                let name = alias.aliasname.clone();
                let refname = self.unique_refname(&name, out);
                out.push(Rte {
                    refname,
                    name,
                    typmods: unknown_typmods(&columns),
                    columns,
                    kind: RteKind::Subquery,
                    alias_cols: !renames.is_empty(),
                    ..Default::default()
                });
            }
            _ => return None,
        }
        Some(out.len() - 1)
    }

    /// A JOIN's entry after its inputs' (`transformFromClauseItem`): its
    /// columns the merged USING (or NATURAL) ones first, then the left
    /// input's others, then the right's; an alias hides the inputs, and
    /// without one their columns are reached through the JOIN only.
    fn collect_join(
        &mut self,
        j: &pg_query::protobuf::JoinExpr,
        out: &mut Vec<Rte>,
    ) -> Option<usize> {
        let start = out.len();
        let left = self.collect_item(j.larg.as_deref()?, out)?;
        let right = self.collect_item(j.rarg.as_deref()?, out)?;
        let jointype = JoinType::try_from(j.jointype).ok()?;
        if !matches!(
            jointype,
            JoinType::JoinInner | JoinType::JoinLeft | JoinType::JoinRight | JoinType::JoinFull
        ) {
            return None;
        }
        let (lr, rr) = (&out[left], &out[right]);
        let using: Vec<String> = if j.is_natural {
            lr.columns
                .iter()
                .map(|c| c.0.clone())
                .filter(|n| rr.columns.iter().any(|c| c.0 == *n))
                .collect()
        } else {
            names(&j.using_clause)
        };
        // A USING column is named once on each side.
        let once = |r: &Rte, n: &str| -> Option<usize> {
            let mut hits = r.columns.iter().enumerate().filter(|(_, c)| c.0 == n);
            match (hits.next(), hits.next()) {
                (Some((i, _)), None) => Some(i),
                _ => None,
            }
        };
        let mut columns = Vec::new();
        let mut typmods = Vec::new();
        let mut sources = Vec::new();
        let mut merged_var = Vec::new();
        let (mut lmerged, mut rmerged) = (Vec::new(), Vec::new());
        for u in &using {
            let (li, ri) = (once(lr, u)?, once(rr, u)?);
            lmerged.push(li);
            rmerged.push(ri);
            let (lt, rt) = (&lr.columns[li].1, &rr.columns[ri].1);
            let (lm, rm) = (lr.typmods.get(li).copied()?, rr.typmods.get(ri).copied()?);
            // `select_common_type` and `select_common_typmod`.
            let ty = meet_types(lt, rt)?;
            let typmod = if *lt != ty || *rt != ty {
                Some(-1)
            } else {
                match (lm, rm) {
                    (Some(a), Some(b)) => Some(if a == b { a } else { -1 }),
                    _ => None,
                }
            };
            // Each side's column is the join's own as it is, or after a
            // coercion (`coerce_type`, or a RelabelType for the modifier).
            let plain = |t: &str, m: Option<i32>| -> Option<bool> {
                if t != ty {
                    return Some(false);
                }
                match (m, typmod) {
                    (Some(a), Some(b)) => Some(a == b),
                    _ => None,
                }
            };
            let (lp, rp) = (plain(lt, lm), plain(rt, rm));
            merged_var.push(match jointype {
                JoinType::JoinInner => match (lp?, rp?) {
                    (true, _) => Some(false),
                    (false, true) => Some(true),
                    _ => None,
                },
                JoinType::JoinLeft => lp?.then_some(false),
                JoinType::JoinRight => rp?.then_some(true),
                _ => None,
            });
            columns.push((u.clone(), ty));
            typmods.push(typmod);
            sources.push((Some(li), Some(ri)));
        }
        for (side, r, merged) in [(false, lr, &lmerged), (true, rr, &rmerged)] {
            for (i, c) in r.columns.iter().enumerate() {
                if merged.contains(&i) {
                    continue;
                }
                columns.push(c.clone());
                typmods.push(r.typmods.get(i).copied()?);
                sources.push(if side {
                    (None, Some(i))
                } else {
                    (Some(i), None)
                });
            }
        }
        let alias_cols = j
            .alias
            .as_ref()
            .map(|a| names(&a.colnames))
            .unwrap_or_default();
        if alias_cols.len() > columns.len() {
            return None;
        }
        for (c, n) in columns.iter_mut().zip(&alias_cols) {
            c.0 = n.clone();
        }
        let named = j.alias.is_some();
        let idx = out.len() + usize::from(j.join_using_alias.is_some());
        // The inputs leave the namespace under an alias, and keep only
        // their names without one.
        for r in &mut out[start..] {
            if r.hidden_by.is_some() {
                continue;
            }
            if named {
                r.hidden_by = Some(idx);
            } else if r.cols_hidden_by.is_none() {
                r.cols_hidden_by = Some(idx);
            }
        }
        if let Some(ua) = j.join_using_alias.as_ref() {
            out.push(Rte {
                name: ua.aliasname.clone(),
                columns: columns[..using.len()].to_vec(),
                typmods: typmods[..using.len()].to_vec(),
                qualified_only: true,
                kind: RteKind::Join,
                using_alias_of: Some(idx),
                ..Default::default()
            });
        }
        let (name, refname) = match j.alias.as_ref() {
            Some(a) => (a.aliasname.clone(), self.unique_refname(&a.aliasname, out)),
            None => (String::new(), String::new()),
        };
        out.push(Rte {
            refname,
            name,
            columns,
            typmods,
            kind: RteKind::Join,
            alias_cols: !alias_cols.is_empty(),
            join: Some(Box::new(JoinRte {
                start,
                left,
                right,
                sources,
                using,
                merged_var,
                named,
                alias_cols,
                using_names: Vec::new(),
            })),
            ..Default::default()
        });
        Some(idx)
    }
    /// A FROM item that is one plain call of a function returning a scalar
    /// (`generate_series(1, 10) g`), or of a built-in returning a record of
    /// OUT parameters (`pg_show_all_settings() a`): (the call, the name the
    /// query uses for it, its columns' names and types).
    fn function_item(&mut self, rf: &pg_query::protobuf::RangeFunction) -> Option<FunctionItem> {
        if rf.lateral || rf.ordinality || rf.is_rowsfrom || !rf.coldeflist.is_empty() {
            return None;
        }
        let [item] = rf.functions.as_slice() else {
            return None;
        };
        let Some(N::List(l)) = item.node.as_ref() else {
            return None;
        };
        let call = l.items.first()?.clone();
        if l.items.get(1).is_some_and(|c| {
            !matches!(c.node.as_ref(), Some(N::List(x)) if x.items.is_empty()) && c.node.is_some()
        }) {
            return None;
        }
        let Some(N::FuncCall(f)) = call.node.as_ref() else {
            return None;
        };
        let fname = crate::func_name(f)?;
        if f.agg_star || f.over.is_some() || !f.agg_order.is_empty() {
            return None;
        }
        if let Some(mut columns) = crate::builtin_out_columns(&fname, f.args.len()) {
            // The OUT parameters name the columns; an alias may rename
            // the leading ones (`addRangeTableEntryForFunction`).
            let name = match rf.alias.as_ref() {
                Some(a) => {
                    let cols = names(&a.colnames);
                    if cols.len() > columns.len() {
                        return None;
                    }
                    for (c, n) in columns.iter_mut().zip(cols) {
                        c.0 = n;
                    }
                    a.aliasname.clone()
                }
                None => fname,
            };
            return Some((call, name, columns));
        }
        let args = f
            .args
            .iter()
            .map(|a| self.typ(a))
            .collect::<Option<Vec<String>>>()?;
        // The set-returning built-ins `pg_proc`'s signature table leaves
        // out, for the argument types that need no coercion.
        let ty = match (
            fname.as_str(),
            args.iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .as_slice(),
        ) {
            // Over integers of different widths the parser picks the
            // overload every argument promotes to, and coerces the others
            // to it (`generate_series(1, (c.relnatts)::integer)` for a
            // `smallint` bound, PostgreSQL 15.20, RP-1711).
            ("generate_series", [_, _] | [_, _, _]) => {
                let rank = |t: &str| match t {
                    "int2" | "int4" => Some(1),
                    "int8" => Some(2),
                    "numeric" => Some(3),
                    _ => None,
                };
                let top = args.iter().map(|t| rank(t)).collect::<Option<Vec<u8>>>();
                match top.and_then(|r| r.into_iter().max()) {
                    Some(1) => "int4".to_string(),
                    Some(2) => "int8".to_string(),
                    Some(_) => "numeric".to_string(),
                    None => return None,
                }
            }
            ("unnest", [a]) if is_array(a) => a.trim_end_matches("[]").to_string(),
            ("generate_subscripts", [a, "int4"]) if is_array(a) => "int4".to_string(),
            ("regexp_split_to_table", ["text", "text"]) => "text".to_string(),
            _ => self.typ_dom(&call)?,
        };
        if ty == "record" || crate::user_composite(&ty).is_some() || ty.is_empty() {
            return None;
        }
        let (name, column) = match rf.alias.as_ref() {
            Some(a) => {
                let cols = names(&a.colnames);
                if cols.len() > 1 {
                    return None;
                }
                (
                    a.aliasname.clone(),
                    cols.first().cloned().unwrap_or_else(|| a.aliasname.clone()),
                )
            }
            None => (fname.clone(), fname),
        };
        Some((call, name, vec![(column, ty)]))
    }

    /// `set_rtable_names`: `name`, or `name_N` for the least N free, when an
    /// enclosing query or an earlier item of this one already uses it.
    fn unique_refname(&self, name: &str, level: &[Rte]) -> String {
        let taken = |n: &str| {
            level.iter().any(|r| r.refname == n)
                || self.scopes.iter().flatten().any(|r| r.refname == n)
        };
        if !taken(name) {
            return name.to_string();
        }
        (1..)
            .map(|i| format!("{name}_{i}"))
            .find(|n| !taken(n))
            .unwrap_or_else(|| name.to_string())
    }

    /// A select list with `*` expanded.
    fn targets(&mut self, s: &pg_query::protobuf::SelectStmt, rtes: &[Rte]) -> Option<Vec<Target>> {
        let mut out = Vec::new();
        for t in &s.target_list {
            let Some(N::ResTarget(rt)) = t.node.as_ref() else {
                return None;
            };
            let val = rt.val.as_deref()?;
            if let Some(N::ColumnRef(c)) = val.node.as_ref() {
                let is_star = c
                    .fields
                    .last()
                    .is_some_and(|f| matches!(f.node.as_ref(), Some(N::AStar(_))));
                if is_star {
                    // `ExpandAllTables` over the namespace items whose
                    // columns are visible, or the one item `rel.*` names.
                    let qual = names(&c.fields);
                    let scope = self.scopes.len().checked_sub(1)?;
                    for (ri, r) in rtes.iter().enumerate() {
                        let shown = if qual.is_empty() {
                            !r.qualified_only && r.hidden_by.is_none() && r.cols_hidden_by.is_none()
                        } else {
                            r.hidden_by.is_none()
                                && !r.name.is_empty()
                                && qual.last() == Some(&r.name)
                        };
                        if !shown {
                            continue;
                        }
                        for (ci, (col, _)) in r.columns.iter().enumerate() {
                            out.push(Target {
                                expr: var_ref(scope, ri, ci),
                                name: col.clone(),
                            });
                        }
                    }
                    continue;
                }
            }
            // `(f(...)).*` over a built-in's OUT parameters expands to one
            // field selection per column (`ExpandRowReference`).
            if let Some(N::AIndirection(ind)) = val.node.as_ref() {
                if let ([star], Some(N::FuncCall(f))) = (
                    ind.indirection.as_slice(),
                    ind.arg.as_deref().and_then(|a| a.node.as_ref()),
                ) {
                    if matches!(star.node.as_ref(), Some(N::AStar(_))) {
                        if !rt.name.is_empty() {
                            return None;
                        }
                        let fname = crate::func_name(f)?;
                        for (col, _) in crate::builtin_out_columns(&fname, f.args.len())? {
                            let mut field = ind.clone();
                            field.indirection = vec![Node {
                                node: Some(N::String(pg_query::protobuf::String {
                                    sval: col.clone(),
                                })),
                            }];
                            out.push(Target {
                                expr: Node {
                                    node: Some(N::AIndirection(field)),
                                },
                                name: col,
                            });
                        }
                        continue;
                    }
                }
            }
            let name = if rt.name.is_empty() {
                figure_colname(val)
            } else {
                rt.name.clone()
            };
            out.push(Target {
                expr: val.clone(),
                name,
            });
        }
        Some(out)
    }

    /// A query's output columns and their types.
    fn query_columns(&mut self, n: &Node) -> Option<Vec<(String, String)>> {
        self.query_columns_resolving(n, true)
    }

    /// `query_columns`; a set operation's leaf leaves an untyped literal
    /// `unknown` (`resolve_unknowns` false), for its parent to resolve.
    fn query_columns_resolving(
        &mut self,
        n: &Node,
        resolve_unknowns: bool,
    ) -> Option<Vec<(String, String)>> {
        let Some(N::SelectStmt(s)) = n.node.as_ref() else {
            return None;
        };
        let pushed_ctes = self.ctes.len();
        if let Some(w) = &s.with_clause {
            for c in &w.ctes {
                let Some(N::CommonTableExpr(cte)) = c.node.as_ref() else {
                    return None;
                };
                let cols = self.cte_columns(cte, w.recursive)?;
                self.ctes.push((cte.ctename.clone(), cols));
            }
        }
        let out = if s.op != SetOperation::SetopNone as i32 {
            let l = self.query_columns_resolving(
                &Node {
                    node: Some(N::SelectStmt(s.larg.clone()?)),
                },
                false,
            )?;
            let r = self.query_columns_resolving(
                &Node {
                    node: Some(N::SelectStmt(s.rarg.clone()?)),
                },
                false,
            )?;
            let mut out = Vec::new();
            for ((ln, lt), (_, rt)) in l.into_iter().zip(r) {
                // Two untyped literals meet as text.
                let t = if lt == "unknown" && rt == "unknown" {
                    "text".into()
                } else if lt == rt {
                    lt
                } else if lt == "unknown" {
                    rt
                } else if rt == "unknown" {
                    lt
                } else {
                    meet_types(&lt, &rt)?
                };
                out.push((ln, t));
            }
            Some(out)
        } else if !s.values_lists.is_empty() {
            self.values_types(s).map(|ts| {
                ts.into_iter()
                    .enumerate()
                    .map(|(i, t)| (format!("column{}", i + 1), t))
                    .collect()
            })
        } else {
            let mut rtes = Vec::new();
            self.collect_rtes(&s.from_clause, &mut rtes)?;
            self.scopes.push(rtes.clone());
            let targets = self.targets(s, &rtes);
            let out = targets.and_then(|ts| {
                ts.iter()
                    .map(|t| {
                        // An output column keeps a domain type: a Var over
                        // it is the domain, relabelled where it is used.
                        let ty = self.typ_dom(&t.expr)?;
                        Some((
                            t.name.clone(),
                            if ty == "unknown" && resolve_unknowns {
                                "text".into()
                            } else {
                                ty
                            },
                        ))
                    })
                    .collect::<Option<Vec<_>>>()
            });
            self.scopes.pop();
            out
        };
        self.ctes.truncate(pushed_ctes);
        out
    }

    /// `get_query_def`: print a query at the current indentation.
    fn query(&mut self, n: &Node, colnames: Option<&[String]>) -> Option<()> {
        if self.depth > 32 {
            return None;
        }
        let Some(N::SelectStmt(s)) = n.node.as_ref() else {
            return None;
        };
        if s.into_clause.is_some() || !s.locking_clause.is_empty() {
            return None;
        }
        let pushed_ctes = self.ctes.len();
        if let Some(w) = &s.with_clause {
            // This level's relations take their names BEFORE the WITH bodies
            // print (`set_deparse_for_query`), so a CTE body's reference to
            // a name the query also uses becomes `name_1`.
            for c in &w.ctes {
                let Some(N::CommonTableExpr(cte)) = c.node.as_ref() else {
                    return None;
                };
                let cols = self.cte_columns(cte, w.recursive)?;
                self.ctes.push((cte.ctename.clone(), cols));
            }
            let mut level = Vec::new();
            if s.op == SetOperation::SetopNone as i32 {
                self.collect_rtes(&s.from_clause, &mut level)?;
            }
            self.ctes.truncate(pushed_ctes);
            self.scopes.push(level);
            let printed = self.with_clause(w);
            self.scopes.pop();
            printed?;
        }
        if s.op != SetOperation::SetopNone as i32 {
            // The view's own query names every branch by the view's
            // columns; with no result descriptor (anything else: a FROM subquery, a WITH body, a sublink),
            // `get_target_list` names each branch's columns by its own
            // `resname`, not the leftmost branch's.
            let outputs: Vec<String> = match colnames {
                Some(c) => c.to_vec(),
                None => self.query_columns(n)?.into_iter().map(|(n, _)| n).collect(),
            };
            let top = self.depth == 0;
            self.setop(s, if top { Some(&outputs[..]) } else { colnames })?;
            // A set operation's ORDER BY names its output columns, and
            // ruleutils prints them by NUMBER (`force_colno`).
            if !s.sort_clause.is_empty() {
                self.keyword(" ORDER BY ", -PRETTYINDENT_STD, PRETTYINDENT_STD, 1);
                let mut resolved = Vec::new();
                for sb in &s.sort_clause {
                    let Some(N::SortBy(b)) = sb.node.as_ref() else {
                        return None;
                    };
                    let pos = match b.node.as_deref()?.node.as_ref()? {
                        N::AConst(c) => match c.val.as_ref()? {
                            Val::Ival(i) => i.ival,
                            _ => return None,
                        },
                        N::ColumnRef(c) if c.fields.len() == 1 => {
                            let name = names(&c.fields).pop()?;
                            let at = outputs.iter().position(|n| *n == name)?;
                            i32::try_from(at + 1).ok()?
                        }
                        _ => return None,
                    };
                    let mut b = (**b).clone();
                    b.node = Some(Box::new(Node {
                        node: Some(N::AConst(pg_query::protobuf::AConst {
                            val: Some(Val::Ival(pg_query::protobuf::Integer { ival: pos })),
                            ..Default::default()
                        })),
                    }));
                    resolved.push(Node {
                        node: Some(N::SortBy(Box::new(b))),
                    });
                }
                self.sort_list(&resolved)?;
            }
            self.offset_limit(s)?;
        } else {
            self.basic_select(s, colnames)?;
        }
        self.ctes.truncate(pushed_ctes);
        Some(())
    }

    /// Put `s`'s own CTEs in scope by their columns, for printing a clause
    /// of `s` outside a whole-query deparse.
    fn push_statement_ctes(&mut self, s: &pg_query::protobuf::SelectStmt) -> Option<()> {
        let Some(w) = &s.with_clause else {
            return Some(());
        };
        for c in &w.ctes {
            let Some(N::CommonTableExpr(cte)) = c.node.as_ref() else {
                return None;
            };
            let cols = self.cte_columns(cte, w.recursive)?;
            self.ctes.push((cte.ctename.clone(), cols));
        }
        Some(())
    }

    fn with_clause(&mut self, w: &pg_query::protobuf::WithClause) -> Option<()> {
        self.indent += PRETTYINDENT_STD;
        self.buf.push(' ');
        let mut sep = if w.recursive {
            "WITH RECURSIVE "
        } else {
            "WITH "
        };
        for c in &w.ctes {
            let Some(N::CommonTableExpr(cte)) = c.node.as_ref() else {
                return None;
            };
            let materialized =
                match pg_query::protobuf::CteMaterialize::try_from(cte.ctematerialized) {
                    Ok(pg_query::protobuf::CteMaterialize::Always) => "MATERIALIZED ",
                    Ok(pg_query::protobuf::CteMaterialize::Never) => "NOT MATERIALIZED ",
                    _ => "",
                };
            let body = cte.ctequery.as_deref()?;
            let cols = self.cte_columns(cte, w.recursive)?;
            // A recursive body reads itself.
            if w.recursive {
                self.ctes.push((cte.ctename.clone(), cols.clone()));
            }
            self.buf.push_str(sep);
            self.buf.push_str(&q(&cte.ctename));
            let aliases = names(&cte.aliascolnames);
            if !aliases.is_empty() {
                let quoted: Vec<String> = aliases.iter().map(|a| q(a)).collect();
                self.buf.push_str(&format!("({})", quoted.join(", ")));
            }
            self.buf.push_str(" AS ");
            self.buf.push_str(materialized);
            self.buf.push('(');
            self.keyword("", 0, 0, 0);
            let mut inner = Printer::new(self.cat, self.indent);
            inner.scopes = self.scopes.clone();
            inner.written_alias = std::rc::Rc::clone(&self.written_alias);
            inner.ctes = self.ctes.clone();
            inner.depth = self.depth + 1;
            inner.pretty = self.pretty;
            inner.markers = self.markers;
            inner.query(body, None)?;
            self.buf.push_str(&inner.buf);
            self.keyword("", 0, 0, 0);
            self.buf.push(')');
            if !w.recursive {
                self.ctes.push((cte.ctename.clone(), cols));
            }
            sep = ", ";
        }
        self.indent -= PRETTYINDENT_STD;
        self.keyword("", 0, 0, 0);
        Some(())
    }

    /// A CTE's output columns: its body's (a recursive one's non-recursive
    /// term's), renamed by its column list.
    fn cte_columns(
        &mut self,
        cte: &pg_query::protobuf::CommonTableExpr,
        recursive: bool,
    ) -> Option<Vec<(String, String)>> {
        let body = cte.ctequery.as_deref()?;
        let Some(N::SelectStmt(b)) = body.node.as_ref() else {
            return None;
        };
        let mut cols = if recursive && b.op != SetOperation::SetopNone as i32 {
            self.query_columns(&Node {
                node: Some(N::SelectStmt(b.larg.clone()?)),
            })?
        } else {
            self.query_columns(body)?
        };
        let aliases = names(&cte.aliascolnames);
        if aliases.len() > cols.len() {
            return None;
        }
        for (c, a) in cols.iter_mut().zip(aliases) {
            c.0 = a;
        }
        Some(cols)
    }

    /// `get_setop_query`.
    fn setop(
        &mut self,
        s: &pg_query::protobuf::SelectStmt,
        colnames: Option<&[String]>,
    ) -> Option<()> {
        let op = SetOperation::try_from(s.op).ok()?;
        if op == SetOperation::SetopNone {
            let leaf_paren = s.with_clause.is_some()
                || !s.sort_clause.is_empty()
                || s.limit_count.is_some()
                || s.limit_offset.is_some();
            let sub = if leaf_paren {
                self.buf.push('(');
                self.keyword("", PRETTYINDENT_STD, 0, 0);
                PRETTYINDENT_STD
            } else {
                0
            };
            let mut inner = Printer::new(self.cat, self.indent);
            inner.scopes = self.scopes.clone();
            inner.written_alias = std::rc::Rc::clone(&self.written_alias);
            inner.ctes = self.ctes.clone();
            inner.depth = self.depth + 1;
            inner.pretty = self.pretty;
            inner.markers = self.markers;
            inner.col_names_visible = self.col_names_visible;
            inner.leaf_types = self.leaf_types.take();
            inner.query(
                &Node {
                    node: Some(N::SelectStmt(Box::new(s.clone()))),
                },
                colnames,
            )?;
            self.buf.push_str(&inner.buf);
            if leaf_paren {
                self.keyword(")", -sub, 0, 0);
            }
            return Some(());
        }
        let larg = s.larg.as_deref()?;
        let rarg = s.rarg.as_deref()?;
        let need_paren =
            larg.op != SetOperation::SetopNone as i32 && (larg.op != s.op || larg.all != s.all);
        let sub = if need_paren {
            self.buf.push('(');
            self.keyword("", PRETTYINDENT_STD, 0, 0);
            PRETTYINDENT_STD
        } else {
            0
        };
        // This node's column types, which its leaves' untyped literals take.
        let types: Vec<String> = self
            .query_columns(&Node {
                node: Some(N::SelectStmt(Box::new(s.clone()))),
            })?
            .into_iter()
            .map(|(_, t)| t)
            .collect();
        self.leaf_types = Some(types.clone());
        self.setop(larg, colnames)?;
        self.leaf_types = None;
        if need_paren {
            self.keyword(") ", -sub, 0, 0);
        } else {
            self.keyword("", -sub, 0, 0);
        }
        self.buf.push_str(match op {
            SetOperation::SetopUnion => "UNION ",
            SetOperation::SetopIntersect => "INTERSECT ",
            SetOperation::SetopExcept => "EXCEPT ",
            SetOperation::SetopNone | SetOperation::Undefined => return None,
        });
        if s.all {
            self.buf.push_str("ALL ");
        }
        let need_paren = rarg.op != SetOperation::SetopNone as i32;
        let sub = if need_paren {
            self.buf.push('(');
            PRETTYINDENT_STD
        } else {
            0
        };
        self.keyword("", sub, 0, 0);
        // Only the leftmost query's column names are visible outside.
        let visible = std::mem::replace(&mut self.col_names_visible, false);
        self.leaf_types = Some(types);
        let printed = self.setop(rarg, colnames);
        self.leaf_types = None;
        self.col_names_visible = visible;
        printed?;
        self.indent -= sub;
        if need_paren {
            self.keyword(")", 0, 0, 0);
        }
        Some(())
    }

    /// `get_basic_select_query` plus the ORDER BY / OFFSET / LIMIT of
    /// `get_select_query_def`.
    fn basic_select(
        &mut self,
        s: &pg_query::protobuf::SelectStmt,
        colnames: Option<&[String]>,
    ) -> Option<()> {
        if s.group_distinct {
            return None;
        }
        let leaf_types = self.leaf_types.take();
        if !s.values_lists.is_empty() {
            self.buf.push(' ');
            return self.values_def(s);
        }
        let mut rtes = Vec::new();
        self.collect_rtes(&s.from_clause, &mut rtes)?;
        self.scopes.push(rtes.clone());
        let targets = self.targets(s, &rtes)?;
        self.indent += PRETTYINDENT_STD;
        self.buf.push(' ');
        self.buf.push_str("SELECT");
        if !s.distinct_clause.is_empty() {
            let plain = s.distinct_clause.len() == 1 && s.distinct_clause[0].node.is_none();
            if plain {
                self.buf.push_str(" DISTINCT");
            } else {
                self.buf.push_str(" DISTINCT ON (");
                for (i, d) in s.distinct_clause.iter().enumerate() {
                    if i > 0 {
                        self.buf.push_str(", ");
                    }
                    let e = self.sort_target(d, &targets)?;
                    self.sort_expr(&e)?;
                }
                self.buf.push(')');
            }
        }
        // get_target_list, wrapping every column after the first.
        let mut sep = " ";
        for (i, t) in targets.iter().enumerate() {
            self.buf.push_str(sep);
            sep = ", ";
            let saved = std::mem::take(&mut self.buf);
            match leaf_types.as_ref().and_then(|ts| ts.get(i)) {
                Some(want) if self.typ(&t.expr).as_deref() == Some("unknown") => {
                    self.expr_as(&t.expr, want)?;
                }
                _ => self.expr(&t.expr)?,
            }
            let name = colnames
                .and_then(|c| c.get(i).cloned())
                .unwrap_or_else(|| t.name.clone());
            // `get_target_list`: no AS where the column printed under its
            // output name.
            // A cast to the type the column already has is no node at all
            // (`coerce_type`), so the target is still the Var.
            let mut bare = &t.expr;
            while let Some(N::TypeCast(tc)) = bare.node.as_ref() {
                let (Some(tn), Some(arg)) = (tc.type_name.as_ref(), tc.arg.as_deref()) else {
                    break;
                };
                let target = base_type(&crate::type_name_of(tn));
                if crate::declared_typmod_public(tn) >= 0 || self.typ(arg) != Some(target) {
                    break;
                }
                bare = arg;
            }
            let plain_var = match bare.node.as_ref() {
                Some(N::ColumnRef(c)) => self
                    .resolve(&names(&c.fields))
                    .is_some_and(|(_, col, _)| col == name),
                _ => !self.col_names_visible && name == "?column?",
            };
            if !plain_var {
                self.buf.push_str(" AS ");
                self.buf.push_str(&q(&name));
            }
            let item = std::mem::replace(&mut self.buf, saved);
            if self.markers {
                self.mark(if i == 0 { 'T' } else { 't' }, &item);
                continue;
            }
            if item.starts_with('\n') {
                self.remove_trailing_spaces();
            } else if i > 0 {
                self.keyword("", -PRETTYINDENT_STD, PRETTYINDENT_STD, PRETTYINDENT_VAR);
            }
            self.buf.push_str(&item);
        }
        // get_from_clause.
        let mut at = 0;
        for (i, it) in s.from_clause.iter().enumerate() {
            if i == 0 {
                self.keyword(" FROM ", -PRETTYINDENT_STD, PRETTYINDENT_STD, 2);
                self.print_from_item(it, &mut at)?;
            } else {
                self.buf.push_str(", ");
                let saved = std::mem::take(&mut self.buf);
                self.print_from_item(it, &mut at)?;
                let item = std::mem::replace(&mut self.buf, saved);
                if self.markers {
                    self.mark('f', &item);
                    continue;
                }
                if item.starts_with('\n') {
                    self.remove_trailing_spaces();
                } else {
                    self.keyword("", -PRETTYINDENT_STD, PRETTYINDENT_STD, PRETTYINDENT_VAR);
                }
                self.buf.push_str(&item);
            }
        }
        if let Some(w) = s.where_clause.as_deref() {
            self.keyword(" WHERE ", -PRETTYINDENT_STD, PRETTYINDENT_STD, 1);
            self.expr(w)?;
        }
        if !s.group_clause.is_empty() {
            self.keyword(" GROUP BY ", -PRETTYINDENT_STD, PRETTYINDENT_STD, 1);
            for (i, g) in s.group_clause.iter().enumerate() {
                if i > 0 {
                    self.buf.push_str(", ");
                }
                if matches!(g.node.as_ref(), Some(N::GroupingSet(_))) {
                    self.grouping_set(g, &targets, true)?;
                    continue;
                }
                let e = self.group_target(g, &targets)?;
                self.sort_expr(&e)?;
            }
        }
        if let Some(h) = s.having_clause.as_deref() {
            self.keyword(" HAVING ", -PRETTYINDENT_STD, PRETTYINDENT_STD, 0);
            self.expr(h)?;
        }
        let mut sep: Option<&str> = None;
        for w in &s.window_clause {
            let Some(N::WindowDef(wd)) = w.node.as_ref() else {
                return None;
            };
            if wd.name.is_empty() {
                continue;
            }
            match sep {
                None => self.keyword(" WINDOW ", -PRETTYINDENT_STD, PRETTYINDENT_STD, 1),
                Some(x) => self.buf.push_str(x),
            }
            self.buf.push_str(&format!("{} AS ", q(&wd.name)));
            let mut spec = (**wd).clone();
            spec.name = String::new();
            self.window_spec(&spec)?;
            sep = Some(", ");
        }
        if !s.sort_clause.is_empty() {
            self.keyword(" ORDER BY ", -PRETTYINDENT_STD, PRETTYINDENT_STD, 1);
            let mut resolved = Vec::new();
            for sb in &s.sort_clause {
                let Some(N::SortBy(b)) = sb.node.as_ref() else {
                    return None;
                };
                let mut b = (**b).clone();
                b.node = Some(Box::new(self.sort_target(b.node.as_deref()?, &targets)?));
                resolved.push(Node {
                    node: Some(N::SortBy(Box::new(b))),
                });
            }
            self.sort_list(&resolved)?;
        }
        self.offset_limit(s)?;
        self.scopes.pop();
        Some(())
    }

    /// `OFFSET` / `LIMIT`, as `get_select_query_def` prints them.
    fn offset_limit(&mut self, s: &pg_query::protobuf::SelectStmt) -> Option<()> {
        if let Some(o) = s.limit_offset.as_deref() {
            self.keyword(" OFFSET ", -PRETTYINDENT_STD, PRETTYINDENT_STD, 0);
            self.expr(o)?;
        }
        if let Some(l) = s.limit_count.as_deref() {
            if s.limit_option != pg_query::protobuf::LimitOption::Count as i32 {
                return None;
            }
            self.keyword(" LIMIT ", -PRETTYINDENT_STD, PRETTYINDENT_STD, 0);
            match l.node.as_ref() {
                Some(N::AConst(c)) if c.val.is_none() => self.buf.push_str("ALL"),
                _ => self.expr(l)?,
            }
        }
        Some(())
    }

    /// An ORDER BY / DISTINCT ON item: an output column's number or name
    /// stands for its expression.
    fn sort_target(&self, n: &Node, targets: &[Target]) -> Option<Node> {
        match n.node.as_ref()? {
            N::AConst(c) => match c.val.as_ref() {
                Some(Val::Ival(i)) => {
                    let k = usize::try_from(i.ival).ok()?.checked_sub(1)?;
                    Some(targets.get(k)?.expr.clone())
                }
                _ => Some(n.clone()),
            },
            N::ColumnRef(c) if c.fields.len() == 1 => {
                let name = names(&c.fields).pop()?;
                match targets.iter().filter(|t| t.name == name).count() {
                    0 => Some(n.clone()),
                    1 => Some(targets.iter().find(|t| t.name == name)?.expr.clone()),
                    _ => None,
                }
            }
            _ => Some(n.clone()),
        }
    }

    /// A GROUP BY item: an input column first, then an output name.
    fn group_target(&self, n: &Node, targets: &[Target]) -> Option<Node> {
        match n.node.as_ref()? {
            N::AConst(_) => self.sort_target(n, targets),
            N::ColumnRef(c) if c.fields.len() == 1 => {
                if self.resolve(&names(&c.fields)).is_some() {
                    Some(n.clone())
                } else {
                    self.sort_target(n, targets)
                }
            }
            _ => Some(n.clone()),
        }
    }

    /// `get_rule_groupingset`: GROUPING SETS / ROLLUP / CUBE and their
    /// member sets, an element printed as a GROUP BY item.
    fn grouping_set(&mut self, n: &Node, targets: &[Target], omit_parens: bool) -> Option<()> {
        use pg_query::protobuf::GroupingSetKind as K;
        let members: Vec<Node> = match n.node.as_ref()? {
            N::GroupingSet(gs) => {
                let (word, omit_child) = match K::try_from(gs.kind).ok()? {
                    K::GroupingSetEmpty => {
                        self.buf.push_str("()");
                        return Some(());
                    }
                    K::GroupingSetRollup => ("ROLLUP(", true),
                    K::GroupingSetCube => ("CUBE(", true),
                    K::GroupingSetSets => ("GROUPING SETS (", false),
                    _ => return None,
                };
                self.buf.push_str(word);
                for (i, m) in gs.content.iter().enumerate() {
                    if i > 0 {
                        self.buf.push_str(", ");
                    }
                    self.grouping_set(m, targets, omit_child)?;
                }
                self.buf.push(')');
                return Some(());
            }
            // A parenthesised list of expressions is one simple set.
            N::RowExpr(r) => r.args.clone(),
            _ => vec![n.clone()],
        };
        let parens = !omit_parens || members.len() != 1;
        if parens {
            self.buf.push('(');
        }
        for (i, m) in members.iter().enumerate() {
            if i > 0 {
                self.buf.push_str(", ");
            }
            let e = self.group_target(m, targets)?;
            self.sort_expr(&e)?;
        }
        if parens {
            self.buf.push(')');
        }
        Some(())
    }

    /// This level's relation the query wrote as `name`.
    /// `(a, b, c)` after an item's alias.
    fn column_alias_list(&mut self, rte: &Rte) {
        let cols: Vec<String> = if rte.printed.is_empty() {
            rte.columns.iter().map(|(n, _)| q(n)).collect()
        } else {
            rte.printed.iter().map(|n| q(n)).collect()
        };
        self.buf.push_str(&format!("({})", cols.join(", ")));
    }

    /// `get_values_def`: `VALUES (1,'a'::text), (2,'b'::text)`, each column
    /// coerced to the rows' common type.
    fn values_def(&mut self, v: &pg_query::protobuf::SelectStmt) -> Option<()> {
        let types = self.values_types(v)?;
        self.buf.push_str("VALUES ");
        for (i, row) in v.values_lists.iter().enumerate() {
            let Some(N::List(l)) = row.node.as_ref() else {
                return None;
            };
            if i > 0 {
                self.buf.push_str(", ");
            }
            self.buf.push('(');
            for (j, item) in l.items.iter().enumerate() {
                if j > 0 {
                    self.buf.push(',');
                }
                // An implicit numeric widening, or an array's coercion to
                // another array type, prints as its argument.
                let want = types.get(j)?;
                let own = self.typ(item)?;
                if own != *want
                    && ((is_numberish(&own) && is_numberish(want))
                        || (is_array(&own) && is_array(want)))
                {
                    self.expr(item)?;
                } else {
                    self.expr_as(item, want)?;
                }
            }
            self.buf.push(')');
        }
        Some(())
    }

    /// Each VALUES column's type: the rows' common type, `text` for an
    /// all-unknown column.
    fn values_types(&mut self, v: &pg_query::protobuf::SelectStmt) -> Option<Vec<String>> {
        let rows: Vec<&Vec<Node>> = v
            .values_lists
            .iter()
            .map(|r| match r.node.as_ref() {
                Some(N::List(l)) => Some(&l.items),
                _ => None,
            })
            .collect::<Option<_>>()?;
        let width = rows.first()?.len();
        (0..width)
            .map(|j| {
                let col: Vec<Node> = rows
                    .iter()
                    .map(|r| r.get(j).cloned())
                    .collect::<Option<_>>()?;
                let t = self.common_type(&col)?;
                Some(if t == "unknown" { "text".into() } else { t })
            })
            .collect()
    }

    /// `get_from_clause_item`.
    /// `get_from_clause_item`: one FROM item, its entries read from the
    /// level in range-table order from `*at`.
    fn print_from_item(&mut self, it: &Node, at: &mut usize) -> Option<()> {
        let entry = |p: &Self, i: usize| p.scopes.last()?.get(i).cloned();
        match it.node.as_ref()? {
            N::RangeVar(rv) => {
                let rte = entry(self, *at)?;
                *at += 1;
                // A table of another schema is stored `schema.name`: printed
                // qualified while its schema is off the search path (as
                // `generate_relation_name` does), its alias compared with
                // the bare name. The session's own temporary schema is
                // searched first whether or not the path lists it.
                let bare = match rv.relname.split_once('.') {
                    Some((schema, bare)) => {
                        let on_path = crate::schemas::temp_schema().as_deref() == Some(schema)
                            || crate::schemas::search_path().iter().any(|s| s == schema);
                        // A `public` relation a catalog's name hides is
                        // not visible either (RP-1657).
                        let hidden = schema == "public"
                            && crate::schemas::resolve_unqualified(bare) != rv.relname;
                        if !on_path || hidden {
                            self.buf.push_str(&q(schema));
                            self.buf.push('.');
                        }
                        bare.to_string()
                    }
                    // A `public` table, likewise, while `public` is off the
                    // path (pg_dump sets it empty); `pg_catalog`'s are
                    // always found.
                    None => {
                        if matches!(rv.schemaname.as_str(), "" | "public")
                            && !crate::is_pg_catalog_relation(&rv.relname)
                            && !crate::schemas::search_path().iter().any(|s| s == "public")
                        {
                            self.buf.push_str("public.");
                        }
                        rv.relname.clone()
                    }
                };
                self.buf.push_str(&q(&bare));
                // `get_rte_alias`: a written alias, an alias the column
                // aliases need, or a name `set_rtable_names` changed.
                let shown = self.alias_written(rv)
                    || rte.print_aliases
                    || if rv.relname.contains('.') {
                        rte.refname != bare
                    } else {
                        rte.refname != rv.relname
                    };
                if shown {
                    self.buf.push(' ');
                    self.buf.push_str(&q(&rte.refname));
                }
                if rte.print_aliases {
                    self.column_alias_list(&rte);
                }
            }
            N::RangeFunction(rf) => {
                let rte = entry(self, *at)?;
                *at += 1;
                let (call, _, _) = self.function_item(rf)?;
                // `transformRangeFunction` marks the entry LATERAL when its
                // arguments name a column of this query's other FROM items.
                let mut refs = Vec::new();
                crate::walk_expr(&mut call.clone(), &mut |n| {
                    if let Some(N::ColumnRef(c)) = n.node.as_ref() {
                        refs.push(names(&c.fields));
                    }
                    Ok(())
                })
                .ok()?;
                let level = self.scopes.len().checked_sub(1)?;
                if refs
                    .iter()
                    .any(|f| self.lookup(f).is_some_and(|(scope, _, _)| scope == level))
                {
                    self.buf.push_str("LATERAL ");
                }
                self.expr(&call)?;
                self.buf.push(' ');
                self.buf.push_str(&q(&rte.refname));
                self.column_alias_list(&rte);
            }
            N::RangeSubselect(rs) => {
                let rte = entry(self, *at)?;
                *at += 1;
                if rs.lateral {
                    self.buf.push_str("LATERAL ");
                }
                self.buf.push('(');
                let sub = rs.subquery.as_deref()?;
                if matches!(sub.node.as_ref(), Some(N::SelectStmt(s)) if !s.values_lists.is_empty())
                {
                    let Some(N::SelectStmt(v)) = sub.node.as_ref() else {
                        return None;
                    };
                    self.buf.push(' ');
                    self.values_def(v)?;
                } else {
                    self.subquery_visible(sub)?;
                }
                self.buf.push(')');
                self.buf.push(' ');
                self.buf.push_str(&q(&rte.refname));
                if rte.print_aliases {
                    self.column_alias_list(&rte);
                }
            }
            N::JoinExpr(j) => {
                let open = !self.pretty || j.alias.is_some();
                let rarg = j.rarg.as_deref()?;
                let need_paren_on_right = self.pretty
                    && match rarg.node.as_ref()? {
                        N::JoinExpr(r) => r.alias.is_none(),
                        _ => false,
                    };
                if open {
                    self.buf.push('(');
                }
                self.print_from_item(j.larg.as_deref()?, at)?;
                // The JOIN's own entry follows both inputs' (and the USING
                // alias's, where there is one).
                let join_idx =
                    *at + from_item_entries(rarg)? + usize::from(j.join_using_alias.is_some());
                let rte = entry(self, join_idx)?;
                let info = rte.join.as_deref()?;
                let jt = JoinType::try_from(j.jointype).ok()?;
                // A USING (or NATURAL) join has quals once analysed.
                let has_quals = j.quals.is_some() || !info.using_names.is_empty();
                let word = match jt {
                    JoinType::JoinInner if has_quals => " JOIN ",
                    JoinType::JoinInner => " CROSS JOIN ",
                    JoinType::JoinLeft => " LEFT JOIN ",
                    JoinType::JoinFull => " FULL JOIN ",
                    JoinType::JoinRight => " RIGHT JOIN ",
                    _ => return None,
                };
                self.keyword(word, -PRETTYINDENT_STD, PRETTYINDENT_STD, PRETTYINDENT_JOIN);
                if need_paren_on_right {
                    self.buf.push('(');
                }
                self.print_from_item(rarg, at)?;
                if need_paren_on_right {
                    self.buf.push(')');
                }
                *at = join_idx + 1;
                if !info.using_names.is_empty() {
                    let cols: Vec<String> = info.using_names.iter().map(|c| q(c)).collect();
                    self.buf.push_str(&format!(" USING ({})", cols.join(", ")));
                    if let Some(ua) = j.join_using_alias.as_ref() {
                        self.buf.push_str(&format!(" AS {}", q(&ua.aliasname)));
                    }
                } else if let Some(qual) = j.quals.as_deref() {
                    self.buf.push_str(" ON ");
                    if !self.pretty {
                        self.buf.push('(');
                    }
                    // The ON clause sees the JOIN's inputs only, as they
                    // stand inside it.
                    let level = self.scopes.pop()?;
                    let mut inside = level.clone();
                    for (i, r) in inside.iter_mut().enumerate() {
                        let within =
                            |h: Option<usize>| h.is_some_and(|h| h >= info.start && h < join_idx);
                        if i < info.start || i >= join_idx {
                            r.hidden_by = Some(usize::MAX);
                            continue;
                        }
                        if !within(r.hidden_by) {
                            r.hidden_by = None;
                        }
                        if !within(r.cols_hidden_by) {
                            r.cols_hidden_by = None;
                        }
                    }
                    self.scopes.push(inside);
                    let printed = self.expr(qual);
                    self.scopes.pop();
                    self.scopes.push(level);
                    printed?;
                    if !self.pretty {
                        self.buf.push(')');
                    }
                } else if jt != JoinType::JoinInner {
                    // Without a CROSS JOIN, an ON is needed.
                    self.buf.push_str(" ON TRUE");
                }
                if open {
                    self.buf.push(')');
                }
                if j.alias.is_some() {
                    self.buf.push(' ');
                    self.buf.push_str(&q(&rte.refname));
                    if rte.print_aliases {
                        self.column_alias_list(&rte);
                    }
                }
            }
            _ => return None,
        }
        Some(())
    }
}

/// How many range-table entries a FROM item makes: one for a relation,
/// a subquery or a function, and a JOIN's inputs' plus its own (and its
/// USING alias's).
fn from_item_entries(n: &Node) -> Option<usize> {
    Some(match n.node.as_ref()? {
        N::JoinExpr(j) => {
            from_item_entries(j.larg.as_deref()?)?
                + from_item_entries(j.rarg.as_deref()?)?
                + usize::from(j.join_using_alias.is_some())
                + 1
        }
        _ => 1,
    })
}

/// A column's modifier where the source does not say: none for a type that
/// takes none, unknown for one that does.
fn unknown_typmods(columns: &[(String, String)]) -> Vec<Option<i32>> {
    columns
        .iter()
        .map(|(_, t)| (!has_typmod(t)).then_some(-1))
        .collect()
}

/// `select_common_type` over two column types, as [`Printer::common_type`]
/// resolves them.
pub(crate) fn meet_types(o: &str, t: &str) -> Option<String> {
    if o == t {
        return Some(o.to_string());
    }
    // Two types that are not the same meet on their bases, a domain
    // reduced to its own (`select_common_type`).
    let (ob, tb) = (domain_base(o), domain_base(t));
    if ob.is_some() || tb.is_some() {
        return meet_types(ob.as_deref().unwrap_or(o), tb.as_deref().unwrap_or(t));
    }
    // Two array types coerce as their elements do (RP-1353).
    if is_array(o) && is_array(t) {
        return crate::common_array_type(o, t);
    }
    if let Some((meet, _)) = numeric_meet(o, t) {
        if !meet.is_empty() {
            return Some(meet.to_string());
        }
        // Integers meet at the widest.
        let w = |x: &str| match x {
            "int2" => 1,
            "int4" => 2,
            _ => 3,
        };
        return Some(if w(o) >= w(t) { o } else { t }.to_string());
    }
    // An integer coerces implicitly to oid and oid only by assignment to an
    // integer, so `select_common_type` takes oid either way round.
    if (o == "oid" && is_int(t)) || (is_int(o) && t == "oid") {
        return Some("oid".to_string());
    }
    if !(is_stringish(o) && is_stringish(t)) {
        return None;
    }
    if o == "unknown" || t == "unknown" {
        return Some("text".to_string());
    }
    // One category: the first type stays unless it is the preferred one's
    // rival that only coerces one way -- the next type is taken when the
    // first coerces to it implicitly and it does not coerce back. Among
    // the string types only name -> varchar / bpchar is not implicit
    // (assignment), so a varchar or bpchar meets name at name, and text
    // (preferred) keeps itself (RP-1045).
    let implicit = |from: &str, to: &str| !(from == "name" && matches!(to, "varchar" | "bpchar"));
    Some(
        if o != "text" && implicit(o, t) && !implicit(t, o) {
            t
        } else {
            o
        }
        .to_string(),
    )
}

/// `set_deparse_for_query`'s column naming over one level: the USING
/// columns' names first, down the join tree (`set_using_names`), then every
/// entry's in range-table order (`set_relation_column_names`,
/// `set_join_column_names`), each made unique within its entry, against
/// its enclosing joins' USING names and, when an unnamed JOIN's merged
/// column is not a plain column (`has_dangerous_join_using`), against
/// every USING name of the level.
fn name_columns(level: &mut [Rte], tops: &[usize]) -> Option<()> {
    let unique_using = level.iter().any(|r| {
        r.join
            .as_deref()
            .is_some_and(|j| !j.named && j.merged_var.iter().any(Option::is_none))
    });
    let mut st = Naming {
        colnames: level.iter().map(|r| vec![None; r.columns.len()]).collect(),
        parent_using: vec![Vec::new(); level.len()],
        using_names: vec![Vec::new(); level.len()],
        global: Vec::new(),
        unique_using,
    };
    for &t in tops {
        st.set_using_names(level, t, &[])?;
    }
    for i in 0..level.len() {
        if level[i].using_alias_of.is_some() {
            continue;
        }
        let print_aliases = if level[i].join.is_some() {
            st.set_join_column_names(level, i)?
        } else {
            st.set_relation_column_names(level, i)
        };
        let r = &mut level[i];
        r.printed = st.colnames[i]
            .iter()
            .zip(&r.columns)
            .map(|(p, c)| p.clone().unwrap_or_else(|| c.0.clone()))
            .collect();
        r.print_aliases = print_aliases;
        if let Some(j) = r.join.as_deref_mut() {
            j.using_names = std::mem::take(&mut st.using_names[i]);
        }
    }
    Some(())
}

/// The `deparse_columns` being filled for one level.
struct Naming {
    colnames: Vec<Vec<Option<String>>>,
    parent_using: Vec<Vec<String>>,
    using_names: Vec<Vec<String>>,
    /// `dpns->using_names`.
    global: Vec<String>,
    unique_using: bool,
}

impl Naming {
    fn push_down(&mut self, idx: usize, col: usize, name: &str, level: &[Rte]) -> Option<()> {
        let j = level[idx].join.as_deref()?;
        let (l, r) = *j.sources.get(col)?;
        if let Some(c) = l {
            *self.colnames[j.left].get_mut(c)? = Some(name.to_string());
        }
        if let Some(c) = r {
            *self.colnames[j.right].get_mut(c)? = Some(name.to_string());
        }
        Some(())
    }

    fn set_using_names(&mut self, level: &[Rte], idx: usize, parent: &[String]) -> Option<()> {
        let Some(j) = level[idx].join.as_deref() else {
            return Some(());
        };
        // An unnamed JOIN cannot rename at its level: a name pushed down to
        // it goes on down to its inputs.
        if !j.named {
            for i in 0..self.colnames[idx].len() {
                if let Some(n) = self.colnames[idx][i].clone() {
                    self.push_down(idx, i, &n, level)?;
                }
            }
        }
        let mut parent_using = parent.to_vec();
        for i in 0..j.using.len() {
            let name = match self.colnames[idx][i].clone() {
                Some(n) => n,
                None => {
                    let written = j.alias_cols.get(i).unwrap_or(&j.using[i]);
                    let n = self.make_colname_unique(written, idx);
                    if self.unique_using {
                        self.global.push(n.clone());
                    }
                    self.colnames[idx][i] = Some(n.clone());
                    n
                }
            };
            self.using_names[idx].push(name.clone());
            parent_using.push(name.clone());
            self.push_down(idx, i, &name, level)?;
        }
        self.parent_using[j.left] = parent_using.clone();
        self.parent_using[j.right] = parent_using.clone();
        self.set_using_names(level, j.left, &parent_using)?;
        self.set_using_names(level, j.right, &parent_using)
    }

    /// The entry's `printaliases`.
    fn set_relation_column_names(&mut self, level: &[Rte], idx: usize) -> bool {
        let r = &level[idx];
        let mut changed = false;
        for i in 0..r.columns.len() {
            let name = match self.colnames[idx][i].clone() {
                Some(n) => n,
                None => {
                    let n = self.make_colname_unique(&r.columns[i].0, idx);
                    self.colnames[idx][i] = Some(n.clone());
                    n
                }
            };
            let real = r.real.get(i).unwrap_or(&r.columns[i].0);
            changed |= name != *real;
        }
        match r.kind {
            RteKind::Relation => changed,
            RteKind::Function => true,
            _ => r.alias_cols || changed,
        }
    }

    /// The JOIN's `printaliases`: a named JOIN prints its column aliases
    /// when one differs from its input column's name.
    fn set_join_column_names(&mut self, level: &[Rte], idx: usize) -> Option<bool> {
        let j = level[idx].join.as_deref()?;
        let mut changed = false;
        for i in self.using_names[idx].len()..level[idx].columns.len() {
            let real = match j.sources[i] {
                (Some(c), _) => self.colnames[j.left].get(c)?.clone()?,
                (None, Some(c)) => self.colnames[j.right].get(c)?.clone()?,
                (None, None) => return None,
            };
            if !j.named {
                self.colnames[idx][i] = Some(real);
                continue;
            }
            let name = match self.colnames[idx][i].clone() {
                Some(n) => n,
                None => {
                    let written = j.alias_cols.get(i).unwrap_or(&real).clone();
                    let n = self.make_colname_unique(&written, idx);
                    self.colnames[idx][i] = Some(n.clone());
                    n
                }
            };
            changed |= name != real;
        }
        Some(j.named && changed)
    }

    /// `colname_is_unique`.
    fn is_unique(&self, name: &str, idx: usize) -> bool {
        !self.colnames[idx].iter().flatten().any(|n| n == name)
            && !self.global.iter().any(|n| n == name)
            && !self.parent_using[idx].iter().any(|n| n == name)
    }

    /// `make_colname_unique`: `name_N` for the least N free, the name
    /// clipped to keep the digits within NAMEDATALEN.
    fn make_colname_unique(&self, name: &str, idx: usize) -> String {
        if self.is_unique(name, idx) {
            return name.to_string();
        }
        let mut base = name.to_string();
        let mut i = 0;
        loop {
            i += 1;
            let modname = loop {
                let m = format!("{base}_{i}");
                if m.len() <= MAX_IDENT || base.is_empty() {
                    break m;
                }
                base.pop();
            };
            if self.is_unique(&modname, idx) {
                return modname;
            }
        }
    }
}

fn column_ref(parts: &[&str]) -> Node {
    Node {
        node: Some(N::ColumnRef(pg_query::protobuf::ColumnRef {
            fields: parts
                .iter()
                .map(|p| Node {
                    node: Some(N::String(pg_query::protobuf::String {
                        sval: (*p).to_string(),
                    })),
                })
                .collect(),
            location: -1,
        })),
    }
}

/// `pg_get_viewdef(view)`: the view's `SELECT` as ruleutils prints it, with
/// its leading space and trailing semicolon; `None` for a shape this does
/// not reproduce. `written_aliases` is the definition's
/// [`crate::schemas::written_aliases`], when it was kept.
pub fn viewdef(sql: &str, written_aliases: Option<&[bool]>, cat: &Catalog<'_>) -> Option<String> {
    viewdef_with(sql, written_aliases, cat, false, false)
}

/// `pg_get_viewdef(view, true)`: parentheses only where precedence needs
/// them (PRETTYFLAG_PAREN).
pub fn viewdef_pretty(
    sql: &str,
    written_aliases: Option<&[bool]>,
    cat: &Catalog<'_>,
) -> Option<String> {
    viewdef_with(sql, written_aliases, cat, true, false)
}

fn viewdef_with(
    sql: &str,
    written_aliases: Option<&[bool]>,
    cat: &Catalog<'_>,
    pretty: bool,
    markers: bool,
) -> Option<String> {
    let node = parse_select(sql)?;
    let mut p = Printer::new(cat, 0);
    p.pretty = pretty;
    p.markers = markers;
    p.written_alias = std::rc::Rc::new(written_alias_at(&node, written_aliases));
    p.query(&node, None)?;
    Some(format!("{};", p.buf))
}

/// `written`, one flag per `RangeVar` of `node` in `nodes()` order, keyed
/// by each one's location in the text `node` was parsed from. Nothing when
/// the counts differ: the flags were not taken from this text's tree.
fn written_alias_at(node: &Node, written: Option<&[bool]>) -> std::collections::HashMap<i32, bool> {
    let (Some(written), Some(n)) = (written, node.node.as_ref()) else {
        return Default::default();
    };
    let locations: Vec<i32> = n
        .nodes()
        .into_iter()
        .filter_map(|(n, _, _, _)| match n {
            pg_query::NodeRef::RangeVar(r) => Some(r.location),
            _ => None,
        })
        .collect();
    if locations.len() != written.len() {
        return Default::default();
    }
    locations.into_iter().zip(written.iter().copied()).collect()
}

const MARK_OPEN: char = '\u{1}';
const MARK_ITEM: char = '\u{2}';
const MARK_CLOSE: char = '\u{3}';

/// `pg_get_viewdef(view, wrap_column)`: pretty, with a target-list or FROM
/// item moved to a new line only where ruleutils' `get_target_list` /
/// `get_from_clause` would for that column. `marked` is
/// [`viewdef_marked`]'s output.
pub fn render_wrapped(marked: &str, wrap: i64) -> String {
    let chars: Vec<char> = marked.chars().collect();
    render_level(&chars, wrap)
}

/// One buffer's worth: each item is rendered into a buffer of its own
/// first (as ruleutils prints it into `targetbuf` / `itembuf`), so a nested
/// list's wrapping is measured from that buffer's own last line.
fn render_level(s: &[char], wrap: i64) -> String {
    let mut out = String::new();
    let mut last_multiline = false;
    let mut i = 0;
    while i < s.len() {
        if s[i] != MARK_OPEN {
            out.push(s[i]);
            i += 1;
            continue;
        }
        let kind = s[i + 1];
        let mut j = i + 2;
        let mut nl = String::new();
        while s[j] != MARK_ITEM {
            nl.push(s[j]);
            j += 1;
        }
        let start = j + 1;
        let mut depth = 0;
        let mut k = start;
        loop {
            match s[k] {
                MARK_OPEN => depth += 1,
                MARK_CLOSE if depth == 0 => break,
                MARK_CLOSE => depth -= 1,
                _ => {}
            }
            k += 1;
        }
        let item = render_level(&s[start..k], wrap);
        if kind == 'T' {
            last_multiline = false;
        }
        // A negative column turns wrapping off altogether.
        if wrap >= 0 && item.starts_with('\n') {
            while out.ends_with(' ') {
                out.pop();
            }
        } else if wrap >= 0 && kind != 'T' {
            let line = out.rsplit('\n').next().unwrap_or("").len();
            let overflow = (line + item.len()) as i64 > wrap;
            if overflow || (kind == 't' && last_multiline) {
                while out.ends_with(' ') {
                    out.pop();
                }
                out.push_str(&nl);
            }
        }
        if kind != 'f' {
            // `strchr(targetbuf + leading_nl_pos + 1, '\n')`.
            let rest = item.strip_prefix('\n').unwrap_or(&item);
            last_multiline = rest.contains('\n');
        }
        out.push_str(&item);
        i = k + 1;
    }
    out
}

/// `viewdef_pretty` with each wrap decision left to [`render_wrapped`].
pub fn viewdef_marked(
    sql: &str,
    written_aliases: Option<&[bool]>,
    cat: &Catalog<'_>,
) -> Option<String> {
    viewdef_with(sql, written_aliases, cat, true, true)
}

/// `isSimpleNode` for a boolean expression of type `own` under `parent`.
fn bool_simple(own: BoolExprType, parent: Parent<'_>) -> bool {
    match parent {
        Parent::Bool(p) => match own {
            BoolExprType::NotExpr | BoolExprType::AndExpr => {
                matches!(p, BoolExprType::AndExpr | BoolExprType::OrExpr)
            }
            BoolExprType::OrExpr => p == BoolExprType::OrExpr,
            _ => false,
        },
        _ => false,
    }
}

impl Printer<'_> {
    /// A rule action: `get_insert_query_def` / `_update_` / `_delete_`.
    fn dml(&mut self, n: &Node) -> Option<()> {
        match n.node.as_ref()? {
            N::InsertStmt(ins) => {
                if ins.on_conflict_clause.is_some()
                    || !ins.returning_list.is_empty()
                    || ins.with_clause.is_some()
                {
                    return None;
                }
                let rel = ins.relation.as_ref()?;
                if rel.alias.is_some() {
                    return None;
                }
                let columns = self.relation_columns(&rel.relname)?;
                self.indent += PRETTYINDENT_STD;
                self.buf.push(' ');
                self.buf
                    .push_str(&format!("INSERT INTO {} ", q(&rel.relname)));
                let targets: Vec<(String, String)> = if ins.cols.is_empty() {
                    columns.clone()
                } else {
                    ins.cols
                        .iter()
                        .map(|c| match c.node.as_ref() {
                            Some(N::ResTarget(rt)) if rt.indirection.is_empty() => {
                                columns.iter().find(|(n, _)| *n == rt.name).cloned()
                            }
                            _ => None,
                        })
                        .collect::<Option<Vec<_>>>()?
                };
                let Some(N::SelectStmt(sel)) =
                    ins.select_stmt.as_deref().and_then(|s| s.node.as_ref())
                else {
                    return None;
                };
                let [row] = sel.values_lists.as_slice() else {
                    return None;
                };
                let Some(N::List(values)) = row.node.as_ref() else {
                    return None;
                };
                let used = &targets[..values.items.len().min(targets.len())];
                let cols: Vec<String> = used.iter().map(|(n, _)| q(n)).collect();
                self.buf.push_str(&format!("({}) ", cols.join(", ")));
                self.keyword("VALUES (", -PRETTYINDENT_STD, PRETTYINDENT_STD, 2);
                for (i, (v, (_, ty))) in values.items.iter().zip(used).enumerate() {
                    if i > 0 {
                        self.buf.push_str(", ");
                    }
                    // Only an untyped literal shows the column's type; an
                    // assignment cast is implicit and not printed here.
                    if self.typ(v)? == "unknown" {
                        self.const_as(v, ty)?;
                    } else {
                        self.expr(v)?;
                    }
                }
                self.buf.push(')');
            }
            N::UpdateStmt(u) => {
                if !u.from_clause.is_empty()
                    || !u.returning_list.is_empty()
                    || u.with_clause.is_some()
                {
                    return None;
                }
                let rel = u.relation.as_ref()?;
                if rel.alias.is_some() {
                    return None;
                }
                let columns = self.relation_columns(&rel.relname)?;
                self.scopes.last_mut()?.push(Rte {
                    refname: rel.relname.clone(),
                    name: rel.relname.clone(),
                    columns: columns.clone(),
                    qualified_only: false,
                    ..Default::default()
                });
                self.indent += PRETTYINDENT_STD;
                self.buf.push(' ');
                self.buf
                    .push_str(&format!("UPDATE {} SET ", q(&rel.relname)));
                for (i, t) in u.target_list.iter().enumerate() {
                    let Some(N::ResTarget(rt)) = t.node.as_ref() else {
                        return None;
                    };
                    if !rt.indirection.is_empty() {
                        return None;
                    }
                    let ty = columns.iter().find(|(n, _)| *n == rt.name)?.1.clone();
                    if i > 0 {
                        self.buf.push_str(", ");
                    }
                    self.buf.push_str(&format!("{} = ", q(&rt.name)));
                    let v = rt.val.as_deref()?;
                    if self.typ(v)? == "unknown" {
                        self.const_as(v, &ty)?;
                    } else {
                        self.expr(v)?;
                    }
                }
                if let Some(w) = u.where_clause.as_deref() {
                    self.keyword(" WHERE ", -PRETTYINDENT_STD, PRETTYINDENT_STD, 1);
                    self.expr(w)?;
                }
            }
            N::DeleteStmt(d) => {
                if !d.using_clause.is_empty()
                    || !d.returning_list.is_empty()
                    || d.with_clause.is_some()
                {
                    return None;
                }
                let rel = d.relation.as_ref()?;
                if rel.alias.is_some() {
                    return None;
                }
                let columns = self.relation_columns(&rel.relname)?;
                self.scopes.last_mut()?.push(Rte {
                    refname: rel.relname.clone(),
                    name: rel.relname.clone(),
                    columns,
                    qualified_only: false,
                    ..Default::default()
                });
                self.indent += PRETTYINDENT_STD;
                self.buf.push(' ');
                self.buf
                    .push_str(&format!("DELETE FROM {}", q(&rel.relname)));
                if let Some(w) = d.where_clause.as_deref() {
                    self.keyword(" WHERE ", -PRETTYINDENT_STD, PRETTYINDENT_STD, 1);
                    self.expr(w)?;
                }
            }
            N::SelectStmt(_) => self.query(n, None)?,
            _ => return None,
        }
        Some(())
    }
}

/// The relation a rule or a trigger is on: qualified, or in the pretty form
/// (PRETTYFLAG_SCHEMA) only where the search path does not find it.
pub fn rule_table(table: &str, pretty: bool) -> String {
    if pretty {
        crate::schemas::shown_relation(table)
    } else {
        crate::schemas::qualified_relation(table)
    }
}

/// A trigger's WHEN condition as `pg_get_triggerdef` prints it, `old` and
/// `new` being rows of `table`.
pub fn trigger_when(
    table: &str,
    condition: &str,
    cat: &Catalog<'_>,
    pretty: bool,
) -> Option<String> {
    let mut p = Printer::new(cat, 0);
    let columns = p.relation_columns(table)?;
    p.pretty = pretty;
    p.scopes.push(
        ["old", "new"]
            .map(|n| Rte {
                refname: n.into(),
                name: n.into(),
                columns: columns.clone(),
                qualified_only: true,
                ..Default::default()
            })
            .into(),
    );
    p.expr(&one_expr(condition)?)?;
    Some(p.buf)
}

/// `pg_get_ruledef` / `pg_rules.definition` for an INSERT / UPDATE /
/// DELETE rule (`make_ruledef`), `pretty` as `pg_get_ruledef(rule, true)`.
#[allow(clippy::too_many_arguments)]
pub fn rule_def(
    name: &str,
    table: &str,
    event: &str,
    instead: bool,
    condition: Option<&str>,
    actions: &[String],
    cat: &Catalog<'_>,
    pretty: bool,
) -> Option<String> {
    let mut base = Printer::new(cat, 0);
    let columns = base.relation_columns(table)?;
    // NEW and OLD, as the event gives them.
    let mut pseudo = Vec::new();
    if event != "DELETE" {
        pseudo.push(Rte {
            refname: "new".into(),
            name: "new".into(),
            columns: columns.clone(),
            qualified_only: true,
            ..Default::default()
        });
    }
    if event != "INSERT" {
        pseudo.push(Rte {
            refname: "old".into(),
            name: "old".into(),
            columns,
            qualified_only: true,
            ..Default::default()
        });
    }
    let mut out = format!(
        "CREATE RULE {} AS\n    ON {event} TO {}",
        q(name),
        rule_table(table, pretty)
    );
    if let Some(c) = condition {
        let node = parse_select(&format!("SELECT {c}"))?;
        let Some(N::SelectStmt(s)) = node.node.as_ref() else {
            return None;
        };
        let Some(N::ResTarget(rt)) = s.target_list.first()?.node.as_ref() else {
            return None;
        };
        let mut p = Printer::new(cat, 0);
        p.pretty = pretty;
        p.scopes.push(pseudo.clone());
        p.expr(rt.val.as_deref()?)?;
        out.push_str("\n   WHERE ");
        out.push_str(&p.buf);
    }
    out.push_str(" DO ");
    if instead {
        out.push_str("INSTEAD ");
    }
    let render = |sql: &str| -> Option<String> {
        let node = parse_select(sql)?;
        let mut p = Printer::new(cat, 0);
        p.pretty = pretty;
        p.scopes.push(pseudo.clone());
        p.dml(&node)?;
        Some(p.buf)
    };
    match actions {
        [] => out.push_str("NOTHING"),
        [one] => out.push_str(&render(one)?),
        many => {
            out.push('(');
            for a in many {
                out.push_str(&render(a)?);
                out.push_str(";\n");
            }
            out.push(')');
        }
    }
    out.push(';');
    Some(out)
}

/// The clauses `transformAExprBetween` makes of `x BETWEEN lo AND hi`:
/// `x >= lo` and `x <= hi`, under an AND that the planner flattens into the
/// qual list beside the statement's other conjuncts, so EXPLAIN prints
/// them as two quals (RP-399). `None` for any other node: NOT BETWEEN and
/// the SYMMETRIC forms are an OR, which stays one clause.
pub fn between_clauses(n: &Node) -> Option<[Node; 2]> {
    let Some(N::AExpr(e)) = n.node.as_ref() else {
        return None;
    };
    if e.kind != AExprKind::AexprBetween as i32 {
        return None;
    }
    let Some(N::List(list)) = e.rexpr.as_deref().and_then(|r| r.node.as_ref()) else {
        return None;
    };
    let [lo, hi] = list.items.as_slice() else {
        return None;
    };
    let clause = |op: &str, bound: &Node| Node {
        node: Some(N::AExpr(Box::new(pg_query::protobuf::AExpr {
            kind: AExprKind::AexprOp as i32,
            name: vec![Node {
                node: Some(N::String(pg_query::protobuf::String {
                    sval: op.to_string(),
                })),
            }],
            lexpr: e.lexpr.clone(),
            rexpr: Some(Box::new(bound.clone())),
            location: e.location,
        }))),
    };
    Some([clause(">=", lo), clause("<=", hi)])
}

/// A qual's conjuncts as the planner lists them: nested ANDs flattened
/// (`make_ands_implicit` over an AND `eval_const_expressions` has
/// flattened) and a BETWEEN as its two clauses ([`between_clauses`]).
pub fn and_clauses<'n>(n: &'n Node, out: &mut Vec<std::borrow::Cow<'n, Node>>) {
    match n.node.as_ref() {
        Some(N::BoolExpr(b)) if b.boolop == BoolExprType::AndExpr as i32 => {
            for a in &b.args {
                and_clauses(a, out);
            }
        }
        _ => match between_clauses(n) {
            Some(halves) => out.extend(halves.map(std::borrow::Cow::Owned)),
            None => match not_in_clauses(n) {
                Some(terms) => out.extend(terms.into_iter().map(std::borrow::Cow::Owned)),
                None => out.push(std::borrow::Cow::Borrowed(n)),
            },
        },
    }
}

/// A NOT IN list holding columns, as the AND of its comparisons that the
/// planner flattens into a qual's conjuncts (RP-1047): its column-free
/// members' `<> ALL` when there are several (an IN list of only those),
/// then a `<>` per other member. Every column of an EXPLAIN qual is a Var
/// of the query it filters. `None` for any other node, and for a member
/// holding a sublink, whose columns may be its own.
fn not_in_clauses(n: &Node) -> Option<Vec<Node>> {
    let Some(N::AExpr(e)) = n.node.as_ref() else {
        return None;
    };
    if e.kind != AExprKind::AexprIn as i32 || in_chain_type(e) != BoolExprType::AndExpr {
        return None;
    }
    let Some(N::List(list)) = e.rexpr.as_deref().and_then(|r| r.node.as_ref()) else {
        return None;
    };
    let holds = |x: &Node, f: &dyn Fn(&pg_query::NodeRef<'_>) -> bool| {
        x.node
            .as_ref()
            .is_some_and(|y| f(&y.to_ref()) || y.nodes().iter().any(|(r, _, _, _)| f(r)))
    };
    if list
        .items
        .iter()
        .any(|x| holds(x, &|r| matches!(r, pg_query::NodeRef::SubLink(_))))
    {
        return None;
    }
    let has_var: Vec<bool> = list
        .items
        .iter()
        .map(|x| holds(x, &|r| matches!(r, pg_query::NodeRef::ColumnRef(_))))
        .collect();
    let nonvars: Vec<Node> = list
        .items
        .iter()
        .zip(&has_var)
        .filter(|(_, v)| !**v)
        .map(|(x, _)| x.clone())
        .collect();
    let row = matches!(
        e.lexpr.as_deref().and_then(|l| l.node.as_ref()),
        Some(N::RowExpr(_))
    );
    let mut terms = Vec::new();
    let rest: Vec<Node> = if nonvars.len() > 1 && !row {
        let mut only = (**e).clone();
        only.rexpr = Some(Box::new(Node {
            node: Some(N::List(pg_query::protobuf::List { items: nonvars })),
        }));
        terms.push(Node {
            node: Some(N::AExpr(Box::new(only))),
        });
        list.items
            .iter()
            .zip(&has_var)
            .filter(|(_, v)| **v)
            .map(|(x, _)| x.clone())
            .collect()
    } else {
        list.items.clone()
    };
    terms.extend(rest.into_iter().map(|x| in_term(e, x)));
    (terms.len() > 1).then_some(terms)
}

/// A single-relation WHERE as EXPLAIN shows it: each top-level AND conjunct
/// printed as ruleutils prints it (columns unqualified), with the column it
/// compares to a constant when it is an index-usable shape
/// (`col op const`, op one of `= < <= > >=`). `None` for a shape the printer
/// does not know.
pub fn explain_conjuncts(
    where_clause: &pg_query::protobuf::Node,
    def: &TableDef,
) -> Option<Vec<(String, Option<String>)>> {
    Some(
        explain_conjuncts_costed(where_clause, def)?
            .into_iter()
            .map(|(printed, _)| printed)
            .collect(),
    )
}

/// A conjunct as [`explain_conjuncts`] prints it: its text, and the
/// column an index could take it on.
pub type PrintedConjunct = (String, Option<String>);

/// A conjunct as [`explain_conjuncts`] prints it, with its [`qual_cost`].
pub type CostedConjunct = (PrintedConjunct, Option<f64>);

/// [`explain_conjuncts`], each conjunct with its [`qual_cost`].
pub fn explain_conjuncts_costed(
    where_clause: &pg_query::protobuf::Node,
    def: &TableDef,
) -> Option<Vec<CostedConjunct>> {
    Some(
        explain_conjuncts_ranked(where_clause, def, &def.name)?
            .into_iter()
            .map(|(costed, _)| costed)
            .collect(),
    )
}

/// [`explain_conjuncts_costed`], each conjunct with its position in the
/// relation's `baserestrictinfo` ([`qual_permutations`]): an index scan's
/// `Index Cond` lists a column's clauses in that order, not by cost.
///
/// `relation` is the stored relation's name, where `def` is in scope
/// under an alias (RP-967): its indexes are the relation's (RP-1792).
pub fn explain_conjuncts_ranked(
    where_clause: &pg_query::protobuf::Node,
    def: &TableDef,
    relation: &str,
) -> Option<Vec<(CostedConjunct, usize)>> {
    let stored = (def.name != relation).then(|| TableDef {
        name: relation.to_string(),
        ..def.clone()
    });
    let stored = stored.as_ref().unwrap_or(def);
    let mut parts = Vec::new();
    and_clauses(where_clause, &mut parts);
    parts
        .iter()
        .map(|p| {
            let p: &Node = p;
            let text = rel_ec_relabelled(p, def, expr_node_planned(p, def)?);
            // A column compared through a call's coercion is no index key.
            let column = qual_column(p).filter(|_| column_coercions(&text, &def_types(def)) == 0);
            // A COLLATE of the column's own collation, which
            // `eval_const_expressions` drops: the comparison under it is
            // the index's (`IndexCollMatchesExprColl`, RP-1807).
            let column = column.or_else(|| {
                let Some(N::AExpr(e)) = p.node.as_ref() else {
                    return None;
                };
                let (bare, None) = crate::collated_comparison(e, def)? else {
                    return None;
                };
                qual_column(&Node {
                    node: Some(N::AExpr(Box::new(bare))),
                })
            });
            // An indexed expression compared with a constant: the hidden
            // field of the index keyed on it (`expr_where`), which is that
            // index's key (`match_index_to_operand`).
            let column = column.or_else(|| {
                let (rewritten, _) = crate::expr_where::rewrite(p, stored)?;
                qual_column(&rewritten).filter(|f| crate::expr_where::is_expression_field(f))
            });
            Some((text, column))
        })
        .collect::<Option<Vec<_>>>()
        .map(|printed| {
            let types = def_types(def);
            let costs: Vec<Option<f64>> = parts
                .iter()
                .zip(&printed)
                .map(|(p, (text, _))| qual_cost(p, text, &types))
                .collect();
            let texts: Vec<&str> = printed.iter().map(|p| p.0.as_str()).collect();
            // Clauses the equivalence classes derived share their members
            // by construction (`crate::equivclass`).
            let parts_ref: Vec<&Node> = parts.iter().map(|p| &**p).collect();
            let derived = crate::equivclass::conjuncts_modelled(&parts_ref, def);
            let (restrict, order) = qual_permutations_of(&parts, &texts, &types, derived)
                .unwrap_or_else(|| {
                    let written: Vec<usize> = (0..printed.len()).collect();
                    (written.clone(), written)
                });
            let mut rank = vec![0; printed.len()];
            for (at, i) in restrict.into_iter().enumerate() {
                rank[i] = at;
            }
            order
                .into_iter()
                .map(|i| ((printed[i].clone(), costs[i]), rank[i]))
                .collect()
        })
}

/// Each top-level `OR` conjunct of a WHERE, by the text
/// [`explain_conjuncts`] prints for it, with per arm that arm's conjuncts
/// as [`explain_conjuncts`] prints them (RP-378).
pub type OrArms = Vec<OrConjunct>;

/// One `OR` conjunct of [`OrArms`]: its text, and per arm that arm's
/// conjuncts with the column an index could take each on.
pub type OrConjunct = (String, Vec<Vec<(String, Option<String>)>>);

/// A single-relation WHERE's [`OrArms`]; `None` for a shape the printer
/// does not know.
pub fn explain_or_arms(where_clause: &Node, def: &TableDef) -> Option<OrArms> {
    let mut parts = Vec::new();
    and_clauses(where_clause, &mut parts);
    let mut out = Vec::new();
    for p in &parts {
        let p: &Node = p;
        let Some(N::BoolExpr(b)) = p.node.as_ref() else {
            continue;
        };
        if b.boolop != BoolExprType::OrExpr as i32 {
            continue;
        }
        let text = expr_node_planned(p, def)?;
        let arms = b
            .args
            .iter()
            .map(|a| explain_conjuncts(a, def))
            .collect::<Option<Vec<_>>>()?;
        out.push((text, arms));
    }
    Some(out)
}

/// The column an index-usable conjunct constrains: `column op constant`
/// (either way round) of a B-tree comparison operator, `column BETWEEN
/// constant AND constant` (two such clauses once the parser expands it)
/// and `column IN (constants)` (a `ScalarArrayOpExpr`, which a B-tree
/// index serves); `None` for any other conjunct.
fn qual_column(p: &Node) -> Option<String> {
    let column = |n: Option<&Node>| match n.and_then(|n| n.node.as_ref()) {
        Some(N::ColumnRef(c)) => names(&c.fields).pop(),
        _ => None,
    };
    let constants = |n: Option<&Node>| match n.and_then(|n| n.node.as_ref()) {
        Some(N::List(l)) => !l.items.is_empty() && l.items.iter().all(folded_constant),
        _ => false,
    };
    match p.node.as_ref() {
        // A B-tree searches for NULLs (`amsearchnulls`): `col IS [NOT]
        // NULL` is an index qual (`match_clause_to_indexcol`, RP-1494).
        Some(N::NullTest(t)) => column(t.arg.as_deref()),
        Some(N::AExpr(e))
            if e.kind == AExprKind::AexprBetween as i32 && constants(e.rexpr.as_deref()) =>
        {
            column(e.lexpr.as_deref())
        }
        Some(N::AExpr(e))
            if e.kind == AExprKind::AexprIn as i32
                && crate::operator_name(e).ok() == Some("=")
                && constants(e.rexpr.as_deref()) =>
        {
            column(e.lexpr.as_deref())
        }
        // `col op ANY (array constant)` of a B-tree operator: a
        // ScalarArrayOpExpr, which a B-tree searches by (`amsearcharray`),
        // as it does the IN list that parses to one (RP-1804).
        Some(N::AExpr(e))
            if e.kind == AExprKind::AexprOpAny as i32
                && matches!(
                    crate::operator_name(e).ok(),
                    Some("=" | "<" | "<=" | ">" | ">=")
                )
                && e.rexpr.as_deref().is_some_and(folded_constant) =>
        {
            column(e.lexpr.as_deref())
        }
        Some(N::AExpr(e))
            if e.kind == AExprKind::AexprOp as i32
                && matches!(
                    crate::operator_name(e).ok(),
                    Some("=" | "<" | "<=" | ">" | ">=")
                ) =>
        {
            let col = |n: Option<&Node>| match n.and_then(|n| n.node.as_ref()) {
                Some(N::ColumnRef(c)) => names(&c.fields).pop(),
                _ => None,
            };
            // An InitPlan's parameter is fixed before the scan (RP-440).
            let konst = |n: Option<&Node>| match n.and_then(|n| n.node.as_ref()) {
                Some(N::SubLink(s)) => is_init_plan(s),
                Some(_) => n.is_some_and(folded_constant),
                None => false,
            };
            let (l, r) = (e.lexpr.as_deref(), e.rexpr.as_deref());
            if konst(r) {
                col(l)
            } else if konst(l) {
                col(r)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// An operand the planner holds as a constant: a literal, a cast, a
/// parameter, or an `ARRAY[...]` of them, which `eval_const_expressions`
/// folds to one `Const` (`'{1,1}'::integer[]`, RP-1501), and integer
/// arithmetic over constants (`a = 2 * 3` is `a = 6`, an `Index Cond`,
/// RP-1391).
fn folded_constant(n: &Node) -> bool {
    match n.node.as_ref() {
        Some(N::AConst(_) | N::TypeCast(_) | N::ParamRef(_)) => true,
        Some(N::AArrayExpr(a)) => a.elements.iter().all(folded_constant),
        Some(N::AExpr(_)) => {
            crate::int_fold::folded_int_op(n).is_some()
                || crate::int_fold::folded_const_op(n).is_some()
        }
        _ => false,
    }
}

/// The order PostgreSQL 15's planner leaves a scan's quals in (RP-348). A
/// `column = constant` is absorbed into an equivalence class
/// (`distribute_qual_to_rels`) and put back after the other clauses, one
/// class at a time (`generate_base_implied_equalities`); then
/// `order_qual_clauses` sorts the list by each clause's per-row cost
/// (`cost_qual_eval`), keeping the order of equal costs. Kept as written
/// when a clause's cost or class is not modelled: anything but a column
/// compared with a literal, an `IN` list of literals and a null test, or a
/// column equal to two constants (a class whose clauses are generated
/// otherwise).
fn qual_order(
    parts: &[std::borrow::Cow<'_, Node>],
    printed: Vec<(String, Option<String>)>,
    types: &dyn Fn(&str) -> Option<String>,
) -> Vec<(String, Option<String>)> {
    let texts: Vec<&str> = printed.iter().map(|p| p.0.as_str()).collect();
    match qual_permutation(parts, &texts, types) {
        Some(order) => order.into_iter().map(|i| printed[i].clone()).collect(),
        None => printed,
    }
}

/// [`qual_order`] as the positions of `parts` in PostgreSQL's order;
/// `None` where it keeps them as written.
fn qual_permutation(
    parts: &[std::borrow::Cow<'_, Node>],
    texts: &[&str],
    types: &dyn Fn(&str) -> Option<String>,
) -> Option<Vec<usize>> {
    qual_permutations(parts, texts, types).map(|(_, order)| order)
}

/// [`qual_permutation`], with before it the positions of `parts` as the
/// relation's `baserestrictinfo` holds them: as written, each class's
/// clauses moved after the rest, before `order_qual_clauses` sorts them
/// by cost. That is the order `match_clauses_to_index` gives an index
/// column's clauses (RP-1787).
fn qual_permutations(
    parts: &[std::borrow::Cow<'_, Node>],
    texts: &[&str],
    types: &dyn Fn(&str) -> Option<String>,
) -> Option<(Vec<usize>, Vec<usize>)> {
    qual_permutations_of(parts, texts, types, false)
}

/// [`qual_permutations`]; with `derived`, the clauses are the ones
/// `generate_base_implied_equalities` left (`crate::equivclass`), whose
/// classes share members by construction rather than merging unmodelled.
fn qual_permutations_of(
    parts: &[std::borrow::Cow<'_, Node>],
    texts: &[&str],
    types: &dyn Fn(&str) -> Option<String>,
    derived: bool,
) -> Option<(Vec<usize>, Vec<usize>)> {
    let mut keyed = Vec::with_capacity(texts.len());
    // Each class member's key, and whether it is a member of an equality
    // with no constant, whose keys hold no location: a class sharing a
    // member with one is merged, wherever the member was written.
    let mut classes: Vec<(String, bool)> = Vec::new();
    for (i, (p, text)) in parts.iter().zip(texts.iter()).enumerate() {
        let (cost, class) = qual_cost_and_class(p, text, types)?;
        if let Some(c) = &class {
            let no_constant = c.len() == 2;
            let shared = |m: &String| {
                classes.iter().any(|(k, other)| {
                    k == m
                        || ((no_constant || *other) && without_locations(k) == without_locations(m))
                })
            };
            if !derived && c.iter().any(shared) {
                return None;
            }
            classes.extend(c.iter().map(|m| (m.clone(), no_constant)));
        }
        keyed.push((class.is_some(), cost, i));
    }
    // The classes' clauses after the rest, then a stable sort by cost.
    keyed.sort_by_key(|k| k.0);
    let restrict = keyed.iter().map(|(_, _, i)| *i).collect();
    keyed.sort_by(|a, b| a.1.total_cmp(&b.1));
    Some((restrict, keyed.into_iter().map(|(_, _, i)| i).collect()))
}

/// A printed clause's per-row cost (`cost_qual_eval`) in operators, each
/// one `cpu_operator_cost`; `None` where it is not modelled.
fn qual_cost(part: &Node, text: &str, types: &dyn Fn(&str) -> Option<String>) -> Option<f64> {
    let (cost, _) = qual_cost_and_class(part, text, types)?;
    Some(cost / crate::costsize::CPU_OPERATOR_COST)
}

/// The two members of an `=` clause, each keyed as [`qual_permutation`]
/// keys an equivalence class's member: a column by its name, any other
/// expression by its parse tree, wherever it was written.
pub(crate) fn equality_members(n: &Node) -> Option<[String; 2]> {
    let Some(N::AExpr(e)) = n.node.as_ref() else {
        return None;
    };
    if e.kind != AExprKind::AexprOp as i32 || crate::operator_name(e).ok()? != "=" {
        return None;
    }
    let key = |m: &Node| match m.node.as_ref() {
        Some(N::ColumnRef(c)) => names(&c.fields).pop(),
        _ => Some(without_locations(&format!("{:?}", Some(m)))),
    };
    Some([key(e.lexpr.as_deref()?)?, key(e.rexpr.as_deref()?)?])
}

/// A parse tree's debug text without the offsets where it was written.
pub(crate) fn without_locations(text: &str) -> String {
    static LOCATION: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    LOCATION
        .get_or_init(|| regex::Regex::new(r"location: -?\d+").expect("a fixed pattern"))
        .replace_all(text, "")
        .into_owned()
}

/// A clause's per-row cost, and the members of the equivalence class it
/// joins: a column or expression, or the two sides of an equality with
/// no constant.
fn qual_cost_and_class(
    part: &Node,
    text: &str,
    types: &dyn Fn(&str) -> Option<String>,
) -> Option<(f64, Option<Vec<String>>)> {
    use crate::costsize::CPU_OPERATOR_COST as OP;
    // A literal, cast or not, or an `ARRAY[...]` of them, which
    // `eval_const_expressions` folds to one `Const` (RP-1501).
    fn folded_literal(n: Option<&Node>) -> bool {
        match n.and_then(|n| n.node.as_ref()) {
            Some(N::AConst(_)) => true,
            Some(N::AArrayExpr(a)) => a.elements.iter().all(|e| folded_literal(Some(e))),
            Some(N::TypeCast(t)) => {
                matches!(
                    t.arg.as_deref().and_then(|a| a.node.as_ref()),
                    Some(N::AConst(_) | N::AArrayExpr(_))
                ) && folded_literal(t.arg.as_deref())
            }
            _ => false,
        }
    }
    let literal = |n: Option<&Node>| match n.and_then(|n| n.node.as_ref()) {
        // An InitPlan's parameter is pseudoconstant (RP-440).
        Some(N::SubLink(s)) => is_init_plan(s),
        _ => folded_literal(n),
    };
    let column = |n: Option<&Node>| match n.and_then(|n| n.node.as_ref()) {
        Some(N::ColumnRef(c)) => names(&c.fields).pop(),
        _ => None,
    };
    // Any other clause built only of what `cost_qual_eval` prices by its
    // operators and calls (RP-406): those, and one more per coercion of a
    // column the printer shows (`(a)::numeric`, a function call; a
    // relabelling to text is free). An equality stays unmodelled: it
    // joins an equivalence class, which is placed otherwise.
    let priced = |n: &Node, text: &str| -> Option<(f64, Option<Vec<String>>)> {
        // A cast written on a column is priced from the text, as the
        // printer's coercions are.
        let mut bare = n.clone();
        let _ = crate::walk_expr(&mut bare, &mut |x| {
            if let Some(N::TypeCast(t)) = x.node.as_ref() {
                if let Some(arg) = t
                    .arg
                    .as_deref()
                    .filter(|a| matches!(a.node, Some(N::ColumnRef(_))))
                {
                    *x = arg.clone();
                }
            }
            Ok(())
        });
        let n = &bare;
        // A call of a built-in costs its `procost` (RP-411).
        let ops = crate::joins::filter_qual_cost(n)?;
        let cost = (ops + column_coercions(text, types) as f64) * OP;
        // A clause with a volatile call joins no equivalence class
        // (`check_mergejoinable`), and stays where it was written.
        if crate::correlated::has_volatile_call(n) {
            return Some((cost, None));
        }
        if let Some(N::AExpr(e)) = n.node.as_ref() {
            if e.kind == AExprKind::AexprOp as i32 && crate::operator_name(e).ok()? == "=" {
                if !literal(e.rexpr.as_deref()) {
                    // Two sides that both read the row (`(a)::text ||
                    // 'x'::text = b`) make a class of their own, which
                    // `generate_base_implied_equalities_no_const` puts
                    // back as the clause (RP-1390).
                    if literal(e.lexpr.as_deref()) {
                        return None;
                    }
                    return Some((cost, Some(equality_members(n)?.to_vec())));
                }
                // An expression equal to a constant joins an equivalence
                // class of its own, keyed by the expression.
                return Some((cost, Some(vec![format!("{:?}", e.lexpr)])));
            }
        }
        Some((cost, None))
    };
    // (cost, the column of an equivalence class it joins).
    let classify = |n: &Node, text: &str| -> Option<(f64, Option<Vec<String>>)> {
        // A coercion of the column that is a function call (not varchar's
        // relabelling to text) costs an operator more.
        if text.starts_with("((")
            && (!text.contains(")::text ") || column_coercions(text, types) > 0)
        {
            return priced(n, text);
        }
        (|| match n.node.as_ref()? {
            N::AExpr(e) if e.kind == AExprKind::AexprOp as i32 => {
                let op = crate::operator_name(e).ok()?;
                if !matches!(op, "=" | "<>" | "!=" | "<" | "<=" | ">" | ">=") {
                    return None;
                }
                // The literal on either side: `3 = a` joins the class of
                // `a` as `a = 3` does (`process_equivalence` takes both
                // operand orders, RP-1137).
                let col = match column(e.lexpr.as_deref()) {
                    Some(col) if literal(e.rexpr.as_deref()) => col,
                    _ if literal(e.lexpr.as_deref()) => column(e.rexpr.as_deref())?,
                    _ => return None,
                };
                Some((OP, (op == "=").then(|| vec![col])))
            }
            N::AExpr(e) if e.kind == AExprKind::AexprIn as i32 => {
                let op = crate::operator_name(e).ok()?;
                let col = column(e.lexpr.as_deref())?;
                let Some(N::List(list)) = e.rexpr.as_deref().and_then(|r| r.node.as_ref()) else {
                    return None;
                };
                if !list.items.iter().all(|i| literal(Some(i))) {
                    return None;
                }
                match list.items.len() {
                    // One element is the plain operator.
                    1 => Some((OP, (op == "=").then(|| vec![col]))),
                    n if n >= 9 => Some((2.0 * OP, None)),
                    n => Some((OP * n as f64 * 0.5, None)),
                }
            }
            N::NullTest(t) => {
                column(t.arg.as_deref())?;
                Some((0.0, None))
            }
            _ => None,
        })()
        .or_else(|| priced(n, text))
    };
    classify(part, text)
}

/// A table's column types by name, for [`qual_order`].
fn def_types(def: &TableDef) -> impl Fn(&str) -> Option<String> + '_ {
    |col| {
        def.columns
            .iter()
            .find(|c| c.name == col)
            .map(|c| c.pg_type.clone())
    }
}

/// The coercions of a column a printed qual shows that are a call
/// (`(a)::numeric`), each costing one operator; a relabelling to text is
/// free, a cast of a column of a type with no binary coercion to text a
/// `CoerceViaIO` of two (output and input function). A column whose type
/// `types` does not know counts a cast to text as free.
fn column_coercions(text: &str, types: &dyn Fn(&str) -> Option<String>) -> usize {
    let b = text.as_bytes();
    let mut count = 0;
    for (i, _) in text.match_indices(")::") {
        // `(ident)::` -- a column, not a parenthesised expression or a
        // quoted literal.
        let Some(open) = text[..i].rfind('(') else {
            continue;
        };
        let inner = &text[open + 1..i];
        if inner.is_empty()
            || !inner
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'.' || c == b'"')
            || inner.bytes().next().is_some_and(|c| c.is_ascii_digit())
        {
            continue;
        }
        let rest = &text[i + 3..];
        if rest.starts_with("text") && !b.get(i + 7).is_some_and(|c| c.is_ascii_alphanumeric()) {
            // `varchar`'s is a relabelling, free; `bpchar`'s and `name`'s
            // a call (`rtrim1`, `text(name)`), `procost` 1 (RP-1586);
            // any other type's its output and `text`'s input.
            count += match types(inner.trim_matches('"'))
                .map(|t| base_type(&t))
                .as_deref()
            {
                Some("text" | "varchar" | "character varying") | None => 0,
                Some("bpchar" | "character" | "name") => 1,
                Some(_) => 2,
            };
            continue;
        }
        count += 1;
    }
    count
}

/// One relation's equality of two of its columns as its equivalence class
/// leaves it (`canonicalize_ec_expression`), as [`ec_relabelled`] does a
/// join's: the member whose collation is the default, the other's not, is
/// relabelled to its own type under the class's collation (`(t)::text =
/// n` over a text `t` and a name `n`, whose collation is `"C"`; `(b)::
/// character(3) = bc` over two `char(3)`, one `collate "C"`), measured on
/// PostgreSQL 15.20. A `varchar` member already prints its cast to text;
/// two collations neither of them the default conflict.
fn rel_ec_relabelled(part: &Node, def: &TableDef, text: String) -> String {
    let Some(N::AExpr(a)) = part.node.as_ref() else {
        return text;
    };
    let equality = a.kind == AExprKind::AexprOp as i32
        && matches!(a.name.as_slice(),
            [one] if matches!(one.node.as_ref(), Some(N::String(op)) if op.sval == "="));
    if !equality {
        return text;
    }
    let member = |n: Option<&Node>| -> Option<(&'static str, String, String)> {
        let Some(N::ColumnRef(c)) = n?.node.as_ref() else {
            return None;
        };
        let column = def.column(&names(&c.fields).pop()?)?;
        if column.extra.get_str("domain_type").is_ok() {
            return None;
        }
        let (kind, shown, collation) = match base_type(&column.pg_type).as_str() {
            "text" => ("text", "text".to_string(), "default"),
            "bpchar" | "character" => (
                "bpchar",
                if column.typmod > 4 {
                    format!("character({})", column.typmod - 4)
                } else {
                    "bpchar".to_string()
                },
                "default",
            ),
            "name" => ("name", "name".to_string(), "C"),
            _ => return None,
        };
        let collation = crate::collation::column_collation(column).map_or_else(
            || collation.to_string(),
            |c| c.trim_matches('"').to_string(),
        );
        Some((kind, shown, collation))
    };
    let (Some((lk, lt, lc)), Some((rk, rt, rc))) =
        (member(a.lexpr.as_deref()), member(a.rexpr.as_deref()))
    else {
        return text;
    };
    let one_class = lk == rk || matches!((lk, rk), ("text", "name") | ("name", "text"));
    let left = match (lc.as_str(), rc.as_str()) {
        _ if lc == rc || !one_class => return text,
        ("default", _) => true,
        (_, "default") => false,
        _ => return text,
    };
    let (node, shown) = if left {
        (a.lexpr.as_deref(), lt)
    } else {
        (a.rexpr.as_deref(), rt)
    };
    let Some(operand) = node.and_then(|n| expr_node_planned(n, def)) else {
        return text;
    };
    let relabelled = format!("({operand})::{shown}");
    if left {
        match text.strip_prefix(&format!("({operand} = ")) {
            Some(rest) => format!("({relabelled} = {rest}"),
            None => text,
        }
    } else {
        match text.strip_suffix(&format!(" = {operand})")) {
            Some(rest) => format!("{rest} = {relabelled})"),
            None => text,
        }
    }
}

/// An inner join's equality as its equivalence class leaves it
/// (`canonicalize_ec_expression`): a member whose collation is not the
/// class's is relabelled to it, a RelabelType an operator's operand
/// prints (`(a.a)::text = b.t` over a `default` and a `"C"` column,
/// RP-1502). The class's collation is `select_common_collation`'s: the
/// default yields to any other implicit collation.
fn ec_relabelled(p: &mut Printer<'_>, part: &Node, text: String) -> Option<String> {
    let Some(N::AExpr(a)) = part.node.as_ref() else {
        return Some(text);
    };
    let equality = a.kind == AExprKind::AexprOp as i32
        && matches!(a.name.as_slice(),
            [one] if matches!(one.node.as_ref(), Some(N::String(op)) if op.sval == "="));
    if !equality {
        return Some(text);
    }
    let (Some(l), Some(r)) = (a.lexpr.as_deref(), a.rexpr.as_deref()) else {
        return Some(text);
    };
    // A COLLATE on one member is the class's collation (RP-1971): the
    // other member, a column of another, is relabelled to it; the COLLATE's
    // own member already prints its RelabelType.
    let collate = |n: &Node| match n.node.as_ref() {
        Some(N::CollateClause(c)) => Some(crate::collation::clause_name(c)),
        _ => None,
    };
    if let Some((left, class)) = match (collate(l), collate(r)) {
        (None, Some(c)) => Some((true, c)),
        (Some(c), None) => Some((false, c)),
        _ => None,
    } {
        let other = if left { l } else { r };
        let Some((ty, own)) = p.column_ref_collation(other) else {
            return Some(text);
        };
        if own == class {
            return Some(text);
        }
        p.buf.clear();
        p.expr(other)?;
        let operand = std::mem::take(&mut p.buf);
        let relabelled = format!("({operand})::{ty}");
        return Some(if left {
            match text.strip_prefix(&format!("({operand} = ")) {
                Some(rest) => format!("({relabelled} = {rest}"),
                None => text,
            }
        } else {
            match text.strip_suffix(&format!(" = {operand})")) {
                Some(rest) => format!("{rest} = {relabelled})"),
                None => text,
            }
        });
    }
    let (Some((lt, lc)), Some((rt, rc))) = (p.column_ref_collation(l), p.column_ref_collation(r))
    else {
        return Some(text);
    };
    let left = match (lc.as_str(), rc.as_str()) {
        _ if lc == rc || lt != rt => return Some(text),
        ("default", _) => true,
        (_, "default") => false,
        _ => return Some(text),
    };
    p.buf.clear();
    p.expr(if left { l } else { r })?;
    let operand = std::mem::take(&mut p.buf);
    let relabelled = format!("({operand})::{lt}");
    Some(if left {
        match text.strip_prefix(&format!("({operand} = ")) {
            Some(rest) => format!("({relabelled} = {rest}"),
            None => text,
        }
    } else {
        match text.strip_suffix(&format!(" = {operand})")) {
            Some(rest) => format!("{rest} = {relabelled})"),
            None => text,
        }
    })
}

/// Each JOIN's ON condition in a SELECT's FROM, post-order (a left-deep
/// join's inner joins first), printed as EXPLAIN does (qualified).
pub fn join_conditions(
    s: &pg_query::protobuf::SelectStmt,
    cat: &Catalog<'_>,
) -> Option<Vec<String>> {
    Some(
        join_conditions_split(s, cat)?
            .into_iter()
            .map(|(c, _)| c)
            .collect(),
    )
}

/// [`join_conditions`], each with its split for a hash or merge join: an
/// ON that ANDs an equality between the join's two sides with conjuncts
/// that are not one gives `Some((join clauses, the rest))`. Only the
/// equalities are the hash (or merge) clauses (`hash_inner_and_outer`,
/// `select_mergejoin_clauses`); the rest is the join's `joinqual`, printed
/// as its `Join Filter` (RP-375). `None` where the ON is all one or the
/// other.
#[allow(clippy::type_complexity)]
pub fn join_conditions_split(
    s: &pg_query::protobuf::SelectStmt,
    cat: &Catalog<'_>,
) -> Option<Vec<(String, Option<(String, String)>)>> {
    let mut p = Printer::new(cat, 0);
    p.legacy_joins = true;
    // EXPLAIN prints the planned clauses, constants folded.
    p.fold_consts = true;
    p.pretty_indent = false;
    // The statement's CTEs, which a join side's `CTE Scan` reads by
    // their columns (RP-1158).
    p.push_statement_ctes(s)?;
    let mut rtes = Vec::new();
    p.collect_rtes(&s.from_clause, &mut rtes)?;
    p.scopes.push(rtes);
    // The names a FROM item's relations go by.
    fn refnames(n: &Node, out: &mut Vec<String>) {
        match n.node.as_ref() {
            Some(N::RangeVar(r)) => out.push(
                r.alias
                    .as_ref()
                    .map(|a| a.aliasname.clone())
                    .unwrap_or_else(|| r.relname.clone()),
            ),
            Some(N::RangeSubselect(r)) => {
                if let Some(a) = r.alias.as_ref() {
                    out.push(a.aliasname.clone());
                }
            }
            Some(N::JoinExpr(j)) => {
                for side in [j.larg.as_deref(), j.rarg.as_deref()].into_iter().flatten() {
                    refnames(side, out);
                }
            }
            _ => {}
        }
    }
    // The relations an expression's columns belong to; `None` when one
    // does not resolve.
    fn rels_of(p: &Printer<'_>, n: &Node) -> Option<Vec<String>> {
        let mut rels: Vec<String> = Vec::new();
        let mut ok = true;
        let mut copy = n.clone();
        crate::walk_expr(&mut copy, &mut |x| {
            if let Some(N::ColumnRef(c)) = x.node.as_ref() {
                match p.resolve(&names(&c.fields)) {
                    Some((rel, _, _)) => {
                        if !rels.contains(&rel) {
                            rels.push(rel);
                        }
                    }
                    None => ok = false,
                }
            }
            Ok(())
        })
        .ok()?;
        ok.then_some(rels)
    }
    // `left op right` with `=`, one operand over the join's left side
    // only and the other over its right side only: a hashable clause
    // (`clause_sides_match_join`).
    fn hashable(p: &Printer<'_>, c: &Node, left: &[String], right: &[String]) -> bool {
        let Some(N::AExpr(a)) = c.node.as_ref() else {
            return false;
        };
        let is_eq = a.kind == pg_query::protobuf::AExprKind::AexprOp as i32
            && matches!(
                a.name.as_slice(),
                [one] if matches!(one.node.as_ref(), Some(N::String(op)) if op.sval == "=")
            );
        if !is_eq {
            return false;
        }
        let (Some(l), Some(r)) = (a.lexpr.as_deref(), a.rexpr.as_deref()) else {
            return false;
        };
        let (Some(lr), Some(rr)) = (rels_of(p, l), rels_of(p, r)) else {
            return false;
        };
        let within = |rels: &[String], side: &[String]| {
            !rels.is_empty() && rels.iter().all(|x| side.contains(x))
        };
        (within(&lr, left) && within(&rr, right)) || (within(&lr, right) && within(&rr, left))
    }
    type Out = Vec<(String, Option<(String, String)>)>;
    fn walk(p: &mut Printer<'_>, n: &Node, out: &mut Out) -> Option<()> {
        if let Some(N::JoinExpr(j)) = n.node.as_ref() {
            walk(p, j.larg.as_deref()?, out)?;
            walk(p, j.rarg.as_deref()?, out)?;
            match j.quals.as_deref() {
                Some(q) => {
                    p.buf.clear();
                    p.expr(q)?;
                    let mut whole = std::mem::take(&mut p.buf);
                    let (mut left, mut right) = (Vec::new(), Vec::new());
                    refnames(j.larg.as_deref()?, &mut left);
                    refnames(j.rarg.as_deref()?, &mut right);
                    let mut parts = Vec::new();
                    and_clauses(q, &mut parts);
                    let mut hash = Vec::new();
                    let mut rest: Vec<(f64, String)> = Vec::new();
                    for part in &parts {
                        let part: &Node = part;
                        p.buf.clear();
                        p.expr(part)?;
                        let text = std::mem::take(&mut p.buf);
                        if hashable(p, part, &left, &right) {
                            if let Ok(JoinType::JoinInner) = JoinType::try_from(j.jointype) {
                                let relabelled = ec_relabelled(p, part, text.clone())?;
                                if relabelled != text {
                                    whole = whole.replacen(&text, &relabelled, 1);
                                    hash.push(relabelled);
                                    continue;
                                }
                            }
                            hash.push(text);
                        } else {
                            // A cancel stops the walk; it stays pending
                            // for the statement's next cancellation point.
                            qual_operators(part).ok()?;
                            let ops = crate::joins::qual_operators(part) + io_casts(p, part) as f64;
                            rest.push((ops, text));
                        }
                    }
                    // `order_qual_clauses`: the join filter cheapest first,
                    // a stable sort by each clause's operators.
                    rest.sort_by(|a, b| a.0.total_cmp(&b.0));
                    let rest: Vec<String> = rest.into_iter().map(|(_, t)| t).collect();
                    let and = |v: &[String]| match v {
                        [one] => one.clone(),
                        many => format!("({})", many.join(" AND ")),
                    };
                    let split =
                        (!hash.is_empty() && !rest.is_empty()).then(|| (and(&hash), and(&rest)));
                    // A nested loop's Join Filter is the whole qual list:
                    // flattened (a BETWEEN expanded to its two
                    // comparisons, RP-903) and cheapest first (RP-924).
                    let whole = if hash.is_empty() && rest.len() > 1 {
                        and(&rest)
                    } else {
                        whole
                    };
                    out.push((whole, split));
                }
                None => out.push((String::new(), None)),
            }
        }
        Some(())
    }
    let mut out = Vec::new();
    for item in &s.from_clause {
        walk(&mut p, item, &mut out)?;
    }
    Some(out)
}

/// A joined SELECT's WHERE as EXPLAIN places it: each AND conjunct printed
/// qualified, with the relation it belongs to when it names exactly one
/// relation that no outer join makes nullable (PostgreSQL pushes that one
/// down to the relation's scan; any other stays on the join), and, for a
/// pushed-down `column op constant`, the column, which an index scan of
/// the relation may take as its `Index Cond` (RP-369).
pub fn join_where(s: &pg_query::protobuf::SelectStmt, cat: &Catalog<'_>) -> Option<Vec<JoinQual>> {
    let w = s.where_clause.as_deref()?;
    let mut p = Printer::new(cat, 0);
    p.legacy_joins = true;
    // EXPLAIN prints the planned clauses, constants folded.
    p.fold_consts = true;
    p.pretty_indent = false;
    // The statement's CTEs, as [`join_conditions_split`] reads them: a
    // comma join's WHERE over a `CTE Scan` (RP-1330).
    p.push_statement_ctes(s)?;
    let mut rtes = Vec::new();
    p.collect_rtes(&s.from_clause, &mut rtes)?;
    p.scopes.push(rtes);
    // The relations an outer join can null-extend.
    fn refnames(n: &Node, out: &mut Vec<String>) {
        match n.node.as_ref() {
            Some(N::RangeVar(r)) => out.push(
                r.alias
                    .as_ref()
                    .map(|a| a.aliasname.clone())
                    .unwrap_or_else(|| r.relname.clone()),
            ),
            Some(N::RangeSubselect(r)) => {
                if let Some(a) = r.alias.as_ref() {
                    out.push(a.aliasname.clone());
                }
            }
            Some(N::JoinExpr(j)) => {
                for side in [j.larg.as_deref(), j.rarg.as_deref()].into_iter().flatten() {
                    refnames(side, out);
                }
            }
            _ => {}
        }
    }
    // `reduce_outer_joins`: a side some WHERE conjunct proves non-NULL is
    // not null-extended, its join an inner one (`find_nonnullable_rels`).
    fn nullable(n: &Node, nonnull: &[String], out: &mut Vec<String>) {
        if let Some(N::JoinExpr(j)) = n.node.as_ref() {
            let (l, r) = (j.larg.as_deref(), j.rarg.as_deref());
            let forced = |x: &Node| {
                let mut names = Vec::new();
                refnames(x, &mut names);
                names.iter().any(|n| nonnull.contains(n))
            };
            let side = |x: Option<&Node>, out: &mut Vec<String>| {
                if let Some(x) = x.filter(|x| !forced(x)) {
                    refnames(x, out);
                }
            };
            match JoinType::try_from(j.jointype) {
                Ok(JoinType::JoinLeft) => side(r, out),
                Ok(JoinType::JoinRight) => side(l, out),
                Ok(JoinType::JoinFull) => {
                    side(l, out);
                    side(r, out);
                }
                _ => {}
            }
            for side in [l, r].into_iter().flatten() {
                nullable(side, nonnull, out);
            }
        }
    }
    let mut parts = Vec::new();
    and_clauses(w, &mut parts);
    // The relations a conjunct proves non-NULL, as the planner's own
    // `reduce_outer_joins` finds them (`nonnullable.rs`), so the
    // printed plan reduces the joins the executed one does: a comparison
    // over columns under a cast or arithmetic (`(s.a * 2) > 4`), or `IS
    // NOT NULL` of one (RP-405).
    let mut nonnull: Vec<String> = Vec::new();
    {
        let owner = |name: &str| p.resolve(&[name.to_string()]).map(|(rel, _, _)| rel);
        let type_of = |n: &Node| crate::optype::type_in_statement(s, n, cat.lookup);
        for part in &parts {
            for rel in crate::nonnullable::strict_aliases(part, &owner, &type_of, cat.lookup, None)
            {
                if !nonnull.contains(&rel) {
                    nonnull.push(rel);
                }
            }
        }
    }
    let mut nulls = Vec::new();
    for item in &s.from_clause {
        nullable(item, &nonnull, &mut nulls);
    }
    let mut out = Vec::new();
    for part in &parts {
        let part: &Node = part;
        p.buf.clear();
        p.expr(part)?;
        let text = std::mem::take(&mut p.buf);
        let mut rels: Vec<String> = Vec::new();
        let mut copy = part.clone();
        crate::walk_expr(&mut copy, &mut |n| {
            if let Some(N::ColumnRef(c)) = n.node.as_ref() {
                if let Some((rel, _, _)) = p.resolve(&names(&c.fields)) {
                    if !rels.contains(&rel) {
                        rels.push(rel);
                    }
                }
            }
            Ok(())
        })
        .ok()?;
        let home = match rels.as_slice() {
            [one] if !nulls.contains(one) => Some(one.clone()),
            _ => None,
        };
        // A scan's own filter prints its columns bare (`show_scan_qual`).
        let text = if home.is_some() {
            p.unqualified = true;
            p.buf.clear();
            p.expr(part)?;
            p.unqualified = false;
            std::mem::take(&mut p.buf)
        } else {
            text
        };
        let column = home.as_ref().and_then(|_| qual_column(part));
        out.push((text, home, column, rels, None));
    }
    let types = |home: &str, col: &str| {
        p.scopes
            .last()?
            .iter()
            .find(|r| r.refname == home || r.name == home)?
            .columns
            .iter()
            .find(|c| c.0 == col)
            .map(|c| c.1.clone())
    };
    for (qual, part) in out.iter_mut().zip(&parts) {
        if let Some(home) = &qual.1 {
            qual.4 = qual_cost(part, &qual.0, &|c| types(home, c));
        }
    }
    order_scan_quals(&mut out, &parts, &types);
    Some(out)
}

/// A joined SELECT's WHERE `OR` conjuncts that each read one relation, by
/// that relation's name as [`join_where`] gives a conjunct's home: each
/// conjunct's text as [`join_where`] prints it, with its arms as
/// [`explain_or_arms`] gives a lone scan's (RP-1413), so a join side read
/// through a BitmapOr places them as `create_bitmap_scan_plan` does. A
/// conjunct the printer does not know, over a renamed column list, or over
/// anything but a table, is left out.
pub fn join_or_arms(
    s: &pg_query::protobuf::SelectStmt,
    cat: &Catalog<'_>,
) -> Vec<(String, OrArms)> {
    let mut out: Vec<(String, OrArms)> = Vec::new();
    let Some(w) = s.where_clause.as_deref() else {
        return out;
    };
    let mut p = Printer::new(cat, 0);
    p.legacy_joins = true;
    p.fold_consts = true;
    p.pretty_indent = false;
    if p.push_statement_ctes(s).is_none() {
        return out;
    }
    let mut rtes = Vec::new();
    if p.collect_rtes(&s.from_clause, &mut rtes).is_none() {
        return out;
    }
    p.scopes.push(rtes);
    let mut parts = Vec::new();
    and_clauses(w, &mut parts);
    for part in &parts {
        let part: &Node = part;
        let Some(N::BoolExpr(b)) = part.node.as_ref() else {
            continue;
        };
        if b.boolop != BoolExprType::OrExpr as i32 {
            continue;
        }
        let mut rels: Vec<String> = Vec::new();
        let mut copy = part.clone();
        if crate::walk_expr(&mut copy, &mut |n| {
            if let Some(N::ColumnRef(c)) = n.node.as_ref() {
                if let Some((rel, _, _)) = p.resolve(&names(&c.fields)) {
                    if !rels.contains(&rel) {
                        rels.push(rel);
                    }
                }
            }
            Ok(())
        })
        .is_err()
        {
            continue;
        }
        let [rel] = rels.as_slice() else {
            continue;
        };
        let Some(rte) = p.scopes.last().and_then(|scope| {
            scope.iter().find(|r| {
                r.refname == *rel
                    && r.kind == RteKind::Relation
                    && !r.alias_cols
                    && !r.relname.is_empty()
            })
        }) else {
            continue;
        };
        let Some(def) = (cat.lookup)(&rte.relname) else {
            continue;
        };
        // The text the scan prints, its columns bare (`show_scan_qual`).
        p.unqualified = true;
        p.buf.clear();
        let printed = p.expr(part);
        p.unqualified = false;
        let text = std::mem::take(&mut p.buf);
        if printed.is_none() {
            continue;
        }
        let arms = b
            .args
            .iter()
            .map(|a| {
                let mut a = a.clone();
                crate::joins::strip_qualifier(&mut a);
                explain_conjuncts(&a, &def)
            })
            .collect::<Option<Vec<_>>>();
        let Some(arms) = arms else {
            continue;
        };
        match out.iter_mut().find(|(r, _)| r == rel) {
            Some((_, list)) => list.push((text, arms)),
            None => out.push((rel.clone(), vec![(text, arms)])),
        }
    }
    out
}

/// A join's equivalence classes in the order PostgreSQL 15 creates them
/// (`root->eq_classes`, RP-1101), each as the `(relation, column)` members
/// it has: `deconstruct_jointree` hands every qual to
/// `distribute_qual_to_rels` depth first -- a JOIN's two sides, then its
/// ON's conjuncts, and the WHERE's last -- and each `x = y` joins the
/// class of `x` or of `y` (`process_equivalence`; a constant is a member
/// too), or starts one at the list's end. A clause whose two sides are in
/// different classes merges the second into the first, which keeps its
/// place. `generate_base_implied_equalities` gives each scan its classes'
/// equalities in this order. In a LEFT JOIN of two tables, an ON
/// conjunct equating a column of each side is an outer-join clause, never
/// a class: it gives each of its two columns a class of its own, left
/// operand first (`initialize_mergeclause_eclasses`, RP-1103), which a
/// WHERE constant then joins. An ON conjunct over the nullable side alone
/// is not delayed past the join, so it is an equivalence like any other
/// (`distribute_qual_to_rels`' `below_outer_join`, RP-1548), in its place
/// among the ON's. Empty -- the order unknown -- for any other outer join
/// or ON conjunct that names the preserved side, a USING or NATURAL join,
/// or a FROM item other than a table.
pub fn class_ranks(
    s: &pg_query::protobuf::SelectStmt,
    cat: &Catalog<'_>,
) -> Vec<Vec<(String, String)>> {
    (|| {
        let mut p = Printer::new(cat, 0);
        p.legacy_joins = true;
        let mut rtes = Vec::new();
        p.collect_rtes(&s.from_clause, &mut rtes)?;
        p.scopes.push(rtes);
        // The quals in the order `deconstruct_recurse` distributes them,
        // a LEFT JOIN's ON conjunct with the name its nullable side is
        // visible by.
        type Quals<'n> = Vec<(std::borrow::Cow<'n, Node>, Option<String>)>;
        fn gather<'n>(n: &'n Node, out: &mut Quals<'n>) -> Option<()> {
            match n.node.as_ref()? {
                N::RangeVar(_) => Some(()),
                N::JoinExpr(j) => {
                    let kind = JoinType::try_from(j.jointype).ok()?;
                    if j.is_natural || !j.using_clause.is_empty() {
                        return None;
                    }
                    let mut on = Vec::new();
                    if let Some(q) = j.quals.as_deref() {
                        and_clauses(q, &mut on);
                    }
                    let nullable = match kind {
                        JoinType::JoinInner => None,
                        // Two tables: anything more is a class order not
                        // modelled.
                        JoinType::JoinLeft
                            if matches!(
                                j.larg.as_deref().and_then(|a| a.node.as_ref()),
                                Some(N::RangeVar(_))
                            ) =>
                        {
                            let Some(N::RangeVar(rv)) =
                                j.rarg.as_deref().and_then(|a| a.node.as_ref())
                            else {
                                return None;
                            };
                            Some(
                                rv.alias
                                    .as_ref()
                                    .map(|a| a.aliasname.clone())
                                    .unwrap_or_else(|| rv.relname.clone()),
                            )
                        }
                        _ => return None,
                    };
                    gather(j.larg.as_deref()?, out)?;
                    gather(j.rarg.as_deref()?, out)?;
                    out.extend(on.into_iter().map(|q| (q, nullable.clone())));
                    Some(())
                }
                _ => None,
            }
        }
        let mut quals: Quals<'_> = Vec::new();
        for item in &s.from_clause {
            gather(item, &mut quals)?;
        }
        if let Some(w) = s.where_clause.as_deref() {
            let mut parts = Vec::new();
            and_clauses(w, &mut parts);
            quals.extend(parts.into_iter().map(|q| (q, None)));
        }
        // A member: a column as `(relation, column)`, anything else by
        // its tree (`equal()`).
        #[derive(PartialEq, Clone)]
        enum Member {
            Var(String, String),
            Other(String),
        }
        let member = |n: &Node| -> Option<Member> {
            match n.node.as_ref()? {
                N::ColumnRef(c) => {
                    let (rel, col, _) = p.resolve(&names(&c.fields))?;
                    Some(Member::Var(rel, col))
                }
                N::AConst(_) | N::TypeCast(_) | N::ParamRef(_) => {
                    let mut bare = n.clone();
                    // Positions are not part of the value.
                    let _ = crate::walk_expr(&mut bare, &mut |x| {
                        match x.node.as_mut() {
                            Some(N::AConst(a)) => a.location = 0,
                            Some(N::TypeCast(t)) => {
                                t.location = 0;
                                if let Some(tn) = t.type_name.as_mut() {
                                    tn.location = 0;
                                }
                            }
                            Some(N::ParamRef(r)) => r.location = 0,
                            _ => {}
                        }
                        Ok(())
                    });
                    Some(Member::Other(format!("{:?}", bare.node)))
                }
                _ => None,
            }
        };
        // The relations a qual's columns name, by the name `resolve`
        // gives them; `None` when a column does not resolve.
        let relations = |n: &Node| -> Option<Vec<String>> {
            let mut out: Vec<String> = Vec::new();
            let mut bare = n.clone();
            let mut ok = true;
            let _ = crate::walk_expr(&mut bare, &mut |x| {
                match x.node.as_ref() {
                    Some(N::ColumnRef(c)) => match p.resolve(&names(&c.fields)) {
                        Some((rel, _, _)) if !out.contains(&rel) => out.push(rel),
                        Some(_) => {}
                        None => ok = false,
                    },
                    // The walk does not enter a subquery.
                    Some(N::SubLink(_)) => ok = false,
                    _ => {}
                }
                Ok(())
            });
            ok.then_some(out)
        };
        let mut classes: Vec<Vec<Member>> = Vec::new();
        for (q, nullable) in &quals {
            // A LEFT JOIN's ON conjunct over its nullable side alone is
            // distributed as a WHERE's is; any other is the join's own.
            let outer = match nullable {
                None => false,
                Some(name) => {
                    let side = p.scopes.last().and_then(|scope| {
                        scope
                            .iter()
                            .find(|r| r.kind == RteKind::Relation && r.name == *name)
                            .map(|r| r.refname.clone())
                    })?;
                    let rels = relations(q)?;
                    !(!rels.is_empty() && rels.iter().all(|r| *r == side))
                }
            };
            let outer = &outer;
            let Some(N::AExpr(e)) = q.node.as_ref() else {
                // An outer-join clause other than a column equality.
                if *outer {
                    return None;
                }
                continue;
            };
            // The LEFT JOIN's clause: each column the class it is in, or
            // one of its own at the list's end.
            if *outer {
                if e.kind != AExprKind::AexprOp as i32 || crate::operator_name(e).ok() != Some("=")
                {
                    return None;
                }
                let sides = [e.lexpr.as_deref()?, e.rexpr.as_deref()?].map(member);
                let [Some(l @ Member::Var(lr, _)), Some(r @ Member::Var(rr, _))] = &sides else {
                    return None;
                };
                if lr == rr {
                    return None;
                }
                for m in [l, r] {
                    if !classes.iter().any(|c| c.contains(m)) {
                        classes.push(vec![m.clone()]);
                    }
                }
                continue;
            }
            if e.kind != AExprKind::AexprOp as i32 || crate::operator_name(e).ok() != Some("=") {
                continue;
            }
            let (Some(l), Some(r)) = (e.lexpr.as_deref(), e.rexpr.as_deref()) else {
                continue;
            };
            let (Some(l), Some(r)) = (member(l), member(r)) else {
                continue;
            };
            // `const = const` is folded away, not a class.
            if !matches!(l, Member::Var(..)) && !matches!(r, Member::Var(..)) {
                continue;
            }
            let find =
                |m: &Member, classes: &[Vec<Member>]| classes.iter().position(|c| c.contains(m));
            match (find(&l, &classes), find(&r, &classes)) {
                (Some(a), Some(b)) if a == b => {}
                (Some(a), Some(b)) => {
                    let merged = classes.remove(b);
                    let a = if b < a { a - 1 } else { a };
                    classes[a].extend(merged);
                }
                (Some(a), None) => classes[a].push(r),
                (None, Some(b)) => classes[b].push(l),
                (None, None) => classes.push(vec![l, r]),
            }
        }
        Some(
            classes
                .into_iter()
                .map(|c| {
                    c.into_iter()
                        .filter_map(|m| match m {
                            Member::Var(rel, col) => Some((rel, col)),
                            Member::Other(_) => None,
                        })
                        .collect()
                })
                .collect(),
        )
    })()
    .unwrap_or_default()
}

/// Each scan's own conjuncts among `quals` (one per node of `parts`) in
/// the order a lone scan's are ([`qual_order`], RP-398), back in the
/// positions they held; left as they are when the two lists differ in
/// length.
fn order_scan_quals(
    quals: &mut [JoinQual],
    parts: &[std::borrow::Cow<'_, Node>],
    types: &dyn Fn(&str, &str) -> Option<String>,
) {
    if quals.len() != parts.len() {
        return;
    }
    let mut homes: Vec<String> = Vec::new();
    for q in quals.iter() {
        if let Some(h) = &q.1 {
            if !homes.contains(h) {
                homes.push(h.clone());
            }
        }
    }
    for h in &homes {
        let slots: Vec<usize> = (0..quals.len())
            .filter(|i| quals[*i].1.as_ref() == Some(h))
            .collect();
        let mine: Vec<std::borrow::Cow<'_, Node>> =
            slots.iter().map(|i| parts[*i].clone()).collect();
        let texts: Vec<&str> = slots.iter().map(|i| quals[*i].0.as_str()).collect();
        if let Some(order) = qual_permutation(&mine, &texts, &|c| types(h, c)) {
            let moved: Vec<JoinQual> = order.iter().map(|k| quals[slots[*k]].clone()).collect();
            for (slot, q) in slots.iter().zip(moved) {
                quals[*slot] = q;
            }
        }
    }
}

/// [`order_scan_quals`] over quals gathered from more than one list (an
/// outer join's ON conjuncts pushed to its nullable side, then the
/// WHERE's), each node read back from the scan qual's printed text, which
/// is the planned expression.
pub fn order_merged_scan_quals(quals: &mut [JoinQual]) {
    let nodes: Option<Vec<Node>> = quals
        .iter()
        .map(|q| {
            let tree = pg_query::parse(&format!("select 1 where {}", q.0)).ok()?;
            let stmt = tree.protobuf.stmts.first()?.stmt.as_deref()?;
            match stmt.node.as_ref()? {
                N::SelectStmt(sel) => sel.where_clause.as_deref().cloned(),
                _ => None,
            }
        })
        .collect();
    if let Some(nodes) = nodes {
        let parts: Vec<std::borrow::Cow<'_, Node>> =
            nodes.iter().map(std::borrow::Cow::Borrowed).collect();
        order_scan_quals(quals, &parts, &|_, _| None);
    }
}

/// A comma join of two relations (`FROM e, k`, RP-372): its WHERE's
/// equalities between a column of each, taken out of `quals` (as
/// [`join_where`] listed them, one per conjunct) and returned as the one
/// join's condition, ANDed. PostgreSQL makes an inner join's WHERE and ON
/// quals one list (`deconstruct_jointree`), so the equality is the hash or
/// merge clause an ON's would be. Empty -- `quals` untouched -- for any
/// other FROM, or when a conjunct over both relations is not such an
/// equality.
pub fn comma_join_conds(
    s: &pg_query::protobuf::SelectStmt,
    quals: &mut Vec<JoinQual>,
) -> crate::Result<Vec<String>> {
    let two = s.from_clause.len() == 2
        && s.from_clause
            .iter()
            .all(|n| matches!(n.node.as_ref(), Some(N::RangeVar(_))));
    let Some(w) = s.where_clause.as_deref().filter(|_| two) else {
        return Ok(Vec::new());
    };
    crate::cancel::check()?;
    let mut parts = Vec::new();
    and_clauses(w, &mut parts);
    if parts.len() != quals.len() {
        return Ok(Vec::new());
    }
    let column_equality = |n: &Node| {
        matches!(n.node.as_ref(), Some(N::AExpr(a))
        if a.kind == pg_query::protobuf::AExprKind::AexprOp as i32
            && matches!(a.name.as_slice(), [one]
                if matches!(one.node.as_ref(), Some(N::String(op)) if op.sval == "="))
            && [a.lexpr.as_deref(), a.rexpr.as_deref()].iter().all(|x| {
                matches!(x.and_then(|x| x.node.as_ref()), Some(N::ColumnRef(_)))
            }))
    };
    // The equalities between the two tables are the join clauses; any
    // other conjunct over both stays in `quals`, the join's `Join Filter`
    // (`hash_inner_and_outer` hashes only the equalities, RP-375). One
    // pass classifies every conjunct, so the work stays linear in their
    // number however the client interleaves them (RP-388).
    let spanning: Vec<bool> = parts
        .iter()
        .zip(quals.iter())
        .map(|(part, qual)| qual.1.is_none() && column_equality(part))
        .collect();
    if !spanning.contains(&true) {
        return Ok(Vec::new());
    }
    // `order_qual_clauses`: the conjuncts left on the join, its `Join
    // Filter`, cheapest first (a stable sort by their operators), back in
    // the positions they held.
    let slots: Vec<usize> = (0..parts.len())
        .filter(|i| quals[*i].1.is_none() && !spanning[*i])
        .collect();
    let mut rest: Vec<(usize, JoinQual)> = Vec::with_capacity(slots.len());
    for i in &slots {
        rest.push((qual_operators(&parts[*i])?, std::mem::take(&mut quals[*i])));
    }
    rest.sort_by_key(|(ops, _)| *ops);
    for (slot, (_, qual)) in slots.iter().zip(rest) {
        quals[*slot] = qual;
    }
    let mut texts = Vec::new();
    let mut kept = Vec::with_capacity(quals.len());
    for (qual, span) in std::mem::take(quals).into_iter().zip(spanning) {
        if span {
            texts.push(qual.0);
        } else {
            kept.push(qual);
        }
    }
    *quals = kept;
    Ok(match texts.as_slice() {
        [one] => vec![one.clone()],
        many => vec![format!("({})", many.join(" AND "))],
    })
}

/// A comma join's clauses ([`comma_join_conds`]) as their equivalence
/// classes leave them: each WHERE equality between two string columns
/// under two collations relabelled as an ON's is ([`ec_relabelled`],
/// RP-1502).
pub fn comma_join_relabelled(
    s: &pg_query::protobuf::SelectStmt,
    cat: &Catalog<'_>,
    conds: &mut [String],
) -> Option<()> {
    if conds.is_empty() {
        return Some(());
    }
    let w = s.where_clause.as_deref()?;
    let mut p = Printer::new(cat, 0);
    p.legacy_joins = true;
    p.fold_consts = true;
    p.pretty_indent = false;
    p.push_statement_ctes(s)?;
    let mut rtes = Vec::new();
    p.collect_rtes(&s.from_clause, &mut rtes)?;
    p.scopes.push(rtes);
    let mut parts = Vec::new();
    and_clauses(w, &mut parts);
    for part in &parts {
        let part: &Node = part;
        p.buf.clear();
        p.expr(part)?;
        let text = std::mem::take(&mut p.buf);
        let relabelled = ec_relabelled(&mut p, part, text.clone())?;
        if relabelled != text {
            for c in conds.iter_mut() {
                *c = c.replacen(&text, &relabelled, 1);
            }
        }
    }
    Some(())
}

/// The operators a qual's casts of a column to text add: a cast from a
/// type with no binary coercion to text is a `CoerceViaIO`, the source's
/// output function and text's input function, one operator cost each
/// (`cost_qual_eval_walker`, RP-924). A string column's cast is a
/// RelabelType and free; a cast of a constant is folded.
fn io_casts(p: &Printer<'_>, n: &Node) -> usize {
    let mut count = 0;
    let mut copy = n.clone();
    let _ = crate::walk_expr(&mut copy, &mut |x| {
        let Some(N::TypeCast(t)) = x.node.as_ref() else {
            return Ok(());
        };
        let to_text = t
            .type_name
            .as_ref()
            .and_then(|tn| names(&tn.names).pop())
            .is_some_and(|n| n == "text");
        let Some(N::ColumnRef(c)) = t.arg.as_deref().and_then(|a| a.node.as_ref()) else {
            return Ok(());
        };
        let source = p
            .lookup(&names(&c.fields))
            .and_then(|(si, ri, ci)| Some(p.scopes.get(si)?.get(ri)?.columns.get(ci)?.1.clone()))
            .map(|t| domain_base(&t).unwrap_or(t));
        if to_text
            && source.is_some_and(|ty| {
                !matches!(
                    ty.as_str(),
                    "text" | "varchar" | "character varying" | "bpchar" | "character" | "name"
                )
            })
        {
            count += 2;
        }
        Ok(())
    });
    count
}

/// The operators a clause evaluates (`cost_qual_eval`, each one
/// `cpu_operator_cost`).
fn qual_operators(n: &Node) -> crate::Result<usize> {
    let mut count = 0;
    let mut copy = n.clone();
    crate::walk_expr(&mut copy, &mut |x| {
        // A folded constant subtree costs nothing (RP-1391).
        crate::int_fold::replace_folded(x);
        if let Some(N::AExpr(a)) = x.node.as_ref() {
            if a.kind == pg_query::protobuf::AExprKind::AexprOp as i32
                || a.kind == pg_query::protobuf::AExprKind::AexprDistinct as i32
            {
                count += 1;
            }
        }

        Ok(())
    })?;
    Ok(count)
}

/// A joined SELECT's WHERE conjunct for EXPLAIN: its text, the relation
/// whose scan it filters (`None`: the top join's), and the column an index
/// scan there could take it on (RP-369), and the relations it reads
/// (RP-919: a conjunct over several is the lowest join holding them all),
/// and, for a scan's, its per-row cost in operators (`cost_qual_eval`),
/// which a class's generated equality is sorted against (RP-1300); `None`
/// where that is not modelled.
pub type JoinQual = (
    String,
    Option<String>,
    Option<String>,
    Vec<String>,
    Option<f64>,
);

/// An expression node over one table, printed as `pg_get_expr` does.
pub fn expr_node_def(n: &Node, def: &TableDef) -> Option<String> {
    expr_node_printed(n, def, false)
}

/// The output text of an integer constant cast to `target`, as
/// `eval_const_expressions` folds it (RP-370). `None` for any other shape,
/// which then prints unfolded: a non-integer constant, a target this does
/// not reproduce, or a value out of the target's range (PostgreSQL raises
/// that while planning).
fn folded_numeric_cast(arg: &Node, target: &str) -> Option<String> {
    let Some(N::AConst(c)) = arg.node.as_ref() else {
        return None;
    };
    if target == "float8" {
        let v: f64 = match c.val.as_ref()? {
            Val::Ival(i) => i.ival.into(),
            Val::Fval(f) => f.fval.parse().ok()?,
            _ => return None,
        };
        return Some(float8_text(v));
    }
    let v: i128 = match c.val.as_ref()? {
        Val::Ival(i) => i.ival.into(),
        Val::Fval(f) => f.fval.parse().ok()?,
        _ => return None,
    };
    let fits = match target {
        "int2" => i16::try_from(v).is_ok(),
        "int4" => i32::try_from(v).is_ok(),
        "int8" => i64::try_from(v).is_ok(),
        "numeric" | "text" => true,
        // Printed as the integer while below `FLT_DIG`'s exponent.
        "float4" => v.unsigned_abs() < 1_000_000,
        _ => false,
    };
    fits.then(|| v.to_string())
}

/// An `IN` list of constants of type `elem` as the array constant the
/// planner folds it to, quoted as a SQL literal: `array_out`'s text
/// (`'{1,2,3}'`). `None` for an element that is not a bare literal, or a
/// type whose output is not reproduced here.
fn folded_array_literal(items: &[Node], elem: &str) -> Option<String> {
    Some(array_literal(&folded_array_values(items, elem, -1)?))
}

/// The members of an `ARRAY[...]` of constants coerced to `elem` (with
/// `typmod`, as an explicit cast applies it), in their output form, as
/// `eval_const_expressions` folds them (RP-1312); `None` for NULL. A member
/// cast to `elem` itself is the same constant. `None` for a member that is
/// not a bare literal, a type or modifier whose input and output are not
/// reproduced here, or a value the type would refuse (PostgreSQL raises
/// that while planning).
fn folded_array_values(items: &[Node], elem: &str, typmod: i32) -> Option<Vec<Option<String>>> {
    // A length modifier is reproduced for the string types only: a
    // `numeric(p,s)` rounds, which is not.
    let length = match elem {
        "bpchar" | "varchar" if typmod >= 4 => Some(usize::try_from(typmod - 4).ok()?),
        _ if typmod >= 0 => return None,
        _ => None,
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        // Integer arithmetic over constants is folded first (RP-1391):
        // `a in (2 * 3, 7)` is `'{6,7}'::integer[]`.
        if let Some((v, _)) = crate::int_fold::folded_int_op(item) {
            let fits = match elem {
                "int2" => i16::try_from(v).is_ok(),
                "int4" => i32::try_from(v).is_ok(),
                "int8" | "numeric" => true,
                _ => false,
            };
            if !fits || length.is_some() {
                return None;
            }
            out.push(Some(v.to_string()));
            continue;
        }
        let mut item = item;
        if let Some(N::TypeCast(tc)) = item.node.as_ref() {
            let tn = tc.type_name.as_ref()?;
            let member = base_type(&crate::type_name_of(tn));
            if member != elem || crate::declared_typmod_public(tn) >= 0 {
                // A member cast to another string or integer type is
                // folded to its constant, then coerced to the array's
                // element type: `c in ('x19'::varchar, 'x2'::varchar)` over
                // a `char(5)` is `'{x19,x2}'::bpchar[]`, and `b in
                // ('3'::smallint, 4)` over an integer `'{3,4}'::integer[]`
                // (PostgreSQL 15.20).
                if length.is_some() {
                    return None;
                }
                let folded = folded_cast_member(item, &member)?;
                out.extend(coerce_folded(vec![folded], &member, elem)?);
                continue;
            }
            item = tc.arg.as_deref()?;
        }
        let Some(N::AConst(c)) = item.node.as_ref() else {
            return None;
        };
        if c.isnull {
            out.push(None);
            continue;
        }
        let text = match (elem, c.val.as_ref()?) {
            ("int2", Val::Ival(v)) => i16::try_from(v.ival).ok()?.to_string(),
            ("int4" | "int8" | "numeric", Val::Ival(v)) => v.ival.to_string(),
            ("int8", Val::Fval(f)) => f.fval.parse::<i64>().ok()?.to_string(),
            ("numeric", Val::Fval(f)) => numeric_text(&f.fval)?,
            // A constant `eval_const_expressions` folded, `'3.0'::numeric`
            // (`a in (1.5 * 2, 3.5)`, RP-1937).
            ("numeric", Val::Sval(v)) => numeric_text(v.sval.trim())?,
            ("float8", Val::Ival(v)) => float8_text(v.ival.into()),
            ("float8", Val::Fval(f)) => float8_value(&f.fval)?,
            // A string read by the integer types' input functions, which
            // allow surrounding blanks and a sign.
            ("int2", Val::Sval(v)) => v.sval.trim().parse::<i16>().ok()?.to_string(),
            ("int4", Val::Sval(v)) => v.sval.trim().parse::<i32>().ok()?.to_string(),
            ("int8", Val::Sval(v)) => v.sval.trim().parse::<i64>().ok()?.to_string(),
            // An unsized `bpchar` constant keeps its blanks. An explicit
            // cast to a length truncates to it (`bpchar` / `varchar` with
            // `isExplicit`), and a `char(n)` is blank-padded to it.
            ("text" | "bpchar" | "varchar", Val::Sval(v)) => match length {
                None => v.sval.clone(),
                Some(n) => {
                    let mut s: String = v.sval.chars().take(n).collect();
                    if elem == "bpchar" {
                        let have = s.chars().count();
                        s.extend(std::iter::repeat_n(' ', n - have));
                    }
                    s
                }
            },
            // `namein` keeps at most `NAMEDATALEN - 1` bytes, clipped at a
            // character boundary (`pg_mbcliplen`); `nameout` prints them.
            ("name", Val::Sval(v)) => {
                let mut end = 0;
                for (at, ch) in v.sval.char_indices() {
                    if at + ch.len_utf8() > 63 {
                        break;
                    }
                    end = at + ch.len_utf8();
                }
                v.sval[..end].to_string()
            }
            _ => return None,
        };
        out.push(Some(text));
    }
    Some(out)
}

/// A chain of casts to string or integer types over a non-null string or
/// integer literal, as the constant of type `ty` it folds to
/// (`eval_const_expressions`), each cast's modifier applied: `'3'::int2`
/// is `3`. `None` for any other shape.
fn folded_cast_member(n: &Node, ty: &str) -> Option<Option<String>> {
    const FOLDED: &[&str] = &["bpchar", "varchar", "text", "int2", "int4", "int8"];
    let mut leaf = n;
    while let Some(N::TypeCast(tc)) = leaf.node.as_ref() {
        let tn = tc.type_name.as_ref()?;
        if !FOLDED.contains(&base_type(&crate::type_name_of(tn)).as_str()) {
            return None;
        }
        leaf = tc.arg.as_deref()?;
    }
    let Some(N::AConst(c)) = leaf.node.as_ref() else {
        return None;
    };
    if c.isnull || !FOLDED.contains(&ty) || !matches!(c.val, Some(Val::Sval(_) | Val::Ival(_))) {
        return None;
    }
    match crate::const_value(n, &[]).ok()? {
        bson::Bson::String(s) if matches!(ty, "bpchar" | "varchar" | "text") => Some(Some(s)),
        bson::Bson::Int32(v) if matches!(ty, "int2" | "int4" | "int8") => Some(Some(v.to_string())),
        bson::Bson::Int64(v) if matches!(ty, "int2" | "int4" | "int8") => Some(Some(v.to_string())),
        _ => None,
    }
}

/// Folded array members of type `from` coerced to `to`, an operator's input
/// type, as the coercion's constant folds them: the same text for an
/// integer read as a wider integer or a numeric, a `varchar` relabelled to
/// `text`, and a `bpchar`'s trailing blanks dropped (`rtrim1`). `None` for
/// a coercion not reproduced here.
fn coerce_folded(values: Vec<Option<String>>, from: &str, to: &str) -> Option<Vec<Option<String>>> {
    let convert = |v: &str| -> Option<String> {
        Some(match (from, to) {
            _ if from == to => v.to_string(),
            ("int2" | "int4" | "int8", "numeric" | "int8")
            | ("int2", "int4")
            | ("varchar", "text")
            | ("varchar" | "text", "bpchar") => v.to_string(),
            // `rtrim1`: a `char(n)` read as a string loses its blanks.
            ("bpchar", "text" | "varchar") => v.trim_end_matches(' ').to_string(),
            ("int2" | "int4" | "int8" | "numeric", "float8") => float8_value(v)?,
            _ => return None,
        })
    };
    values
        .into_iter()
        .map(|v| match v {
            None => Some(None),
            Some(v) => convert(&v).map(Some),
        })
        .collect()
}

/// A numeric literal as `numeric_out` prints it: leading zeros dropped,
/// the scale as written (`1.50`), an exponent applied to it (`1.5e1` is
/// `15`, `1e-2` is `0.01`: `numeric_in`'s `dscale - exponent`).
fn numeric_text(lit: &str) -> Option<String> {
    let (neg, rest) = match lit.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, lit),
    };
    let (mantissa, exp) = match rest.split_once(['e', 'E']) {
        Some((m, e)) => (m, e.parse::<i32>().ok()?),
        None => (rest, 0),
    };
    let (int, frac) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    if int.is_empty() && frac.is_empty()
        || !int.chars().chain(frac.chars()).all(|c| c.is_ascii_digit())
        || exp.unsigned_abs() > 1000
    {
        return None;
    }
    // The digits with the decimal point moved by the exponent.
    let digits = format!("{int}{frac}");
    let point = i64::try_from(int.len()).ok()? + i64::from(exp);
    let (int, frac) = if point <= 0 {
        let pad = usize::try_from(-point).ok()?;
        (String::new(), format!("{}{digits}", "0".repeat(pad)))
    } else {
        let point = usize::try_from(point).ok()?;
        if point >= digits.len() {
            (
                format!("{digits}{}", "0".repeat(point - digits.len())),
                String::new(),
            )
        } else {
            (digits[..point].to_string(), digits[point..].to_string())
        }
    };
    let int = int.trim_start_matches('0');
    let int = if int.is_empty() { "0" } else { int };
    let zero = int == "0" && frac.chars().all(|c| c == '0');
    let mut out = String::new();
    if neg && !zero {
        out.push('-');
    }
    out.push_str(int);
    if !frac.is_empty() {
        out.push('.');
        out.push_str(&frac);
    }
    Some(out)
}

/// A number's text as `float8out` prints the double it reads; `None` out
/// of range (PostgreSQL refuses it).
fn float8_value(lit: &str) -> Option<String> {
    let v: f64 = lit.parse().ok()?;
    v.is_finite().then(|| float8_text(v))
}

/// One-dimensional array members as `array_out` prints them, quoted as a
/// SQL literal: `'{1,2,3}'`, a member quoted when it is empty, `NULL`, or
/// holds a blank, a brace, a comma, a quote or a backslash.
/// `array_out`'s text of a multi-dimensional `ARRAY[...]` of constants and
/// its dimensions: each sub-array an `ARRAY[...]` of the same dimensions as
/// the others, the innermost folded as a one-dimensional array's members
/// are. `None` for any other shape.
fn multidim_text(
    a: &pg_query::protobuf::AArrayExpr,
    elem: &str,
    typmod: i32,
) -> Option<(String, Vec<usize>)> {
    if a.elements.is_empty() {
        return None;
    }
    if !multidims(a) {
        let values = folded_array_values(&a.elements, elem, typmod)?;
        return Some((array_text(&values), vec![values.len()]));
    }
    let mut texts = Vec::with_capacity(a.elements.len());
    let mut dims: Option<Vec<usize>> = None;
    for x in &a.elements {
        let Some(N::AArrayExpr(sub)) = x.node.as_ref() else {
            return None;
        };
        let (text, d) = multidim_text(sub, elem, typmod)?;
        match &dims {
            Some(seen) if *seen != d => return None,
            _ => dims = Some(d),
        }
        texts.push(text);
    }
    let mut dims = dims?;
    dims.insert(0, texts.len());
    Some((format!("{{{}}}", texts.join(",")), dims))
}

fn array_literal(values: &[Option<String>]) -> String {
    format!("'{}'", array_text(values).replace('\'', "''"))
}

/// `array_out`'s text of one dimension's members, a member quoted where
/// it is empty, `NULL`, or holds a quote, a backslash, a brace, a comma or
/// white space.
fn array_text(values: &[Option<String>]) -> String {
    let mut out = String::from("{");
    for (i, v) in values.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let Some(s) = v else {
            out.push_str("NULL");
            continue;
        };
        let quote = s.is_empty()
            || s.eq_ignore_ascii_case("NULL")
            || s.chars().any(|ch| {
                matches!(ch, '"' | '\\' | '{' | '}' | ',')
                    || matches!(ch, ' ' | '\t' | '\n' | '\r' | '\x0b' | '\x0c')
            });
        if quote {
            out.push('"');
            for ch in s.chars() {
                if matches!(ch, '"' | '\\') {
                    out.push('\\');
                }
                out.push(ch);
            }
            out.push('"');
        } else {
            out.push_str(s);
        }
    }
    out.push('}');
    out
}

/// An expression over one relation as EXPLAIN prints it, constants
/// folded: a GROUP BY key's `Group Key` (RP-440).
pub fn explain_expr(n: &Node, def: &TableDef) -> Option<String> {
    expr_node_planned(n, def)
}

/// [`explain_expr`] and [`explain_qualified_expr`] of a GROUP BY key: a
/// COLLATE's RelabelType shows, as `show_grouping_keys` deparses with
/// `showimplicit` (`(b)::text`, RP-1971).
pub fn explain_group_key(n: &Node, def: &TableDef) -> Option<(String, String)> {
    let Some(N::CollateClause(c)) = n.node.as_ref() else {
        return explain_expr(n, def).zip(explain_qualified_expr(n, def));
    };
    let one = |unqualified: bool| {
        let none_lookup = |_: &str| None;
        let none_views = |_: &str| None;
        let cat = Catalog {
            lookup: &none_lookup,
            view_sql: &none_views,
            functions: &crate::ruleutils::installed_functions,
        };
        let mut p = Printer::new(&cat, 0);
        p.unqualified = unqualified;
        p.fold_consts = true;
        p.pretty_indent = false;
        p.scopes.push(vec![def_rte(def)]);
        p.planned_collate(c, "", Parent::Direct, true)?;
        Some(p.buf)
    };
    one(true).zip(one(false))
}

/// [`explain_expr`] and [`explain_qualified_expr`] of a grouping key over
/// joined rows, whose USING joins' merged columns print as `merged` gives
/// them (`joins::merged_column_texts`, RP-1338).
pub fn explain_joined_expr(
    n: &Node,
    def: &TableDef,
    merged: &[(String, String)],
) -> Option<(String, String)> {
    let one = |unqualified: bool| {
        let none_lookup = |_: &str| None;
        let none_views = |_: &str| None;
        let cat = Catalog {
            lookup: &none_lookup,
            view_sql: &none_views,
            functions: &crate::ruleutils::installed_functions,
        };
        let mut p = Printer::new(&cat, 0);
        p.unqualified = unqualified;
        p.fold_consts = true;
        p.pretty_indent = false;
        p.merged = merged.to_vec();
        p.scopes.push(vec![def_rte(def)]);
        p.expr(n)?;
        Some(p.buf)
    };
    one(true).zip(one(false))
}

/// An expression over one relation as EXPLAIN prints it once the plan's
/// range table holds more than one relation: its columns qualified by
/// `def.name`, constants folded (a semi join's hash clause, RP-411).
pub fn explain_qualified_expr(n: &Node, def: &TableDef) -> Option<String> {
    expr_node_printed_with(n, def, true, false)
}

/// [`expr_node_def`] as EXPLAIN prints the planned expression, its
/// constants folded.
pub(crate) fn expr_node_planned(n: &Node, def: &TableDef) -> Option<String> {
    expr_node_printed(n, def, true)
}

/// A WHERE over one FROM-subquery as EXPLAIN prints its Subquery Scan's
/// `Filter` (RP-328): each AND conjunct, its columns qualified by the
/// subquery's alias (`def.name`), as ruleutils does once the plan's range
/// table holds more than one relation.
pub fn explain_subquery_conjuncts(where_clause: &Node, def: &TableDef) -> Option<Vec<String>> {
    let mut parts = Vec::new();
    and_clauses(where_clause, &mut parts);
    let printed = parts
        .iter()
        .map(|p| Some((expr_node_printed_with(p, def, true, false)?, None)))
        .collect::<Option<Vec<_>>>()?;
    // In the planner's order, as a scan's (RP-348).
    Some(
        qual_order(&parts, printed, &def_types(def))
            .into_iter()
            .map(|(text, _)| text)
            .collect(),
    )
}

fn expr_node_printed(n: &Node, def: &TableDef, fold_consts: bool) -> Option<String> {
    expr_node_printed_with(n, def, fold_consts, true)
}

fn expr_node_printed_with(
    n: &Node,
    def: &TableDef,
    fold_consts: bool,
    unqualified: bool,
) -> Option<String> {
    let none_lookup = |_: &str| None;
    let none_views = |_: &str| None;
    let cat = Catalog {
        lookup: &none_lookup,
        view_sql: &none_views,
        functions: &crate::ruleutils::installed_functions,
    };
    let mut p = Printer::new(&cat, 0);
    p.unqualified = unqualified;
    p.fold_consts = fold_consts;
    // A planner's expression prints as EXPLAIN's `deparse_expression`.
    p.pretty_indent = !fold_consts;
    p.scopes.push(vec![def_rte(def)]);
    p.expr(n)?;
    Some(p.buf)
}

/// The analysed type of `n`, an expression over constants only (no
/// relation in scope): the type of the Const `eval_const_expressions`
/// folds it to.
pub(crate) fn constant_expr_type(n: &Node) -> Option<String> {
    let none_lookup = |_: &str| None;
    let none_views = |_: &str| None;
    let cat = Catalog {
        lookup: &none_lookup,
        view_sql: &none_views,
        functions: &crate::ruleutils::installed_functions,
    };
    let mut p = Printer::new(&cat, 0);
    p.typ(n)
}

/// The one range table entry of a relation `def` describes.
/// Each of `def`'s columns' declared collation, unquoted.
fn def_collations(def: &TableDef) -> Vec<Option<String>> {
    def.columns
        .iter()
        .map(|c| crate::collation::column_collation(c).map(|n| n.trim_matches('"').to_string()))
        .collect()
}

fn def_rte(def: &TableDef) -> Rte {
    Rte {
        refname: def.name.clone(),
        name: def.name.clone(),
        columns: def
            .columns
            .iter()
            .map(|c| (c.name.clone(), base_type(&c.pg_type)))
            .collect(),
        qualified_only: false,
        collations: def_collations(def),
        ..Default::default()
    }
}

/// A single-relation SELECT's ORDER BY as its Sort's `Sort Key` prints
/// it (`show_sort_group_keys`, RP-840): a column bare, any other key the
/// planned expression its Var resolves to, parenthesised as `get_variable`
/// does for a non-Var subplan output, its window calls `OVER (?)`. An
/// ordinal key is its target's expression, and so is a bare name a
/// target's output name matches (`findTargetlistEntrySQL92`: in ORDER BY
/// the output name wins over the table's column), so `select a as x ...
/// order by x` is `Sort Key: a` and `select a+1 as a ... order by a` is
/// `((a + 1))`. A key is the expression, never the output name a target
/// gives it: `select a+1 ... order by a` is `Sort Key: a` (RP-1066).
/// `None` when the select list is bare, unaliased columns and every key a
/// plain column stored under its own name (the plan's own text is then
/// right), or for a key the printer does not know.
pub fn explain_sort_keys(
    s: &pg_query::protobuf::SelectStmt,
    def: &TableDef,
) -> Option<Vec<String>> {
    let none_lookup = |_: &str| None;
    let none_views = |_: &str| None;
    let cat = Catalog {
        lookup: &none_lookup,
        view_sql: &none_views,
        functions: &crate::ruleutils::installed_functions,
    };
    let targets: Vec<&Node> = s
        .target_list
        .iter()
        .filter_map(|t| match t.node.as_ref() {
            Some(N::ResTarget(rt)) => rt.val.as_deref(),
            _ => None,
        })
        .collect();
    // Each target's output name (`resname`): its alias, else the name
    // `FigureColname` gives it. A `*` names no target a key can match.
    let resnames: Vec<Option<String>> = s
        .target_list
        .iter()
        .filter_map(|t| match t.node.as_ref() {
            Some(N::ResTarget(rt)) => {
                let val = rt.val.as_deref()?;
                let star = matches!(val.node.as_ref(), Some(N::ColumnRef(c))
                    if c.fields.iter().any(|f| matches!(f.node, Some(N::AStar(_)))));
                Some(if !rt.name.is_empty() {
                    Some(rt.name.clone())
                } else if star {
                    None
                } else {
                    Some(figure_colname(val))
                })
            }
            _ => None,
        })
        .collect();
    // Any select-list entry but a bare, unaliased column (or `*`) names its
    // output other than the column a plain key reads, which the plan's own
    // text would print.
    let mut computed = targets.iter().zip(&resnames).any(|(t, name)| match name {
        None => false,
        Some(name) => match t.node.as_ref() {
            Some(N::ColumnRef(c)) => names(&c.fields).pop().as_deref() != Some(name.as_str()),
            _ => true,
        },
    });
    // A key qualified by the FROM's alias resolves against it (RP-1035).
    let refname = match s.from_clause.as_slice() {
        [item] => match item.node.as_ref() {
            Some(N::RangeVar(rv)) => rv.alias.as_ref().map(|a| a.aliasname.clone()),
            _ => None,
        },
        _ => None,
    }
    .unwrap_or_else(|| def.name.clone());
    let printer = || {
        let mut p = Printer::new(&cat, 0);
        p.unqualified = true;
        p.fold_consts = true;
        p.pretty_indent = false;
        p.explain_windows = true;
        p.scopes.push(vec![Rte {
            collations: def_collations(def),
            refname: refname.clone(),
            name: refname.clone(),
            columns: def
                .columns
                .iter()
                .map(|c| (c.name.clone(), base_type(&c.pg_type)))
                .collect(),
            qualified_only: false,
            ..Default::default()
        }]);
        p
    };
    // A bare column of the select list (or a `*`), which a relabelled key
    // over it is matched to (`tlist_member_ignore_relabel`).
    let listed = |name: &str| lists_column(s, name);
    // A key's text: a column bare, anything else its parenthesised
    // expression, which no plain-column plan text prints (`computed`),
    // then its collation where it is not the type's (`show_sortorder_options`,
    // RP-1971).
    let key_text = |key: &Node, computed: &mut bool| -> Option<String> {
        let mut p = printer();
        let collation = p
            .expr_collation(key)
            .unwrap_or_else(|| "default".to_string());
        let suffix = if collation == "default" {
            String::new()
        } else {
            *computed = true;
            format!(" COLLATE {}", crate::scalar::quote_identifier(&collation))
        };
        if let Some((inner, relabel)) = sort_relabel_parts(&mut p, key) {
            *computed = true;
            let var = match inner.node.as_ref() {
                Some(N::ColumnRef(c)) => {
                    let name = c.fields.last().and_then(sval)?;
                    def.columns
                        .iter()
                        .any(|col| col.name == name)
                        .then_some(name)
                }
                _ => None,
            };
            let mut arg = printer();
            arg.expr(inner)?;
            let listed = var.is_some_and(|name| relabel.is_none() || listed(name));
            return Some(format!(
                "{}{suffix}",
                relabelled_key_text(var.map(q).as_deref(), listed, &arg.buf, &relabel)
            ));
        }
        let text = match key.node.as_ref() {
            Some(N::ColumnRef(c)) => {
                let name = c.fields.last().and_then(sval)?;
                // An output alias, or a column this does not resolve.
                let col = def.columns.iter().find(|col| col.name == name)?;
                // A column stored under another field (a primary key's
                // `_id`) the plan's own text would print by that field.
                *computed |= col.field() != col.name;
                q(name)
            }
            _ => {
                *computed = true;
                p.expr(key)?;
                format!("({})", p.buf)
            }
        };
        Some(format!("{text}{suffix}"))
    };
    let mut out = Vec::new();
    // The expression each key resolved to, for the keys a DISTINCT adds.
    let mut used: Vec<&Node> = Vec::new();
    for item in &s.sort_clause {
        let Some(N::SortBy(sb)) = item.node.as_ref() else {
            return None;
        };
        let mut key = sb.node.as_deref()?;
        let ordinal = matches!(key.node.as_ref(), Some(N::AConst(_)));
        match key.node.as_ref() {
            Some(N::AConst(c)) => {
                let Some(Val::Ival(v)) = c.val.as_ref() else {
                    return None;
                };
                key = targets.get(usize::try_from(v.ival).ok()?.checked_sub(1)?)?;
            }
            Some(N::ColumnRef(c)) if c.fields.len() == 1 => {
                let name = c.fields.first().and_then(sval)?;
                if let Some(i) = resnames.iter().position(|n| n.as_deref() == Some(name)) {
                    key = targets[i];
                }
            }
            _ => {}
        }
        // A key an earlier one already sorts by -- the same column, the
        // same target, or an equal expression (`findTargetlistEntrySQL99`)
        // -- is a redundant pathkey (`pathkey_is_redundant`): the Sort
        // leaves it out (RP-1163).
        if used.iter().any(|u| {
            std::ptr::eq(*u, key)
                || same_column(u, key)
                || (!matches!(key.node.as_ref(), Some(N::ColumnRef(_)))
                    && crate::same_expression(u, key))
        }) {
            continue;
        }
        // A pseudoconstant key's pathkey is redundant too (RP-1747).
        if drops_constant_key(s, ordinal) && crate::correlated::pseudoconstant(key) {
            continue;
        }
        used.push(key);
        let text = key_text(key, &mut computed)?;
        out.push(format!("{text}{}", sort_key_suffix(sb)));
    }
    // A plain DISTINCT sorts on every select-list entry the ORDER BY does
    // not hold, after it and ascending (`transformDistinctClause`); one
    // equal to a key already there adds nothing (RP-1126). Over a `*` the
    // plan's own text, which carries those keys too, is left to print.
    if s.distinct_clause.len() == 1 && s.distinct_clause[0].node.is_none() {
        if resnames.iter().any(Option::is_none) {
            return None;
        }
        let same = |a: &Node, b: &Node| match (a.node.as_ref(), b.node.as_ref()) {
            (Some(N::ColumnRef(x)), Some(N::ColumnRef(y))) => {
                x.fields.last().and_then(sval) == y.fields.last().and_then(sval)
            }
            _ => crate::same_expression(a, b),
        };
        for t in &targets {
            if used.iter().any(|u| same(u, t)) {
                continue;
            }
            used.push(t);
            out.push(key_text(t, &mut computed)?);
        }
    }
    computed.then_some(out)
}

/// Whether the select list holds the bare column `name` (or a `*`), which
/// a relabelled sort key over it is matched to (`tlist_member_ignore_relabel`).
fn lists_column(s: &pg_query::protobuf::SelectStmt, name: &str) -> bool {
    s.target_list.iter().any(|t| match t.node.as_ref() {
        Some(N::ResTarget(rt)) => match rt.val.as_deref().and_then(|v| v.node.as_ref()) {
            Some(N::ColumnRef(c)) => match c.fields.last().and_then(|f| f.node.as_ref()) {
                Some(N::AStar(_)) => true,
                Some(N::String(s)) => s.sval == name,
                _ => false,
            },
            _ => false,
        },
        _ => false,
    })
}

/// A sort key PostgreSQL keeps as a resjunk entry of the scan beneath its
/// Sort, after `eval_const_expressions`: a COLLATE (dropped where it is
/// its argument's own collation, else a RelabelType, `COERCE_IMPLICIT_CAST`)
/// or a column's binary-coercible cast (a RelabelType written as a cast).
/// Its argument, and `(explicit, type)` where a RelabelType stays. `None`
/// for any other key (RP-1971).
fn sort_relabel_parts<'a>(
    p: &mut Printer<'_>,
    key: &'a Node,
) -> Option<(&'a Node, Option<(bool, String)>)> {
    match key.node.as_ref()? {
        N::CollateClause(c) => {
            let arg = c.arg.as_deref()?;
            if folded_constant(arg) {
                return None;
            }
            let name = crate::collation::clause_name(c);
            if p.expr_collation(arg).as_deref() == Some(name.as_str()) {
                Some((arg, None))
            } else {
                let ty = p.typ(arg)?;
                Some((arg, Some((false, display_type(&ty)))))
            }
        }
        N::TypeCast(tc) => {
            let arg = tc.arg.as_deref()?;
            let typmod = crate::declared_typmod_public(tc.type_name.as_ref()?);
            let target = base_type(&crate::type_name_of(tc.type_name.as_ref()?));
            let own = p.typ(arg)?;
            (typmod < 0
                && matches!(arg.node.as_ref(), Some(N::ColumnRef(_)))
                && own != target
                && binary_coercible(&own, &target))
            .then(|| (arg, Some((true, display_type(&target)))))
        }
        _ => None,
    }
}

/// A [`sort_relabel_parts`] key's text, without its collation or
/// direction: a column (`var`) the select list holds, or one with no
/// RelabelType left, bare; a RelabelType over `arg` as `get_variable`
/// prints a reference to it, `((arg)::type)`; any other expression
/// parenthesised.
fn relabelled_key_text(
    var: Option<&str>,
    listed: bool,
    arg: &str,
    relabel: &Option<(bool, String)>,
) -> String {
    match (var, relabel) {
        (Some(name), _) if listed => name.to_string(),
        (_, Some((_, ty))) => format!("(({arg})::{ty})"),
        (Some(name), None) => name.to_string(),
        (None, None) => format!("({arg})"),
    }
}

/// A Sort key's direction and NULLS placement as EXPLAIN prints them.
fn sort_key_suffix(sb: &pg_query::protobuf::SortBy) -> &'static str {
    let desc = sb.sortby_dir == pg_query::protobuf::SortByDir::SortbyDesc as i32;
    let nulls = sb.sortby_nulls;
    let first = pg_query::protobuf::SortByNulls::SortbyNullsFirst as i32;
    let last = pg_query::protobuf::SortByNulls::SortbyNullsLast as i32;
    match (desc, nulls) {
        (false, n) if n == first => " NULLS FIRST",
        (false, _) => "",
        (true, n) if n == last => " DESC NULLS LAST",
        (true, _) => " DESC",
    }
}

/// A join's ORDER BY Sort keys as EXPLAIN prints them (RP-919): over more
/// than one relation each Var is qualified by its relation's name. A key
/// naming an output column, or by its position, is that column's
/// expression (`findTargetlistEntrySQL92`). `None` for a shape the printer
/// does not know.
pub fn explain_join_sort_keys(
    s: &pg_query::protobuf::SelectStmt,
    cat: &Catalog<'_>,
) -> Option<Vec<String>> {
    if s.sort_clause.is_empty() {
        return None;
    }
    let mut p = Printer::new(cat, 0);
    p.fold_consts = true;
    p.pretty_indent = false;
    // A key may read a `CTE Scan` (RP-1331).
    p.push_statement_ctes(s)?;
    let mut rtes = Vec::new();
    p.collect_rtes(&s.from_clause, &mut rtes)?;
    p.scopes.push(rtes);
    let targets: Vec<(&str, &Node)> = s
        .target_list
        .iter()
        .filter_map(|t| match t.node.as_ref() {
            Some(N::ResTarget(rt)) => Some((rt.name.as_str(), rt.val.as_deref()?)),
            _ => None,
        })
        .collect();
    let mut out = Vec::new();
    let mut seen: Vec<(&Node, String)> = Vec::new();
    for item in &s.sort_clause {
        let Some(N::SortBy(sb)) = item.node.as_ref() else {
            return None;
        };
        let mut key = sb.node.as_deref()?;
        let ordinal = matches!(key.node.as_ref(), Some(N::AConst(_)));
        match key.node.as_ref() {
            Some(N::AConst(c)) => {
                let Some(Val::Ival(v)) = c.val.as_ref() else {
                    return None;
                };
                key = targets
                    .get(usize::try_from(v.ival).ok()?.checked_sub(1)?)?
                    .1;
            }
            Some(N::ColumnRef(c)) if c.fields.len() == 1 => {
                let name = c.fields.first().and_then(sval)?;
                if let Some((_, t)) = targets.iter().find(|(n, _)| *n == name) {
                    key = t;
                }
            }
            _ => {}
        }
        p.buf.clear();
        p.expr(key)?;
        let text = match key.node.as_ref() {
            Some(N::ColumnRef(_)) => p.buf.clone(),
            _ => format!("({})", p.buf),
        };
        // A key an earlier one already sorts by -- the same qualified
        // column, the same target, or an equal expression -- is a redundant pathkey
        // (`pathkey_is_redundant`): the Sort leaves it out (RP-1163).
        let column = matches!(key.node.as_ref(), Some(N::ColumnRef(_)));
        if seen.iter().any(|(k, t): &(&Node, String)| {
            std::ptr::eq(*k, key)
                || (column && *t == text)
                || (!column && crate::same_expression(k, key))
        }) {
            continue;
        }
        // A pseudoconstant key's pathkey is redundant too (RP-1747).
        if drops_constant_key(s, ordinal) && crate::correlated::pseudoconstant(key) {
            continue;
        }
        seen.push((key, text.clone()));
        // The key's collation where it is not its type's
        // (`show_sortorder_options`, RP-1820).
        let collation = match p.expr_collation(key) {
            Some(c) if c != "default" => format!(" COLLATE {}", q(&c)),
            _ => String::new(),
        };
        out.push(format!("{text}{collation}{}", sort_key_suffix(sb)));
    }
    Some(out)
}

/// Whether a SELECT's ORDER BY leaves out a key that is a pseudoconstant
/// (`make_pathkeys_for_sortclauses`, RP-1747), as its planned ORDER BY
/// does, WITH TIES included (RP-2071): not under a DISTINCT, which sorts by
/// its own. Over a `*` a key's ordinal does not name its target here
/// (`ordinal`), so that key stays.
fn drops_constant_key(s: &pg_query::protobuf::SelectStmt, ordinal: bool) -> bool {
    s.distinct_clause.is_empty()
        && !(ordinal
            && s.target_list.iter().any(|t| {
                matches!(t.node.as_ref(), Some(N::ResTarget(rt))
                    if matches!(rt.val.as_deref().and_then(|v| v.node.as_ref()),
                        Some(N::ColumnRef(c))
                            if c.fields.iter().any(|f| matches!(f.node, Some(N::AStar(_))))))
            }))
}

/// Whether two ORDER BY keys are bare references to the same column of a
/// single relation, by its name.
fn same_column(a: &Node, b: &Node) -> bool {
    match (a.node.as_ref(), b.node.as_ref()) {
        (Some(N::ColumnRef(x)), Some(N::ColumnRef(y))) => {
            x.fields.last().and_then(sval).is_some()
                && x.fields.last().and_then(sval) == y.fields.last().and_then(sval)
        }
        _ => false,
    }
}

/// A FROM-less statement's unfolded WHERE as EXPLAIN prints it as the
/// `Result`'s `One-Time Filter` (RP-342): no relation in scope, constants
/// folded. `None` for a shape the printer does not know.
pub fn explain_one_time_qual(n: &Node) -> Option<String> {
    let none_lookup = |_: &str| None;
    let none_views = |_: &str| None;
    let cat = Catalog {
        lookup: &none_lookup,
        view_sql: &none_views,
        functions: &crate::ruleutils::installed_functions,
    };
    let mut p = Printer::new(&cat, 0);
    p.unqualified = true;
    p.fold_consts = true;
    p.pretty_indent = false;
    p.scopes.push(Vec::new());
    p.expr(n)?;
    Some(p.buf)
}

/// The target list of a FROM-less SELECT's `Result` as `EXPLAIN VERBOSE`
/// prints it (`show_plan_tlist`, RP-1744): each entry folded by
/// `eval_const_expressions` and deparsed with no relation to prefix, its
/// alias left out. `None` for a target the printer does not know.
pub fn explain_result_tlist(target_list: &[Node]) -> Option<Vec<String>> {
    target_list
        .iter()
        .map(|t| match t.node.as_ref() {
            Some(N::ResTarget(rt)) => explain_one_time_qual(rt.val.as_deref()?),
            _ => None,
        })
        .collect()
}

/// `pg_get_expr(expr, relid)`: an expression over one table's columns, as
/// ruleutils prints a stored default, generated column, CHECK or policy
/// (columns unqualified). `None` for a shape this does not reproduce.
pub fn expr_def(sql: &str, def: &TableDef) -> Option<String> {
    let node = parse_select(&format!("SELECT {sql}"))?;
    let Some(N::SelectStmt(s)) = node.node.as_ref() else {
        return None;
    };
    let [target] = s.target_list.as_slice() else {
        return None;
    };
    let Some(N::ResTarget(rt)) = target.node.as_ref() else {
        return None;
    };
    // The expression's one relation is the table: a whole-row reference
    // stored under the name it had before a rename is still its row.
    let mut val = rt.val.as_deref()?.clone();
    let bare = crate::schemas::split_key(&def.name).1;
    crate::walk_expr(&mut val, &mut |n| {
        if let Some(N::ColumnRef(c)) = n.node.as_mut() {
            if let [rel, star] = c.fields.as_mut_slice() {
                if matches!(star.node.as_ref(), Some(N::AStar(_))) {
                    if let Some(N::String(s)) = rel.node.as_mut() {
                        s.sval.clone_from(&def.name);
                    }
                }
            }
        }
        Ok(())
    })
    .ok()?;
    let none_lookup = |_: &str| None;
    let none_views = |_: &str| None;
    let cat = Catalog {
        lookup: &none_lookup,
        view_sql: &none_views,
        functions: &crate::ruleutils::installed_functions,
    };
    let mut p = Printer::new(&cat, 0);
    p.unqualified = true;
    p.scopes.push(vec![Rte {
        collations: def_collations(def),
        refname: bare,
        name: def.name.clone(),
        columns: def
            .columns
            .iter()
            .map(|c| (c.name.clone(), base_type(&c.pg_type)))
            .collect(),
        qualified_only: false,
        ..Default::default()
    }]);
    p.expr(&val)?;
    Some(p.buf)
}

/// A statistics object's expression as `pg_get_statisticsobjdef_expressions`
/// prints it: as `pg_get_expr` does, an operator expression in its own
/// parentheses (`(a + (b * (c)::integer))`), a call bare (`lower(c)`).
/// PostgreSQL 15.19 measured.
pub fn statistics_expr_def(sql: &str, def: &TableDef) -> Option<String> {
    expr_def(sql, def)
}

/// The type of an expression over one table's columns.
pub fn expr_type(n: &Node, def: &TableDef) -> Option<String> {
    let none_lookup = |_: &str| None;
    let none_views = |_: &str| None;
    let cat = Catalog {
        lookup: &none_lookup,
        view_sql: &none_views,
        functions: &crate::ruleutils::installed_functions,
    };
    let mut p = Printer::new(&cat, 0);
    p.scopes.push(vec![def_rte(def)]);
    p.typ(n)
}

/// [`expr_type`] of an expression that is stored as its SQL.
pub fn expr_sql_type(sql: &str, def: &TableDef) -> Option<String> {
    expr_type(&one_expr(sql)?, def)
}

/// The expression that is all of `SELECT <sql>`.
pub(crate) fn one_expr(sql: &str) -> Option<Node> {
    selected_expr(&format!("SELECT {sql}"))
}

/// The one expression the statement `sql` selects.
pub(crate) fn selected_expr(sql: &str) -> Option<Node> {
    let node = parse_select(sql)?;
    let Some(N::SelectStmt(s)) = node.node else {
        return None;
    };
    let [target] = <[Node; 1]>::try_from(s.target_list).ok()?;
    match target.node {
        Some(N::ResTarget(rt)) => rt.val.map(|v| *v),
        _ => None,
    }
}

/// The same expression as `pg_get_statisticsobjdef` and its `_columns`
/// print it (`pg_get_statisticsobj_worker`): pretty, and in parentheses
/// unless it looks like a function call (`(a + b * c::integer)`,
/// `lower(c)`).
pub fn statistics_expr_def_pretty(sql: &str, def: &TableDef) -> Option<String> {
    let printed = expr_def_pretty(sql, def)?;
    Some(if looks_like_function(&one_expr(sql)?) {
        printed
    } else {
        format!("({printed})")
    })
}

/// [`expr_def`], pretty: with no parentheses that precedence makes needless.
pub fn expr_def_pretty(sql: &str, def: &TableDef) -> Option<String> {
    let none_lookup = |_: &str| None;
    let none_views = |_: &str| None;
    let cat = Catalog {
        lookup: &none_lookup,
        view_sql: &none_views,
        functions: &crate::ruleutils::installed_functions,
    };
    let mut p = Printer::new(&cat, 0);
    p.unqualified = true;
    p.pretty = true;
    p.scopes.push(vec![def_rte(def)]);
    p.expr(&one_expr(sql)?)?;
    Some(p.buf)
}

/// An index key column as `pg_get_indexdef_columns(index, true)` prints it,
/// the form `BuildIndexValueDescription` puts in a 23505's DETAIL: a plain
/// column by its name, an expression pretty and in parentheses unless it
/// looks like a function call (`(a::bpchar)`, `lower(b)`). `key` is the
/// stored `pg_get_indexdef` text of the key. PostgreSQL 15.20 measured.
pub fn index_key_pretty(key: &str, def: &TableDef) -> Option<String> {
    let node = parse_select(&format!("SELECT {key}"))?;
    let Some(N::SelectStmt(s)) = node.node.as_ref() else {
        return None;
    };
    let [target] = s.target_list.as_slice() else {
        return None;
    };
    let Some(N::ResTarget(rt)) = target.node.as_ref() else {
        return None;
    };
    let expr = rt.val.as_deref()?;
    if matches!(expr.node.as_ref(), Some(N::ColumnRef(_))) && !key.starts_with('(') {
        return Some(key.to_string());
    }
    statistics_expr_def_pretty(key, def)
}

/// ruleutils' `looks_like_function`: an expression that prints as a call
/// (a function, or one of `func_expr_common_subexpr`'s COALESCE, NULLIF,
/// GREATEST / LEAST, CURRENT_DATE-style keywords and XML forms), which a
/// key list then shows without parentheses of its own.
fn looks_like_function(n: &Node) -> bool {
    match n.node.as_ref() {
        Some(
            N::FuncCall(_)
            | N::CoalesceExpr(_)
            | N::MinMaxExpr(_)
            | N::SqlvalueFunction(_)
            | N::XmlExpr(_),
        ) => true,
        Some(N::AExpr(e)) => AExprKind::try_from(e.kind) == Ok(AExprKind::AexprNullif),
        _ => false,
    }
}

/// A partition key expression as `pg_get_partkeydef` prints it
/// (`pg_get_partkeydef_worker`): as `pg_get_expr` does, and in parentheses
/// of its own unless it looks like a function call -- `((x + 1))`,
/// `((x)::text)`, but `abs(x)`. PostgreSQL 15.19 measured. `None` for a
/// shape [`expr_def`] does not reproduce.
pub fn partkey_expr_def(sql: &str, def: &TableDef) -> Option<String> {
    let node = parse_select(&format!("SELECT {sql}"))?;
    let Some(N::SelectStmt(s)) = node.node.as_ref() else {
        return None;
    };
    let [target] = s.target_list.as_slice() else {
        return None;
    };
    let Some(N::ResTarget(rt)) = target.node.as_ref() else {
        return None;
    };
    let printed = expr_def(sql, def)?;
    Some(if looks_like_function(rt.val.as_deref()?) {
        printed
    } else {
        format!("({printed})")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use secantus_pgcatalog::Column;

    /// `select_common_type` over two string types, left to right, as
    /// PostgreSQL 15.19 resolves `select 'a'::A union all select 'b'::B`
    /// (RP-1045).
    #[test]
    fn string_types_meet_as_select_common_type_does() {
        for (a, b, want) in [
            ("varchar", "text", "varchar"),
            ("text", "varchar", "text"),
            ("varchar", "name", "name"),
            ("name", "varchar", "name"),
            ("bpchar", "name", "name"),
            ("name", "text", "name"),
            ("text", "name", "text"),
            ("bpchar", "varchar", "bpchar"),
            ("varchar", "bpchar", "varchar"),
            ("name", "bpchar", "name"),
        ] {
            assert_eq!(meet_types(a, b).as_deref(), Some(want), "{a} meets {b}");
        }
    }

    /// An index key as a 23505's DETAIL prints it, the pretty
    /// `pg_get_indexdef_columns` form, measured on PostgreSQL 15.20
    /// (RP-1560): a cast without its column's parentheses.
    #[test]
    fn an_index_key_prints_pretty() {
        let def = TableDef::new(
            "t",
            vec![
                Column::new("a", "text", true),
                Column::new("b", "int4", true),
            ],
        );
        for (key, want) in [
            ("a", "a"),
            ("(((a)::bpchar))", "(a::bpchar)"),
            ("lower(a)", "lower(a)"),
            ("((b + 1))", "(b + 1)"),
        ] {
            assert_eq!(index_key_pretty(key, &def).as_deref(), Some(want), "{key}");
        }
    }

    /// `generate_series` with a `smallint` bound picks the integer
    /// overload, and ruleutils shows the coercion, the FROM item marked
    /// LATERAL as it names an earlier one (PostgreSQL 15.20, RP-1711).
    #[test]
    fn a_series_to_a_smallint_column_shows_its_coercion() {
        let lookup = |n: &str| {
            (n == "pg_class").then(|| {
                TableDef::new(
                    "pg_class",
                    vec![
                        Column::new("relname", "name", true),
                        Column::new("relnatts", "int2", true),
                    ],
                )
            })
        };
        let none_views = |_: &str| None;
        let cat = Catalog {
            lookup: &lookup,
            view_sql: &none_views,
            functions: &installed_functions,
        };
        let got = viewdef(
            "select c.relname, g.n from pg_class c, generate_series(1, c.relnatts) g(n)",
            None,
            &cat,
        );
        assert_eq!(
            got.as_deref(),
            Some(
                " SELECT c.relname,\n    g.n\n   FROM pg_class c,\n    \
                 LATERAL generate_series(1, (c.relnatts)::integer) g(n);"
            )
        );
    }

    /// A partition key expression as `pg_get_partkeydef` prints it inside
    /// its key list, each measured on PostgreSQL 15.19 (RP-1052): an
    /// operator, cast or test in a second pair of parentheses, a call or
    /// one of the call-like forms bare.
    #[test]
    fn a_partition_key_expression_prints_as_partkeydef_does() {
        let def = TableDef::new("p", vec![Column::new("x", "int4", true)]);
        for (key, want) in [
            ("(x + 1)", "((x + 1))"),
            ("(x::text)", "((x)::text)"),
            ("(-x)", "((- x))"),
            ("(x IS NULL)", "((x IS NULL))"),
            ("abs(x)", "abs(x)"),
            ("(coalesce(x, 0))", "COALESCE(x, 0)"),
            ("(nullif(x, 0))", "NULLIF(x, 0)"),
            ("(greatest(x, 1))", "GREATEST(x, 1)"),
        ] {
            assert_eq!(partkey_expr_def(key, &def).as_deref(), Some(want), "{key}");
        }
    }

    /// PostgreSQL 15.19: `explain select a from k x order by x.a*2` prints
    /// `Sort Key: ((a * 2))`, the key resolved through the alias (RP-1035).
    #[test]
    fn a_sort_key_through_an_alias_is_deparsed() {
        let def = TableDef::new(
            "k",
            vec![
                Column::new("a", "int4", false),
                Column::new("b", "text", false),
            ],
        );
        let Some(N::SelectStmt(s)) =
            parse_select("select a from k x order by x.a*2").and_then(|n| n.node)
        else {
            panic!("not a select");
        };
        assert_eq!(
            explain_sort_keys(&s, &def),
            Some(vec!["((a * 2))".to_string()])
        );
    }

    /// PostgreSQL 15.19 (RP-1066): a Sort Key is the expression the key
    /// resolves to, never a target's output name; a bare name an output
    /// name matches is that target (`findTargetlistEntrySQL92`).
    #[test]
    fn a_sort_key_is_the_expression_not_the_output_name() {
        let def = TableDef::new(
            "e",
            vec![
                Column::new("a", "int4", false),
                Column::new("b", "text", false),
            ],
        );
        for (sql, want) in [
            ("select a+1 from e order by a", Some(vec!["a"])),
            ("select a+1 from e order by a desc", Some(vec!["a DESC"])),
            ("select a as x from e order by x", Some(vec!["a"])),
            ("select a as x from e order by a", Some(vec!["a"])),
            ("select a+1 as a from e order by a", Some(vec!["((a + 1))"])),
            ("select b, a+1 from e order by a, b", Some(vec!["a", "b"])),
            ("select upper(b) from e order by b", Some(vec!["b"])),
            (
                "select upper(b) from e order by upper",
                Some(vec!["(upper(b))"]),
            ),
            ("select a, b from e order by a", None),
            ("select * from e order by b", None),
        ] {
            let Some(N::SelectStmt(s)) = parse_select(sql).and_then(|n| n.node) else {
                panic!("not a select");
            };
            let want = want.map(|w| w.into_iter().map(String::from).collect::<Vec<_>>());
            assert_eq!(explain_sort_keys(&s, &def), want, "{sql}");
        }
        // A primary key is stored as `_id`; its key is still its name.
        let def = TableDef::new(
            "k",
            vec![
                Column::new("a", "int4", true),
                Column::new("b", "text", false),
            ],
        );
        for (sql, want) in [
            ("select b from k order by a", Some(vec!["a"])),
            ("select b from k order by b", None),
        ] {
            let Some(N::SelectStmt(s)) = parse_select(sql).and_then(|n| n.node) else {
                panic!("not a select");
            };
            let want = want.map(|w| w.into_iter().map(String::from).collect::<Vec<_>>());
            assert_eq!(explain_sort_keys(&s, &def), want, "{sql}");
        }
    }

    /// PostgreSQL 15.19 (RP-1126): a plain DISTINCT's Sort sorts on the
    /// ORDER BY, then every select-list entry it does not hold, ascending
    /// (`transformDistinctClause`); an entry already there adds nothing.
    #[test]
    fn a_distinct_sorts_on_every_entry_after_its_order_by() {
        let def = TableDef::new(
            "e",
            vec![
                Column::new("a", "int4", false),
                Column::new("b", "text", false),
            ],
        );
        for (sql, want) in [
            (
                "select distinct b, a+1 from e order by b",
                Some(vec!["b", "((a + 1))"]),
            ),
            (
                "select distinct b, a+1 from e order by b desc",
                Some(vec!["b DESC", "((a + 1))"]),
            ),
            (
                "select distinct b, a+1 as c from e order by c",
                Some(vec!["((a + 1))", "b"]),
            ),
            (
                "select distinct b, a+1 from e order by a + 1",
                Some(vec!["((a + 1))", "b"]),
            ),
            (
                "select distinct b, upper(b), a, b from e order by 2",
                Some(vec!["(upper(b))", "b", "a"]),
            ),
            // Bare columns: the plan's own keys print them.
            ("select distinct b, a from e order by b", None),
            ("select distinct * from e order by b", None),
            // Not a plain DISTINCT: the ORDER BY alone.
            ("select b, a+1 from e order by b", Some(vec!["b"])),
        ] {
            let Some(N::SelectStmt(s)) = parse_select(sql).and_then(|n| n.node) else {
                panic!("not a select");
            };
            let want = want.map(|w| w.into_iter().map(String::from).collect::<Vec<_>>());
            assert_eq!(explain_sort_keys(&s, &def), want, "{sql}");
        }
    }

    fn cat_lookup(n: &str) -> Option<TableDef> {
        match n {
            "vd_t" => Some(TableDef::new(
                "vd_t",
                vec![
                    Column::new("id", "int4", true),
                    Column::new("v", "varchar", false),
                    Column::new("t", "text", false),
                    Column::new("n", "numeric", false),
                    Column::new("d", "date", false),
                    Column::new("b", "bool", false),
                ],
            )),
            "vd_u" => Some(TableDef::new(
                "vd_u",
                vec![
                    Column::new("id", "int4", false),
                    Column::new("t_id", "int4", false),
                    Column::new("w", "text", false),
                ],
            )),
            "vd_s.vd_t" => Some(TableDef::new(
                "vd_s.vd_t",
                vec![Column::new("id", "int4", false)],
            )),
            _ => None,
        }
    }

    fn render(sql: &str) -> Option<String> {
        render_written(sql, None)
    }

    fn render_written(sql: &str, written: Option<&[bool]>) -> Option<String> {
        let none = |_: &str| None;
        let cat = Catalog {
            lookup: &cat_lookup,
            view_sql: &none,
            functions: &crate::ruleutils::installed_functions,
        };
        viewdef(sql, written, &cat)
    }

    // An `information_schema` helper prints only over the arguments its
    // `pg_proc` row takes (RP-798): a whole row of another relation is
    // PostgreSQL's 42883 at CREATE VIEW, as is a bare helper name outside
    // `information_schema` (whose views are created under its search
    // path), so neither prints.
    #[test]
    fn an_information_schema_helper_prints_only_over_its_own_arguments() {
        for sql in [
            "SELECT information_schema._pg_truetypid(vd_t, vd_u) FROM vd_t, vd_u",
            "SELECT information_schema._pg_truetypid(vd_t.*, vd_u.*) FROM vd_t, vd_u",
            "SELECT _pg_numeric_scale(vd_t.id, vd_t.id) FROM vd_t",
            "SELECT information_schema._pg_numeric_scale(vd_t.t, vd_t.id) FROM vd_t",
        ] {
            assert_eq!(render(sql), None, "{sql}");
        }
    }

    // A reference stored under its `schema.name` key carries its bare name
    // as an alias, which prints only when the statement wrote it
    // (`get_rte_alias`); the definition's `written_aliases` say which.
    // Without them, an alias that is the bare name is the supplied one.
    // Measured on PostgreSQL 15.19 (`FROM b41a.t` / `FROM b41a.t t`).
    #[test]
    fn a_qualified_reference_prints_only_a_written_alias() {
        let sql = "SELECT vd_t.id FROM \"vd_s.vd_t\" vd_t";
        let bare = " SELECT vd_t.id\n   FROM vd_s.vd_t;";
        let aliased = " SELECT vd_t.id\n   FROM vd_s.vd_t vd_t;";
        assert_eq!(render_written(sql, Some(&[false])).as_deref(), Some(bare));
        assert_eq!(render_written(sql, Some(&[true])).as_deref(), Some(aliased));
        assert_eq!(render_written(sql, None).as_deref(), Some(bare));
        // Flags for another tree are not read.
        assert_eq!(
            render_written(sql, Some(&[true, true])).as_deref(),
            Some(bare)
        );
        // Any other alias is a written one.
        assert_eq!(
            render_written("SELECT x.id FROM \"vd_s.vd_t\" x", None).as_deref(),
            Some(" SELECT x.id\n   FROM vd_s.vd_t x;")
        );
    }

    #[test]
    fn a_simple_view_reads_as_ruleutils_prints_it() {
        assert_eq!(
            render("SELECT id, t FROM vd_t").as_deref(),
            Some(" SELECT vd_t.id,\n    vd_t.t\n   FROM vd_t;")
        );
    }

    // `set_deparse_for_query`'s column naming and `get_variable`'s join
    // expansion, each answer measured on PostgreSQL 15.19 (RP-467).
    #[test]
    fn a_join_names_its_columns_as_ruleutils_does() {
        let cases = [
            // An unnamed join's merged column is its left input's.
            (
                "SELECT id, w FROM vd_t JOIN vd_u USING (id)",
                " SELECT vd_t.id,\n    vd_u.w\n   FROM (vd_t\n     JOIN vd_u USING (id));",
            ),
            // NATURAL prints as the USING list it stands for, and `*` takes
            // the merged column once.
            (
                "SELECT * FROM vd_t NATURAL JOIN vd_u",
                " SELECT vd_t.id,\n    vd_t.v,\n    vd_t.t,\n    vd_t.n,\n    vd_t.d,\n    \
                 vd_t.b,\n    vd_u.t_id,\n    vd_u.w\n   FROM (vd_t\n     JOIN vd_u USING (id));",
            ),
            // An aliased join prints its alias, with a column list once a
            // name had to be made unique.
            (
                "SELECT j.w FROM (vd_t JOIN vd_u ON vd_t.id = vd_u.t_id) j",
                " SELECT j.w\n   FROM (vd_t\n     JOIN vd_u ON ((vd_t.id = vd_u.t_id))) \
                 j(id, v, t, n, d, b, id_1, t_id, w);",
            ),
            // A FULL join's merged column is a COALESCE: unqualified.
            (
                "SELECT id, w FROM vd_t FULL JOIN vd_u USING (id)",
                " SELECT id,\n    vd_u.w\n   FROM (vd_t\n     FULL JOIN vd_u USING (id));",
            ),
            // A RIGHT join's is its right input's, through a USING alias.
            (
                "SELECT u.id FROM vd_t RIGHT JOIN vd_u USING (id) AS u",
                " SELECT vd_u.id\n   FROM (vd_t\n     RIGHT JOIN vd_u USING (id) AS u);",
            ),
        ];
        for (sql, want) in cases {
            assert_eq!(render(sql).as_deref(), Some(want), "{sql}");
        }
    }
    /// `transformAExprIn`: one `= ANY` over the members holding no Var of
    /// the query, when there are two or more, then an `=` per other member,
    /// ORed (ANDed for NOT IN) two at a time; a reference to an enclosing
    /// query is no Var of this one. Each answer measured on PostgreSQL
    /// 15.19, plain and pretty (RP-1047).
    #[test]
    fn an_in_list_holding_a_column_prints_as_transform_a_expr_in_builds_it() {
        let none = |_: &str| None;
        let cat = Catalog {
            lookup: &cat_lookup,
            view_sql: &none,
            functions: &crate::ruleutils::installed_functions,
        };
        let cases = [
            (
                "SELECT id IN (1, t_id) FROM vd_u",
                " SELECT ((vd_u.id = 1) OR (vd_u.id = vd_u.t_id)) AS \"?column?\"\n   FROM vd_u;",
                " SELECT vd_u.id = 1 OR vd_u.id = vd_u.t_id AS \"?column?\"\n   FROM vd_u;",
            ),
            (
                "SELECT id IN (1, 2, t_id, 3) FROM vd_u",
                " SELECT ((vd_u.id = ANY (ARRAY[1, 2, 3])) OR (vd_u.id = vd_u.t_id)) AS \"?column?\"\n   FROM vd_u;",
                " SELECT (vd_u.id = ANY (ARRAY[1, 2, 3])) OR vd_u.id = vd_u.t_id AS \"?column?\"\n   FROM vd_u;",
            ),
            (
                "SELECT id NOT IN (t_id, 1, 2) FROM vd_u",
                " SELECT ((vd_u.id <> ALL (ARRAY[1, 2])) AND (vd_u.id <> vd_u.t_id)) AS \"?column?\"\n   FROM vd_u;",
                " SELECT (vd_u.id <> ALL (ARRAY[1, 2])) AND vd_u.id <> vd_u.t_id AS \"?column?\"\n   FROM vd_u;",
            ),
            (
                "SELECT id FROM vd_t WHERE EXISTS (SELECT 1 FROM vd_u WHERE vd_u.id IN (1, 2, vd_t.id))",
                " SELECT vd_t.id\n   FROM vd_t\n  WHERE (EXISTS ( SELECT 1\n           FROM vd_u\n          WHERE (vd_u.id = ANY (ARRAY[1, 2, vd_t.id]))));",
                " SELECT vd_t.id\n   FROM vd_t\n  WHERE (EXISTS ( SELECT 1\n           FROM vd_u\n          WHERE vd_u.id = ANY (ARRAY[1, 2, vd_t.id])));",
            ),
            (
                "SELECT id IN (1, (SELECT max(u2.t_id) FROM vd_u u2 WHERE u2.id = vd_u.id), 2) FROM vd_u",
                " SELECT ((vd_u.id = ANY (ARRAY[1, 2])) OR (vd_u.id = ( SELECT max(u2.t_id) AS max\n           FROM vd_u u2\n          WHERE (u2.id = vd_u.id)))) AS \"?column?\"\n   FROM vd_u;",
                " SELECT (vd_u.id = ANY (ARRAY[1, 2])) OR vd_u.id = (( SELECT max(u2.t_id) AS max\n           FROM vd_u u2\n          WHERE u2.id = vd_u.id)) AS \"?column?\"\n   FROM vd_u;",
            ),
            (
                "SELECT (id, t_id) IN ((1, 2), (t_id, 3)) FROM vd_u",
                " SELECT (((vd_u.id = 1) AND (vd_u.t_id = 2)) OR ((vd_u.id = vd_u.t_id) AND (vd_u.t_id = 3))) AS \"?column?\"\n   FROM vd_u;",
                " SELECT vd_u.id = 1 AND vd_u.t_id = 2 OR vd_u.id = vd_u.t_id AND vd_u.t_id = 3 AS \"?column?\"\n   FROM vd_u;",
            ),
            (
                "SELECT w IN ('a', w, 'b') FROM vd_u",
                " SELECT ((vd_u.w = ANY (ARRAY['a'::text, 'b'::text])) OR (vd_u.w = vd_u.w)) AS \"?column?\"\n   FROM vd_u;",
                " SELECT (vd_u.w = ANY (ARRAY['a'::text, 'b'::text])) OR vd_u.w = vd_u.w AS \"?column?\"\n   FROM vd_u;",
            ),
            (
                "SELECT id FROM vd_u WHERE id NOT IN (1, t_id) AND w = 'x'",
                " SELECT vd_u.id\n   FROM vd_u\n  WHERE (((vd_u.id <> 1) AND (vd_u.id <> vd_u.t_id)) AND (vd_u.w = 'x'::text));",
                " SELECT vd_u.id\n   FROM vd_u\n  WHERE vd_u.id <> 1 AND vd_u.id <> vd_u.t_id AND vd_u.w = 'x'::text;",
            ),
        ];
        for (sql, plain, pretty) in cases {
            assert_eq!(viewdef(sql, None, &cat).as_deref(), Some(plain), "{sql}");
            assert_eq!(
                viewdef_pretty(sql, None, &cat).as_deref(),
                Some(pretty),
                "{sql} (pretty)"
            );
        }
    }
    /// `get_sublink_expr` represents an `= ANY` sublink as IN however it
    /// was written: PostgreSQL 15.20 prints both spellings alike, in both
    /// modes (RP-1225).
    #[test]
    fn an_equals_any_sublink_prints_as_in() {
        let none = |_: &str| None;
        let cat = Catalog {
            lookup: &cat_lookup,
            view_sql: &none,
            functions: &crate::ruleutils::installed_functions,
        };
        let want = " SELECT vd_u.id\n   FROM vd_u\n  WHERE (vd_u.id IN ( SELECT vd_u_1.id\n           FROM vd_u vd_u_1));";
        for sql in [
            "SELECT id FROM vd_u WHERE id = ANY (SELECT id FROM vd_u)",
            "SELECT id FROM vd_u WHERE id IN (SELECT id FROM vd_u)",
        ] {
            assert_eq!(viewdef(sql, None, &cat).as_deref(), Some(want), "{sql}");
            assert_eq!(
                viewdef_pretty(sql, None, &cat).as_deref(),
                Some(want),
                "{sql} (pretty)"
            );
        }
    }
    /// The planned IN list EXPLAIN prints: its chain flattened into one OR,
    /// with a user OR around it, and a NOT IN's into the scan's conjuncts.
    /// PostgreSQL 15.19, `explain (costs off)` over `t (a int, b int, c
    /// int)` (RP-1047).
    #[test]
    fn a_planned_in_list_holding_a_column_is_flattened() {
        let def = TableDef::new(
            "t",
            ["a", "b", "c"]
                .into_iter()
                .map(|c| Column::new(c, "int4", false))
                .collect(),
        );
        for (sql, want) in [
            (
                "select 1 from t where a in (1, b, c)",
                vec!["((a = 1) OR (a = b) OR (a = c))"],
            ),
            (
                "select 1 from t where a in (1, 2, b, c) or c = 2",
                vec!["((a = ANY ('{1,2}'::integer[])) OR (a = b) OR (a = c) OR (c = 2))"],
            ),
            (
                "select 1 from t where a not in (1, b) and c > 2",
                vec!["(a <> 1)", "(a <> b)", "(c > 2)"],
            ),
        ] {
            let Some(N::SelectStmt(s)) = parse_select(sql).and_then(|n| n.node) else {
                panic!("not a select");
            };
            let got = explain_conjuncts(s.where_clause.as_deref().unwrap(), &def)
                .map(|parts| parts.into_iter().map(|(text, _)| text).collect::<Vec<_>>());
            assert_eq!(
                got,
                Some(want.into_iter().map(String::from).collect()),
                "{sql}"
            );
        }
    }
    /// An `ARRAY[...]` of constants is one folded constant, so a column
    /// compared with it, on either side, may be an index qual on that
    /// column, and its `=` is placed after the scan's other quals; one
    /// built from a column is neither (RP-1501, RP-1813, RP-1814; PostgreSQL 15.20
    /// over `t (t int[], b int)`).
    #[test]
    fn an_array_of_constants_is_an_index_qual() {
        let def = TableDef::new(
            "t",
            vec![
                Column::new("t", "int4[]", false),
                Column::new("b", "int4", false),
            ],
        );
        let t = Some("t".to_string());
        for (sql, want) in [
            (
                "select 1 from t where t = array[1, 1] and b < 0",
                vec![
                    ("(b < 0)", Some("b".to_string())),
                    ("(t = '{1,1}'::integer[])", t.clone()),
                ],
            ),
            (
                "select 1 from t where array[1, 1] = t",
                vec![("('{1,1}'::integer[] = t)", t.clone())],
            ),
            (
                "select 1 from t where t < array[5, 1]",
                vec![("(t < '{5,1}'::integer[])", t.clone())],
            ),
            (
                "select 1 from t where t = array[b, 1]",
                vec![("(t = ARRAY[b, 1])", None)],
            ),
        ] {
            let Some(N::SelectStmt(s)) = parse_select(sql).and_then(|n| n.node) else {
                panic!("not a select");
            };
            let got = explain_conjuncts(s.where_clause.as_deref().unwrap(), &def);
            let want: Vec<(String, Option<String>)> = want
                .into_iter()
                .map(|(text, col)| (text.to_string(), col))
                .collect();
            assert_eq!(got, Some(want), "{sql}");
        }
    }
}
#[cfg(test)]
mod array_quals {
    use super::*;
    use secantus_pgcatalog::Column;

    /// An array operator against an untyped literal prints the literal as
    /// the column's array constant, in `array_out` form, as PostgreSQL
    /// 15.19's EXPLAIN does (RP-367).
    #[test]
    fn an_array_operators_literal_takes_the_columns_type() {
        let def = TableDef::new("ud", vec![Column::new("a", "int4[]", false)]);
        for (sql, want) in [
            ("a @> '{1}'", "(a @> '{1}'::integer[])"),
            ("a && '{1,2}'", "(a && '{1,2}'::integer[])"),
            ("a <@ '{ 1 , 2 }'", "(a <@ '{1,2}'::integer[])"),
            ("'{1}' <@ a", "('{1}'::integer[] <@ a)"),
        ] {
            let p = pg_query::parse(&format!("select * from ud where {sql}")).unwrap();
            let Some(N::SelectStmt(s)) = p.protobuf.stmts[0].stmt.as_ref().unwrap().node.as_ref()
            else {
                panic!()
            };
            let got = explain_conjuncts(s.where_clause.as_deref().unwrap(), &def).unwrap();
            assert_eq!(got, vec![(want.to_string(), None)], "{sql}");
        }
    }

    /// An `ARRAY[...]` of constants, bare or cast, is the one array
    /// constant `eval_const_expressions` folds it to, coerced whole to the
    /// operator's input; with a column among its members it is printed
    /// as built, under that coercion's cast (RP-1312). PostgreSQL 15.20.
    #[test]
    fn an_array_of_constants_is_folded() {
        let def = TableDef::new(
            "cr",
            vec![
                Column::new("c", "bpchar", false),
                Column::new("b", "int4", false),
                Column::new("t", "text", false),
                Column::new("n", "numeric", false),
                Column::new("f", "float8", false),
            ],
        );
        for (sql, want) in [
            (
                "c = any(array['x1','x2']::bpchar[])",
                "(c = ANY ('{x1,x2}'::bpchar[]))",
            ),
            (
                "c = any(array['x1','x2 ']::bpchar[])",
                "(c = ANY ('{x1,\"x2 \"}'::bpchar[]))",
            ),
            (
                "c = any(array['x1','abcdefg']::char(5)[])",
                "(c = ANY ('{\"x1   \",abcde}'::character(5)[]))",
            ),
            (
                "c <> all(array['x1',null]::bpchar[])",
                "(c <> ALL ('{x1,NULL}'::bpchar[]))",
            ),
            (
                "c = any(array['x1'::bpchar,'x2'])",
                "(c = ANY ('{x1,x2}'::bpchar[]))",
            ),
            ("c = any(array[]::bpchar[])", "(c = ANY ('{}'::bpchar[]))"),
            ("b = any(array[1,2])", "(b = ANY ('{1,2}'::integer[]))"),
            (
                "b = any(array['1',' 2']::int[])",
                "(b = ANY ('{1,2}'::integer[]))",
            ),
            (
                "b = any(array[1,2]::int8[])",
                "(b = ANY ('{1,2}'::bigint[]))",
            ),
            (
                "t = any(array['a','b c',''])",
                "(t = ANY ('{a,\"b c\",\"\"}'::text[]))",
            ),
            (
                "t = any(array['x1','yyyy']::varchar(3)[])",
                "(t = ANY ('{x1,yyy}'::text[]))",
            ),
            (
                "t = any(array['a ','b']::bpchar[])",
                "(t = ANY ('{a,b}'::text[]))",
            ),
            ("n = any(array[1,2])", "(n = ANY ('{1,2}'::numeric[]))"),
            (
                "n = any(array[1.5e1,-0.0,007.50])",
                "(n = ANY ('{15,0.0,7.50}'::numeric[]))",
            ),
            (
                "n = any(array[1.50e1,1e-2,12e-1])",
                "(n = ANY ('{15.0,0.01,1.2}'::numeric[]))",
            ),
            (
                "f = any(array[1.5,2])",
                "(f = ANY ('{1.5,2}'::double precision[]))",
            ),
            (
                "n = any(array[1,b])",
                "(n = ANY ((ARRAY[1, b])::numeric[]))",
            ),
            (
                "c = any(array['x1',b::text]::bpchar[])",
                "(c = ANY (ARRAY['x1'::bpchar, ((b)::text)::bpchar]))",
            ),
        ] {
            let p = pg_query::parse(&format!("select * from cr where {sql}")).unwrap();
            let Some(N::SelectStmt(s)) = p.protobuf.stmts[0].stmt.as_ref().unwrap().node.as_ref()
            else {
                panic!()
            };
            let got = explain_conjuncts(s.where_clause.as_deref().unwrap(), &def)
                .unwrap_or_else(|| panic!("{sql}"));
            assert_eq!(got.len(), 1, "{sql}");
            assert_eq!(got[0].0, want, "{sql}");
        }
    }
}
#[cfg(test)]
mod null_test_quals {
    use super::*;
    use secantus_pgcatalog::Column;

    /// `col IS [NOT] NULL` names its column, which an index scan takes as
    /// an Index Cond (`amsearchnulls`, RP-1786).
    #[test]
    fn a_null_test_names_its_column() {
        let def = TableDef::new("k", vec![Column::new("a", "int4", false)]);
        for (sql, want) in [
            ("a is not null", "(a IS NOT NULL)"),
            ("a is null", "(a IS NULL)"),
        ] {
            let p = pg_query::parse(&format!("select * from k where {sql}")).unwrap();
            let Some(N::SelectStmt(s)) = p.protobuf.stmts[0].stmt.as_ref().unwrap().node.as_ref()
            else {
                panic!()
            };
            let got = explain_conjuncts(s.where_clause.as_deref().unwrap(), &def).unwrap();
            assert_eq!(
                got,
                vec![(want.to_string(), Some("a".to_string()))],
                "{sql}"
            );
        }
    }
}
#[cfg(test)]
mod index_qual_columns {
    use super::*;
    use secantus_pgcatalog::Column;

    /// A BETWEEN of constants and an IN list of constants constrain their
    /// column for an index, as PostgreSQL 15.19 prints them in an `Index
    /// Cond` (RP-339); a NOT IN or a symmetric BETWEEN does not.
    #[test]
    fn between_and_in_name_their_column() {
        let def = TableDef::new("k", vec![Column::new("a", "int4", false)]);
        for (sql, want) in [
            ("a between 10 and 20", Some("a")),
            ("a in (1, 2, 3)", Some("a")),
            ("a not in (1, 2)", None),
            ("a between symmetric 20 and 10", None),
            ("a < 3", Some("a")),
        ] {
            let p = pg_query::parse(&format!("select * from k where {sql}")).unwrap();
            let Some(N::SelectStmt(s)) = p.protobuf.stmts[0].stmt.as_ref().unwrap().node.as_ref()
            else {
                panic!()
            };
            let got = explain_conjuncts(s.where_clause.as_deref().unwrap(), &def).unwrap();
            assert_eq!(got[0].1.as_deref(), want, "{sql}");
        }
    }

    /// A BETWEEN is two quals of the scan's one list, each constraining its
    /// column, and a nested AND is flattened, as PostgreSQL 15.19 prints a
    /// Filter; NOT BETWEEN and BETWEEN SYMMETRIC are each one OR (RP-399).
    #[test]
    fn a_between_is_two_quals() {
        let def = TableDef::new(
            "e",
            vec![
                Column::new("a", "int4", false),
                Column::new("b", "text", false),
            ],
        );
        let a = || Some("a".to_string());
        for (sql, want) in [
            (
                "a between 15 and 55 and b <> 'v3'",
                vec![
                    ("(a >= 15)", a()),
                    ("(a <= 55)", a()),
                    ("(b <> 'v3'::text)", None),
                ],
            ),
            (
                "(a between 1 and 2 and a <> 9) and a < 5",
                vec![
                    ("(a >= 1)", a()),
                    ("(a <= 2)", a()),
                    ("(a <> 9)", None),
                    ("(a < 5)", a()),
                ],
            ),
            (
                "a not between 1 and 2",
                vec![("((a < 1) OR (a > 2))", None)],
            ),
            (
                "a between symmetric 2 and 1",
                vec![("(((a >= 2) AND (a <= 1)) OR ((a >= 1) AND (a <= 2)))", None)],
            ),
        ] {
            let p = pg_query::parse(&format!("select * from e where {sql}")).unwrap();
            let Some(N::SelectStmt(s)) = p.protobuf.stmts[0].stmt.as_ref().unwrap().node.as_ref()
            else {
                panic!()
            };
            let got = explain_conjuncts(s.where_clause.as_deref().unwrap(), &def).unwrap();
            let want: Vec<(String, Option<String>)> =
                want.into_iter().map(|(t, c)| (t.to_string(), c)).collect();
            assert_eq!(got, want, "{sql}");
        }
    }
}
#[cfg(test)]
mod inlined_concat {
    use super::*;
    use secantus_pgcatalog::Column;

    fn conjuncts(sql: &str) -> Option<Vec<String>> {
        let def = TableDef::new(
            "e",
            vec![
                Column::new("a", "int4", false),
                Column::new("b", "text", false),
                Column::new("c", "bytea", false),
            ],
        );
        let p = pg_query::parse(&format!("select * from e where {sql}")).unwrap();
        let Some(N::SelectStmt(s)) = p.protobuf.stmts[0].stmt.as_ref().unwrap().node.as_ref()
        else {
            panic!()
        };
        explain_conjuncts(s.where_clause.as_deref().unwrap(), &def)
            .map(|got| got.into_iter().map(|(t, _)| t).collect())
    }

    /// `anynonarray || text` is `anytextcat`, which the planner inlines to
    /// `$1::text || $2`: PostgreSQL 15.20 prints the cast (RP-1390).
    #[test]
    fn a_non_string_operand_is_cast_to_text() {
        for (sql, want) in [
            ("a || 'x' = b", "(((a)::text || 'x'::text) = b)"),
            ("'x' || a = b", "(('x'::text || (a)::text) = b)"),
            ("b || a = b", "((b || (a)::text) = b)"),
            ("b || 'x' = b", "((b || 'x'::text) = b)"),
        ] {
            assert_eq!(conjuncts(sql), Some(vec![want.to_string()]), "{sql}");
        }
    }

    /// An untyped literal beside a type with a `||` of its own takes that
    /// type (`byteacat`): not printed as a text concatenation.
    #[test]
    fn a_type_with_its_own_concatenation_is_not_cast() {
        let got = conjuncts("c || 'x' = c");
        assert!(
            got.as_ref().is_none_or(|g| !g[0].contains("::text")),
            "{got:?}"
        );
    }

    /// An equality of two expressions of the row is a class of its own,
    /// put back after the other quals, then sorted by cost
    /// (`order_qual_clauses`), as PostgreSQL 15.20 orders them.
    #[test]
    fn an_equality_with_no_constant_goes_after_cheaper_quals() {
        assert_eq!(
            conjuncts("a || 'x' = b and a + 1 = a and a < 10"),
            Some(vec![
                "(a < 10)".to_string(),
                "((a + 1) = a)".to_string(),
                "(((a)::text || 'x'::text) = b)".to_string(),
            ])
        );
    }

    /// Two classes sharing a member merge (`process_equivalence`), and
    /// the class's constant fixes each other member
    /// (`generate_base_implied_equalities_const`, `crate::equivclass`):
    /// `((a * 2) = 5) AND ((a + 1) = 5)`, as PostgreSQL 15.20 filters.
    #[test]
    fn classes_sharing_a_member_are_one_class() {
        let def = TableDef::new(
            "e",
            vec![
                Column::new("a", "int4", false),
                Column::new("b", "text", false),
            ],
        );
        let p = pg_query::parse("select * from e where a * 2 = a + 1 and a + 1 = 5").unwrap();
        let mut query = p.protobuf.stmts[0].stmt.clone().unwrap().node.unwrap();
        let lookup = |_: &str| Some(def.clone());
        assert_eq!(
            crate::equivclass::reduce_const_classes(&mut query, &lookup),
            Some(0)
        );
        let N::SelectStmt(s) = &query else { panic!() };
        assert_eq!(
            explain_conjuncts(s.where_clause.as_deref().unwrap(), &def)
                .map(|got| got.into_iter().map(|(t, _)| t).collect::<Vec<_>>()),
            Some(vec![
                "((a * 2) = 5)".to_string(),
                "((a + 1) = 5)".to_string(),
            ])
        );
    }
}
#[cfg(test)]
mod folded_casts {
    use super::*;
    use secantus_pgcatalog::Column;

    /// A cast of an integer constant prints as the folded constant of the
    /// target type, as PostgreSQL 15.19's EXPLAIN does (RP-370).
    #[test]
    fn a_cast_constant_prints_folded() {
        let def = TableDef::new(
            "ud",
            vec![
                Column::new("a", "int4[]", false),
                Column::new("p", "int4", false),
                Column::new("n", "text", false),
            ],
        );
        for (sql, want) in [
            ("1::bigint = any(a)", "('1'::bigint = ANY (a))"),
            ("p = 1::int2", "(p = '1'::smallint)"),
            ("p::bigint = 1::bigint", "((p)::bigint = '1'::bigint)"),
            ("p::numeric = 1::numeric", "((p)::numeric = '1'::numeric)"),
            ("n = 1::text", "(n = '1'::text)"),
            ("p = 7::int4", "(p = 7)"),
        ] {
            let p = pg_query::parse(&format!("select * from ud where {sql}")).unwrap();
            let Some(N::SelectStmt(s)) = p.protobuf.stmts[0].stmt.as_ref().unwrap().node.as_ref()
            else {
                panic!()
            };
            let got = explain_conjuncts(s.where_clause.as_deref().unwrap(), &def).unwrap();
            assert_eq!(got[0].0, want, "{sql}");
        }
    }
}

#[cfg(test)]
mod comma_join_conds_tests {
    use super::*;

    fn stmt(sql: &str) -> pg_query::protobuf::SelectStmt {
        let p = pg_query::parse(sql).unwrap();
        let Some(N::SelectStmt(s)) = p.protobuf.stmts[0].stmt.as_ref().unwrap().node.as_ref()
        else {
            panic!("{sql}")
        };
        (**s).clone()
    }

    fn q(text: &str, home: Option<&str>) -> JoinQual {
        (
            text.to_string(),
            home.map(str::to_string),
            None,
            Vec::new(),
            None,
        )
    }

    #[test]
    fn a_comma_joins_equalities_become_its_join_condition() {
        // RP-372: `FROM e, k WHERE e.b = k.b AND k.a = 5` -- the equality
        // is the join's clause, the constant stays on k's scan.
        let s = stmt("select * from e, k where e.b = k.b and k.a = 5");
        let mut quals = vec![q("(e.b = k.b)", None), q("(a = 5)", Some("k"))];
        assert_eq!(
            comma_join_conds(&s, &mut quals).unwrap(),
            vec!["(e.b = k.b)"]
        );
        assert_eq!(quals, vec![q("(a = 5)", Some("k"))]);
        // Two equalities are one condition, ANDed, as an ON's prints.
        let s = stmt("select * from e, k where e.b = k.b and e.a = k.a");
        let mut quals = vec![q("(e.b = k.b)", None), q("(e.a = k.a)", None)];
        assert_eq!(
            comma_join_conds(&s, &mut quals).unwrap(),
            vec!["((e.b = k.b) AND (e.a = k.a))"]
        );
        assert!(quals.is_empty());
    }

    #[test]
    fn anything_else_is_left_as_the_join_filter() {
        // RP-375: an inequality over both tables stays the join's filter;
        // only the equality is its clause.
        let s = stmt("select * from e, k where e.b = k.b and e.a < k.a");
        let mut quals = vec![q("(e.b = k.b)", None), q("(e.a < k.a)", None)];
        assert_eq!(
            comma_join_conds(&s, &mut quals).unwrap(),
            vec!["(e.b = k.b)"]
        );
        assert_eq!(quals, vec![q("(e.a < k.a)", None)]);
        // The filter is ordered cheapest first (`order_qual_clauses`).
        let s = stmt("select * from e, k where e.b = k.b and e.a + 1 < k.a and e.a > k.a");
        let mut quals = vec![
            q("(e.b = k.b)", None),
            q("((e.a + 1) < k.a)", None),
            q("(e.a > k.a)", None),
        ];
        assert_eq!(
            comma_join_conds(&s, &mut quals).unwrap(),
            vec!["(e.b = k.b)"]
        );
        assert_eq!(
            quals,
            vec![q("(e.a > k.a)", None), q("((e.a + 1) < k.a)", None)]
        );
        // No equality over both tables: no clause is moved.
        let s = stmt("select * from e, k where e.a < k.a");
        let mut quals = vec![q("(e.a < k.a)", None)];
        let before = quals.clone();
        assert!(comma_join_conds(&s, &mut quals).unwrap().is_empty());
        assert_eq!(quals, before);
        // Three relations: more than one join node to place it on.
        let s = stmt("select * from e, k, m where e.b = k.b");
        let mut quals = vec![q("(e.b = k.b)", None)];
        assert!(comma_join_conds(&s, &mut quals).unwrap().is_empty());
        assert_eq!(quals.len(), 1);
    }
}

#[cfg(test)]
mod ec_relabel_tests {
    use super::*;
    use secantus_pgcatalog::Column;

    fn stmt(sql: &str) -> pg_query::protobuf::SelectStmt {
        let p = pg_query::parse(sql).unwrap();
        let Some(N::SelectStmt(s)) = p.protobuf.stmts[0].stmt.as_ref().unwrap().node.as_ref()
        else {
            panic!("{sql}")
        };
        (**s).clone()
    }

    // `a.a` a default-collation text, `b.t` a `"C"` one, `b.u` an ICU one.
    fn lookup(n: &str) -> Option<TableDef> {
        let collated = |name: &str, collation: &str| {
            let mut c = Column::new(name, "text", false);
            c.extra.insert("collation", collation);
            c
        };
        match n {
            "a" => Some(TableDef::new(
                "a",
                vec![
                    Column::new("a", "text", true),
                    Column::new("b", "int4", false),
                ],
            )),
            "b" => Some(TableDef::new(
                "b",
                vec![
                    collated("t", "C"),
                    Column::new("b", "int4", false),
                    collated("u", "en-x-icu"),
                ],
            )),
            _ => None,
        }
    }

    fn conds(sql: &str) -> Vec<String> {
        let none = |_: &str| None;
        let cat = Catalog {
            lookup: &lookup,
            view_sql: &none,
            functions: &crate::ruleutils::installed_functions,
        };
        join_conditions(&stmt(sql), &cat).unwrap()
    }

    #[test]
    fn an_inner_join_relabels_its_default_collation_member() {
        // RP-1502, PostgreSQL 15.20: `canonicalize_ec_expression` relabels
        // the member whose collation is not the class's, whichever side.
        assert_eq!(
            conds("select 1 from a join b on a.a = b.t"),
            ["((a.a)::text = b.t)"]
        );
        assert_eq!(
            conds("select 1 from b join a on b.t = a.a"),
            ["(b.t = (a.a)::text)"]
        );
        assert_eq!(
            conds("select 1 from a join b on a.a = b.t and a.b = b.b"),
            ["(((a.a)::text = b.t) AND (a.b = b.b))"]
        );
    }

    #[test]
    fn what_no_class_holds_is_printed_as_written() {
        // An outer join's clause makes no class (15.20: `Hash Right Join`,
        // `(b.t = a.a)`), nor does an inequality; two collations neither
        // of them the default conflict, and one collation needs no relabel.
        assert_eq!(
            conds("select 1 from a left join b on a.a = b.t"),
            ["(a.a = b.t)"]
        );
        assert_eq!(
            conds("select 1 from a full join b on a.a = b.t"),
            ["(a.a = b.t)"]
        );
        assert_eq!(
            conds("select 1 from a join b on a.a < b.t"),
            ["(a.a < b.t)"]
        );
        assert_eq!(
            conds("select 1 from b join b c on b.t = c.u"),
            ["(b.t = c.u)"]
        );
        assert_eq!(
            conds("select 1 from b join b c on b.t = c.t"),
            ["(b.t = c.t)"]
        );
    }

    #[test]
    fn a_comma_joins_equality_is_relabelled_too() {
        let none = |_: &str| None;
        let cat = Catalog {
            lookup: &lookup,
            view_sql: &none,
            functions: &crate::ruleutils::installed_functions,
        };
        let s = stmt("select 1 from a, b where a.a = b.t and b.b = 5");
        let mut conds = vec!["(a.a = b.t)".to_string()];
        comma_join_relabelled(&s, &cat, &mut conds);
        assert_eq!(conds, ["((a.a)::text = b.t)"]);
    }
}

#[cfg(test)]
mod join_where_tests {
    use super::*;
    use secantus_pgcatalog::Column;

    fn lookup(name: &str) -> Option<TableDef> {
        matches!(name, "e" | "s").then(|| {
            TableDef::new(
                name,
                vec![
                    Column::new("a", "int4", false),
                    Column::new(if name == "e" { "b" } else { "c" }, "text", false),
                ],
            )
        })
    }

    fn homes(sql: &str) -> Vec<(String, Option<String>)> {
        let p = pg_query::parse(sql).unwrap();
        let Some(N::SelectStmt(s)) = p.protobuf.stmts[0].stmt.as_ref().unwrap().node.as_ref()
        else {
            panic!("{sql}")
        };
        let none = |_: &str| None;
        let cat = Catalog {
            lookup: &lookup,
            view_sql: &none,
            functions: &crate::ruleutils::installed_functions,
        };
        join_where(s, &cat)
            .unwrap()
            .into_iter()
            .map(|(text, home, ..)| (text, home))
            .collect()
    }

    fn or_arms(sql: &str) -> Vec<(String, OrArms)> {
        let p = pg_query::parse(sql).unwrap();
        let Some(N::SelectStmt(s)) = p.protobuf.stmts[0].stmt.as_ref().unwrap().node.as_ref()
        else {
            panic!("{sql}")
        };
        let none = |_: &str| None;
        let cat = Catalog {
            lookup: &lookup,
            view_sql: &none,
            functions: &crate::ruleutils::installed_functions,
        };
        join_or_arms(s, &cat)
    }

    #[test]
    fn a_sides_or_has_its_arms_by_its_scans_text() {
        // RP-1413: the OR's text is the one `join_where` gives the scan,
        // each arm's conjuncts with the column an index could take them on,
        // in the order a lone scan's are (`explain_conjuncts`: an equality
        // to a constant after the rest).
        let sql = "select * from e join s x on e.a = x.a \
                   where (x.c = 'v1' or (x.c = 'v2' and x.a < 3)) and e.b = 'y'";
        let text = homes(sql)
            .into_iter()
            .find(|(t, _)| t.contains(" OR "))
            .unwrap();
        assert_eq!(text.1.as_deref(), Some("x"));
        let c = |t: &str, col: &str| (t.to_string(), Some(col.to_string()));
        assert_eq!(
            or_arms(sql),
            vec![(
                "x".to_string(),
                vec![(
                    text.0,
                    vec![
                        vec![c("(c = 'v1'::text)", "c")],
                        vec![c("(a < 3)", "a"), c("(c = 'v2'::text)", "c")],
                    ]
                )]
            )]
        );
        // An OR over both relations filters no one scan.
        assert!(
            or_arms("select * from e join s on e.a = s.a where e.b = 'v1' or s.c = 'v2'")
                .is_empty()
        );
    }

    fn ranks(sql: &str) -> Vec<Vec<(String, String)>> {
        let p = pg_query::parse(sql).unwrap();
        let Some(N::SelectStmt(s)) = p.protobuf.stmts[0].stmt.as_ref().unwrap().node.as_ref()
        else {
            panic!("{sql}")
        };
        let none = |_: &str| None;
        let cat = Catalog {
            lookup: &lookup,
            view_sql: &none,
            functions: &crate::ruleutils::installed_functions,
        };
        class_ranks(s, &cat)
    }

    #[test]
    fn classes_in_the_order_deconstruct_jointree_makes_them() {
        // RP-1101, measured on PostgreSQL 15.20: the ON's clauses before
        // the WHERE's, each `x = y` joining or starting a class.
        let v = |a: &str, c: &str| (a.to_string(), c.to_string());
        assert_eq!(
            ranks("select * from e, s where e.b = 'x' and e.a = s.a and e.a = 3"),
            vec![vec![v("e", "b")], vec![v("e", "a"), v("s", "a")]]
        );
        assert_eq!(
            ranks("select * from e join s on e.a = s.a where e.b = 'x' and s.a = 3"),
            vec![vec![v("e", "a"), v("s", "a")], vec![v("e", "b")]]
        );
        // An ON's one-table equality makes its class where it is written.
        assert_eq!(
            ranks("select * from e join s on e.b = 'x' and e.a = s.a where e.a = 3"),
            vec![vec![v("e", "b")], vec![v("e", "a"), v("s", "a")]]
        );
        // Two classes a later clause joins are one, in the first's place;
        // a shared constant is a member of both sides' class.
        assert_eq!(
            ranks("select * from e, s where e.a = 3 and s.c = 'y' and s.a = 3"),
            vec![vec![v("e", "a"), v("s", "a")], vec![v("s", "c")]]
        );
        // A LEFT JOIN's one equality gives each column a class of its own,
        // left operand first, before the WHERE's (RP-1103, PostgreSQL
        // 15.20: `where e.b = 'v3' and e.a = 3` filters e by `((a = 3) AND
        // (b = 'v3'::text))`).
        assert_eq!(
            ranks("select * from e left join s on e.a = s.a where e.b = 'x' and e.a = 3"),
            vec![vec![v("e", "a")], vec![v("s", "a")], vec![v("e", "b")]]
        );
        assert_eq!(
            ranks("select * from e left join s on s.a = e.a where e.a = 3"),
            vec![vec![v("s", "a")], vec![v("e", "a")]]
        );
        // An ON conjunct over the nullable side alone is a class in its
        // place among the ON's (RP-1548, PostgreSQL 15.20: `on e.a = e2.a
        // and e.b = 'v3' where e2.a = 3` filters e by `((a = 3) AND (b =
        // 'v3'::text))`, and by `((b = 'v3'::text) AND (a = 3))` with the
        // ON's two conjuncts the other way round).
        assert_eq!(
            ranks("select * from e left join s on e.a = s.a and s.c = 'x' where e.a = 3"),
            vec![vec![v("e", "a")], vec![v("s", "a")], vec![v("s", "c")]]
        );
        assert_eq!(
            ranks("select * from e left join s on s.c = 'x' and e.a = s.a where e.a = 3"),
            vec![vec![v("s", "c")], vec![v("e", "a")], vec![v("s", "a")]]
        );
        assert_eq!(
            ranks("select * from e left join s on e.a = s.a and e.b = s.c and s.c = 'x'"),
            vec![
                vec![v("e", "a")],
                vec![v("s", "a")],
                vec![v("e", "b")],
                vec![v("s", "c")]
            ]
        );
        // Any other outer join's order is not modelled: an ON conjunct
        // naming the preserved side, a comparison across the two, a FULL
        // join.
        assert!(ranks("select * from e left join s on e.a = s.a and e.b = 'x'").is_empty());
        assert!(ranks("select * from e left join s on e.a < s.a where e.a = 3").is_empty());
        assert!(ranks("select * from e full join s on e.a = s.a where e.a = 3").is_empty());
    }

    #[test]
    fn a_where_over_an_expression_reduces_the_left_join() {
        // PostgreSQL 15.19 (RP-405): `(s.a * 2) > 4` is false or NULL for
        // a NULL-extended s, so the join is an inner one and the conjunct
        // filters s's scan, as the planner's `strict_aliases` decides.
        for (sql, want) in [
            (
                "select * from e left join s on s.a = e.a where s.a * 2 > 4",
                ("((a * 2) > 4)", Some("s")),
            ),
            (
                "select * from e left join s on s.a = e.a where s.a::numeric > 4",
                ("((a)::numeric > 4)", Some("s")),
            ),
        ] {
            let got = homes(sql);
            assert_eq!(got.len(), 1, "{sql}");
            assert_eq!(got[0].1.as_deref(), want.1, "{sql}");
        }
    }

    #[test]
    fn a_where_that_proves_nothing_keeps_the_side_nullable() {
        // `IS NULL` holds for a NULL-extended row: s stays null-extended,
        // its conjunct the join's.
        let got = homes("select * from e left join s on s.a = e.a where s.a is null");
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].1, None);
    }
}

/// A single-relation SELECT's scan as `EXPLAIN VERBOSE` prints it
/// (RP-925): `ExplainNode` names the relation schema-qualified, with its
/// alias; `show_plan_tlist` prints the target list as `Output`, prefixed
/// only when the range table holds more than one relation; and
/// `show_scan_qual` prints the quals prefixed (`useprefix` is
/// `es->verbose`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct VerboseScan {
    /// The relation as the node names it: `public.k`, `public.k x`.
    pub relation: String,
    /// The relation as the plain plan names it: `k`, `k x`.
    pub plain: String,
    pub output: Vec<String>,
    /// `output` prefixed, as it prints when the range table holds more
    /// than this relation.
    pub output_prefixed: Vec<String>,
    /// Whether each `output` entry is one `eval_const_expressions` folds to
    /// a Const, which a node above the scan keeps as itself rather than a
    /// Var over the scan's entry (`set_dummy_tlist_references`, RP-2071).
    pub constants: Vec<bool>,
    /// Each ORDER BY key whose pathkey is dropped as a pseudoconstant but
    /// that is a resjunk entry of its own (RP-2061): its text as the scan's
    /// `Output` entry, and whether it is a Const.
    pub junk_keys: Vec<(String, bool)>,
    /// Every ORDER BY key's entry as the scan's `Output` names it, in
    /// order: a column by its name, any other key by its text, an ordinal
    /// empty. The resjunk entries follow the select list in this order.
    pub order_entries: Vec<String>,
    /// Each WHERE conjunct: its text as the plain plan prints it, and
    /// qualified.
    pub quals: Vec<(String, String)>,
    /// The name a qualified column is prefixed with: the alias, else the
    /// relation (RP-966).
    pub refname: String,
    /// The relation's columns, as printed.
    pub columns: Vec<String>,
    /// Each ORDER BY key that is not a bare column (RP-966): its text
    /// unqualified, as the scan's resjunk `Output` entry, and qualified.
    pub sort_exprs: Vec<(String, String)>,
    /// Each ORDER BY key over a COLLATE or a relabelling cast (RP-1971),
    /// a resjunk entry even where it reads a listed column.
    pub sort_relabels: Vec<SortRelabel>,
    /// The range table holds more than this relation (a join removed,
    /// RP-1060): the target lists are prefixed too (`show_plan_tlist`'s
    /// `useprefix`), and so are the plain plan's sort keys.
    pub prefixed: bool,
    /// A Function Scan's `Function Call` (`show_expression` of its
    /// function, RP-2064); `None` for a relation's scan.
    pub function_call: Option<String>,
}

/// An ORDER BY key over a COLLATE or a relabelling cast, as each part of
/// a VERBOSE plan prints it (RP-1971).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SortRelabel {
    /// The plain plan's Sort Key, its direction left off.
    pub plain: String,
    /// The scan's resjunk `Output` entry: the RelabelType a COLLATE leaves
    /// is implicit, and prints as its argument at the top of a target list.
    pub scan: String,
    /// The entry as a node above the scan prints its reference to it.
    pub above: String,
    /// The VERBOSE Sort Key, qualified, its direction left off.
    pub sorted: String,
}

/// [`VerboseScan`] for a SELECT over one relation; `None` for any other
/// shape, or an expression the printer does not know. `prefixed`: the
/// range table holds more than this relation (a join removed, RP-1060),
/// so the target list is prefixed too (`show_plan_tlist`'s `useprefix`).
pub fn explain_verbose_scan(
    s: &pg_query::protobuf::SelectStmt,
    def: &TableDef,
    prefixed: bool,
) -> Option<VerboseScan> {
    let [item] = s.from_clause.as_slice() else {
        return None;
    };
    // A FROM function's scan (RP-2064): `def` is its result, named by its
    // schema and function, and its call prints as its `Function Call`.
    let (alias, call) = match item.node.as_ref() {
        Some(N::RangeVar(rv)) => (rv.alias.as_ref().map(|a| a.aliasname.clone()), None),
        Some(N::RangeFunction(rf)) => {
            let [f] = rf.functions.as_slice() else {
                return None;
            };
            let Some(N::List(l)) = f.node.as_ref() else {
                return None;
            };
            (
                rf.alias.as_ref().map(|a| a.aliasname.clone()),
                Some(l.items.first()?.clone()),
            )
        }
        _ => return None,
    };
    let (schema, bare) = crate::schemas::relation_namespace(&def.name);
    let alias = alias.filter(|a| call.is_none() || *a != bare);
    let refname = alias.clone().unwrap_or_else(|| bare.clone());
    let none_lookup = |_: &str| None;
    let none_views = |_: &str| None;
    let cat = Catalog {
        lookup: &none_lookup,
        view_sql: &none_views,
        functions: &crate::ruleutils::installed_functions,
    };
    let printer = |unqualified: bool| {
        let mut p = Printer::new(&cat, 0);
        p.unqualified = unqualified;
        p.fold_consts = true;
        p.pretty_indent = false;
        p.scopes.push(vec![Rte {
            collations: def_collations(def),
            refname: refname.clone(),
            name: refname.clone(),
            columns: def
                .columns
                .iter()
                .map(|c| (c.name.clone(), base_type(&c.pg_type)))
                .collect(),
            qualified_only: false,
            ..Default::default()
        }]);
        p
    };
    let mut output = Vec::new();
    let mut output_prefixed = Vec::new();
    let mut constants = Vec::new();
    for t in &s.target_list {
        let Some(N::ResTarget(rt)) = t.node.as_ref() else {
            return None;
        };
        let val = rt.val.as_deref()?;
        let star = matches!(
            val.node.as_ref(),
            Some(N::ColumnRef(c)) if c.fields.last().is_some_and(|f| matches!(f.node.as_ref(), Some(N::AStar(_))))
        );
        if star {
            output.extend(def.columns.iter().map(|c| q(&c.name)));
            output_prefixed.extend(
                def.columns
                    .iter()
                    .map(|c| format!("{}.{}", q(&refname), q(&c.name))),
            );
            constants.extend(def.columns.iter().map(|_| false));
            continue;
        }
        // An InitPlan's output parameter is a Param, not a Const, however
        // its marker folds: a node above prints it parenthesised.
        constants.push(crate::folds_to_constant(val) && !crate::initplan::reads_init_plan(val));
        let mut p = printer(true);
        p.expr(val)?;
        output.push(p.buf);
        let mut p = printer(false);
        p.expr(val)?;
        output_prefixed.push(p.buf);
    }
    let mut quals = Vec::new();
    if let Some(w) = s.where_clause.as_deref() {
        let mut parts = Vec::new();
        and_clauses(w, &mut parts);
        for part in &parts {
            let part: &Node = part;
            // A column qualified by the relation's alias is not one
            // `expr_node_planned` resolves: print it as the plain plan
            // does, unqualified.
            let plain = match expr_node_planned(part, def) {
                Some(text) => text,
                None => {
                    let mut p = printer(true);
                    p.expr(part)?;
                    p.buf
                }
            };
            let mut p = printer(false);
            p.expr(part)?;
            quals.push((plain, p.buf));
        }
    }
    let mut order_entries = Vec::new();
    let mut junk_keys = Vec::new();
    for sort in &s.sort_clause {
        let Some(N::SortBy(sb)) = sort.node.as_ref() else {
            return None;
        };
        let key = sb.node.as_deref()?;
        match key.node.as_ref() {
            Some(N::ColumnRef(c)) => {
                order_entries.push(c.fields.last().and_then(sval).map(q).unwrap_or_default());
            }
            Some(N::AConst(_)) => order_entries.push(String::new()),
            _ => {
                let mut u = printer(true);
                u.expr(key)?;
                let entry = s.target_list.iter().any(|t| {
                    matches!(t.node.as_ref(), Some(N::ResTarget(rt))
                        if rt.val.as_deref().is_some_and(|v| crate::same_expression(v, key)))
                });
                if !entry && drops_constant_key(s, false) && crate::correlated::pseudoconstant(key)
                {
                    // An InitPlan's Param is not a Const, however its
                    // marker folds: a node above prints it `($0)`.
                    let constant =
                        crate::folds_to_constant(key) && !crate::initplan::reads_init_plan(key);
                    junk_keys.push((u.buf.clone(), constant));
                }
                order_entries.push(u.buf);
            }
        }
    }
    let mut sort_exprs = Vec::new();
    let mut sort_relabels = Vec::new();
    for sort in &s.sort_clause {
        let Some(N::SortBy(sb)) = sort.node.as_ref() else {
            return None;
        };
        let key = sb.node.as_deref()?;
        if matches!(key.node.as_ref(), Some(N::ColumnRef(_) | N::AConst(_))) {
            continue;
        }
        let mut p = printer(true);
        if let Some((inner, relabel)) = sort_relabel_parts(&mut p, key) {
            let collation = p
                .expr_collation(key)
                .unwrap_or_else(|| "default".to_string());
            let suffix = if collation == "default" {
                String::new()
            } else {
                format!(" COLLATE {}", q(&collation))
            };
            let var = match inner.node.as_ref() {
                Some(N::ColumnRef(c)) => {
                    let name = c.fields.last().and_then(sval)?;
                    def.columns
                        .iter()
                        .any(|col| col.name == name)
                        .then_some(name)
                }
                _ => None,
            };
            let listed = var.is_some_and(|name| relabel.is_none() || lists_column(s, name));
            let mut u = printer(true);
            u.expr(inner)?;
            let mut qd = printer(false);
            qd.expr(inner)?;
            let scan = match &relabel {
                Some((true, ty)) => format!("({})::{ty}", u.buf),
                _ => u.buf.clone(),
            };
            let above = match (&relabel, var) {
                (Some((_, ty)), _) => format!("(({})::{ty})", u.buf),
                (None, Some(_)) => u.buf.clone(),
                (None, None) => format!("({})", u.buf),
            };
            let plain = relabelled_key_text(var.map(q).as_deref(), listed, &u.buf, &relabel);
            let qualified = var.map(|name| format!("{}.{}", q(&refname), q(name)));
            let sorted = relabelled_key_text(qualified.as_deref(), listed, &qd.buf, &relabel);
            sort_relabels.push(SortRelabel {
                plain: format!("{plain}{suffix}"),
                scan,
                above,
                sorted: format!("{sorted}{suffix}"),
            });
            continue;
        }
        let mut u = printer(true);
        u.expr(key)?;
        let mut qd = printer(false);
        qd.expr(key)?;
        sort_exprs.push((u.buf, qd.buf));
    }
    let function_call = match &call {
        Some(c) => {
            let mut p = printer(true);
            // A user function's set-returning call, which no expression
            // prints (`get_func_expr`): unqualified, as `public` is visible.
            let user = match c.node.as_ref() {
                Some(N::FuncCall(f)) => crate::func_name(f)
                    .and_then(|n| crate::correlated::user_function_for(&n, &f.args))
                    .map(|u| (f, u)),
                _ => None,
            };
            match user {
                Some((f, u)) if u.schema == "public" => p.user_call(f, &u)?,
                Some(_) => return None,
                None => p.expr(c)?,
            }
            Some(p.buf)
        }
        None => None,
    };
    let suffix = alias.map(|a| format!(" {}", q(&a))).unwrap_or_default();
    Some(VerboseScan {
        function_call,
        relation: format!("{}.{}{suffix}", q(&schema), q(&bare)),
        plain: format!("{}{suffix}", q(&bare)),
        output,
        output_prefixed,
        constants,
        junk_keys,
        order_entries,
        quals,
        refname: q(&refname),
        columns: def.columns.iter().map(|c| q(&c.name)).collect(),
        sort_exprs,
        sort_relabels,
        prefixed,
    })
}

/// How a node above an Agg sees one of its target-list entries (RP-1152).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AggEntryKind {
    /// A column the scan returns: a Var everywhere, printed bare.
    Column,
    /// A grouping key that is an expression: the scan computes it, and
    /// every node above references it, printing it parenthesised
    /// (`get_variable` over a non-Var child entry).
    GroupRef,
    /// An expression the Agg computes (an aggregate, or one over the
    /// grouping columns): bare at the Agg, parenthesised above it.
    Computed,
}

/// One entry of an Agg's target list under `EXPLAIN VERBOSE`: its text
/// unqualified and prefixed, before any parentheses its kind adds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AggEntry {
    pub kind: AggEntryKind,
    pub unqualified: String,
    pub prefixed: String,
}

impl AggEntry {
    /// The entry as the Agg's own `Output` prints it.
    pub fn at_agg(&self) -> String {
        match self.kind {
            AggEntryKind::GroupRef => format!("({})", self.unqualified),
            _ => self.unqualified.clone(),
        }
    }

    /// The entry as a node above the Agg prints it: `prefixed` as a Sort
    /// Key does (`show_sort_group_keys`), unqualified as an `Output`.
    pub fn above(&self, prefixed: bool) -> String {
        let text = if prefixed {
            &self.prefixed
        } else {
            &self.unqualified
        };
        match self.kind {
            AggEntryKind::Column => text.clone(),
            _ => format!("({text})"),
        }
    }
}

/// `EXPLAIN VERBOSE` of an aggregate over one relation (RP-1152): the
/// Agg's target list, its grouping keys, and the scan under it.
#[derive(Debug, Clone, PartialEq)]
pub struct VerboseAgg {
    /// The scan, its relation and quals as [`explain_verbose_scan`] has
    /// them.
    pub scan: VerboseScan,
    /// The Agg's target list: the select list, then each ORDER BY key and
    /// then each GROUP BY key the select list lacks (resjunk entries, in
    /// the order `transformSortClause` and `transformGroupClause` add
    /// them).
    pub entries: Vec<AggEntry>,
    /// Each grouping key, unqualified (the plain plan's `Group Key`) and
    /// prefixed (`show_sort_group_keys` under VERBOSE).
    pub group_keys: Vec<(String, String)>,
    /// The scan's target list where it projects: `None` where it returns
    /// its physical target list (`use_physical_tlist`), which it may
    /// unless a grouping key is an expression.
    pub scan_output: Option<Vec<String>>,
    /// `make_group_input_target`, unqualified: the grouping entries in
    /// target-list order, then each column the other entries and the
    /// HAVING read. A scan under a Sort returns it (`CP_SMALL_TLIST`)
    /// even where its keys are bare columns (RP-1162). `None` where a
    /// column it reads is not modelled.
    pub group_input: Option<Vec<String>>,
}

/// [`VerboseAgg`] for a SELECT that aggregates over one relation; `None`
/// for any other shape, or one this does not model: grouping sets,
/// DISTINCT, a window, a subquery, a select-list `*`, or an expression
/// that contains a grouping expression without being it (`setrefs.c`
/// would replace the inner occurrence by a reference).
pub fn explain_verbose_agg(
    s: &pg_query::protobuf::SelectStmt,
    def: &TableDef,
) -> Option<VerboseAgg> {
    if !s.distinct_clause.is_empty()
        || s.group_distinct
        || !s.window_clause.is_empty()
        || s.with_clause.is_some()
    {
        return None;
    }
    let scan = explain_verbose_scan(s, def, false)?;
    let none_lookup = |_: &str| None;
    let none_views = |_: &str| None;
    let cat = Catalog {
        lookup: &none_lookup,
        view_sql: &none_views,
        functions: &crate::ruleutils::installed_functions,
    };
    let refname = scan.refname.clone();
    // `shown`: a COLLATE's RelabelType shows (`deparse_expression`'s
    // `showimplicit`), as an Agg's key and its reference to its input's
    // entry print it; at the top of the input's target list it does not
    // (RP-1971).
    let printed = |n: &Node, unqualified: bool, shown: bool| -> Option<String> {
        let mut p = Printer::new(&cat, 0);
        p.unqualified = unqualified;
        p.fold_consts = true;
        p.pretty_indent = false;
        p.scopes.push(vec![Rte {
            collations: def_collations(def),
            refname: refname.clone(),
            name: refname.clone(),
            columns: def
                .columns
                .iter()
                .map(|c| (c.name.clone(), base_type(&c.pg_type)))
                .collect(),
            qualified_only: false,
            ..Default::default()
        }]);
        match n.node.as_ref() {
            Some(N::CollateClause(c)) if shown => p.planned_collate(c, "", Parent::Direct, true)?,
            _ => p.expr(n)?,
        }
        Some(p.buf)
    };
    let print = |n: &Node, unqualified: bool| printed(n, unqualified, true);
    // Every expression the Agg's input reads: no subquery, window or
    // grouping set, and whether any aggregate is called.
    let mut aggregated = !s.group_clause.is_empty();
    let mut refused = false;
    let mut inspect = |n: &Node| {
        let mut copy = n.clone();
        let mut seen = |x: &mut Node| {
            match x.node.as_ref() {
                Some(N::FuncCall(f)) if f.over.is_some() => refused = true,
                Some(N::FuncCall(f)) if crate::is_aggregate_call(f) => aggregated = true,
                Some(N::SubLink(_) | N::GroupingSet(_) | N::GroupingFunc(_)) => refused = true,
                _ => {}
            }
            Ok(())
        };
        if crate::walk_expr(&mut copy, &mut seen).is_err() {
            refused = true;
        }
    };
    let mut targets: Vec<(Node, Option<String>)> = Vec::new();
    for t in &s.target_list {
        let Some(N::ResTarget(rt)) = t.node.as_ref() else {
            return None;
        };
        let val = rt.val.as_deref()?;
        if matches!(val.node.as_ref(), Some(N::ColumnRef(c)) if c.fields.iter().any(|f| matches!(f.node.as_ref(), Some(N::AStar(_)))))
        {
            return None;
        }
        inspect(val);
        targets.push((val.clone(), (!rt.name.is_empty()).then(|| rt.name.clone())));
    }
    for g in &s.group_clause {
        inspect(g);
    }
    if let Some(h) = s.having_clause.as_deref() {
        inspect(h);
    }
    let mut sort_nodes = Vec::new();
    for sort in &s.sort_clause {
        let Some(N::SortBy(sb)) = sort.node.as_ref() else {
            return None;
        };
        let key = sb.node.as_deref()?;
        inspect(key);
        sort_nodes.push(key.clone());
    }
    if refused || !aggregated {
        return None;
    }
    let visible = targets.len();
    let mut texts: Vec<String> = targets
        .iter()
        .map(|(n, _)| print(n, true))
        .collect::<Option<_>>()?;
    let bare_name = |n: &Node| match n.node.as_ref() {
        Some(N::ColumnRef(c)) => match c.fields.as_slice() {
            [f] => match f.node.as_ref() {
                Some(N::String(s)) => Some(s.sval.clone()),
                _ => None,
            },
            _ => None,
        },
        _ => None,
    };
    let is_column = |name: &str| def.columns.iter().any(|c| c.name == name);
    // `findTargetlistEntrySQL92` then `...SQL99`: a position, an output
    // name, else an equal expression, else a new resjunk entry.
    let find = |key: &Node,
                group: bool,
                targets: &mut Vec<(Node, Option<String>)>,
                texts: &mut Vec<String>|
     -> Option<usize> {
        if let Some(N::AConst(c)) = key.node.as_ref() {
            return match c.val.as_ref() {
                Some(Val::Ival(i)) => {
                    let i = usize::try_from(i.ival).ok()?;
                    (1..=visible).contains(&i).then(|| i - 1)
                }
                _ => None,
            };
        }
        if let Some(name) = bare_name(key) {
            // GROUP BY prefers the input column; ORDER BY the output name.
            if !(group && is_column(&name)) {
                let named: Vec<usize> = (0..visible)
                    .filter(|&i| targets[i].1.as_deref() == Some(name.as_str()))
                    .collect();
                match named.as_slice() {
                    [i] => return Some(*i),
                    [] => {}
                    _ => return None,
                }
                if !is_column(&name) {
                    return None;
                }
            }
        }
        let text = print(key, true)?;
        if let Some(i) = texts.iter().position(|t| *t == text) {
            return Some(i);
        }
        targets.push((key.clone(), None));
        texts.push(text);
        Some(targets.len() - 1)
    };
    for key in &sort_nodes {
        find(key, false, &mut targets, &mut texts)?;
    }
    let mut grouped: Vec<usize> = Vec::new();
    for key in &s.group_clause {
        let i = find(key, true, &mut targets, &mut texts)?;
        if !grouped.contains(&i) {
            grouped.push(i);
        }
    }
    let is_ref = |n: &Node| matches!(n.node.as_ref(), Some(N::ColumnRef(_)));
    let group_exprs: Vec<&String> = grouped
        .iter()
        .filter(|&&i| !is_ref(&targets[i].0))
        .map(|&i| &texts[i])
        .collect();
    let mut entries = Vec::new();
    for (i, (n, _)) in targets.iter().enumerate() {
        let kind = if is_ref(n) {
            AggEntryKind::Column
        } else if grouped.contains(&i) {
            AggEntryKind::GroupRef
        } else {
            // An expression over a grouping expression references it
            // inside: not modelled.
            if group_exprs.iter().any(|g| texts[i].contains(g.as_str())) {
                return None;
            }
            AggEntryKind::Computed
        };
        entries.push(AggEntry {
            kind,
            unqualified: texts[i].clone(),
            prefixed: print(n, false)?,
        });
    }
    let group_keys = grouped
        .iter()
        .map(|&i| (entries[i].unqualified.clone(), entries[i].prefixed.clone()))
        .collect();
    // `make_group_input_target`: the grouping entries in target-list
    // order, then each column the other entries and the HAVING read.
    let group_input = (|| {
        let mut out: Vec<String> = Vec::new();
        for (i, (n, _)) in targets.iter().enumerate().take(entries.len()) {
            if grouped.contains(&i) {
                out.push(printed(n, true, false)?);
            }
        }
        let mut rest: Vec<Node> = (0..targets.len())
            .filter(|i| !grouped.contains(i))
            .map(|i| targets[i].0.clone())
            .collect();
        rest.extend(s.having_clause.as_deref().cloned());
        let mut columns: Vec<String> = Vec::new();
        for mut n in rest {
            crate::walk_expr(&mut n, &mut |x| {
                if let Some(N::ColumnRef(c)) = x.node.as_ref() {
                    if let Some(N::String(s)) = c.fields.last().and_then(|f| f.node.as_ref()) {
                        columns.push(s.sval.clone());
                    }
                }
                Ok(())
            })
            .ok()?;
        }
        for c in columns {
            if !is_column(&c) {
                return None;
            }
            let c = q(&c);
            if !out.contains(&c) {
                out.push(c);
            }
        }
        Some(out)
    })();
    let scan_output = if group_exprs.is_empty() {
        None
    } else {
        Some(group_input.clone()?)
    };
    Some(VerboseAgg {
        scan,
        entries,
        group_keys,
        scan_output,
        group_input,
    })
}

/// The column of a WHERE conjunct `<column> = <constant>`, the shape that
/// joins a column's equivalence class to a constant (RP-1065): its right
/// side reads no column and holds no subquery.
fn column_equals_constant(part: &Node) -> Option<&pg_query::protobuf::ColumnRef> {
    let Some(N::AExpr(a)) = part.node.as_ref() else {
        return None;
    };
    let is_eq = a.kind() == pg_query::protobuf::AExprKind::AexprOp
        && matches!(
            a.name.as_slice(),
            [n] if matches!(n.node.as_ref(), Some(N::String(s)) if s.sval == "=")
        );
    let Some(N::ColumnRef(c)) = a.lexpr.as_deref()?.node.as_ref() else {
        return None;
    };
    let mut constant = true;
    let mut copy = a.rexpr.as_deref()?.clone();
    crate::walk_expr(&mut copy, &mut |n| {
        if matches!(n.node.as_ref(), Some(N::ColumnRef(_) | N::SubLink(_))) {
            constant = false;
        }
        Ok(())
    })
    .ok()?;
    (is_eq && constant).then_some(c)
}

/// `constant = column` with its operands swapped, `column = constant`:
/// the clause `generate_base_implied_equalities_const` rebuilds for each
/// member of a class with more than the column and its constant
/// (RP-1137). `None` for any other clause.
fn commuted_constant_equality(part: &Node) -> Option<Node> {
    let Some(N::AExpr(a)) = part.node.as_ref() else {
        return None;
    };
    if !matches!(a.rexpr.as_deref()?.node.as_ref(), Some(N::ColumnRef(_))) {
        return None;
    }
    let mut swapped = a.clone();
    std::mem::swap(&mut swapped.lexpr, &mut swapped.rexpr);
    let node = Node {
        node: Some(N::AExpr(swapped)),
    };
    column_equals_constant(&node)?;
    Some(node)
}

/// One relation of a two-relation join under `EXPLAIN VERBOSE` (RP-966).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct VerboseRel {
    /// The relation as the node names it: `public.e`, `public.e e2`.
    pub relation: String,
    /// The relation as the plain plan names it: `e`, `e e2`.
    pub plain: String,
    /// Every column, prefixed: a scan's physical target list
    /// (`use_physical_tlist`).
    pub columns: Vec<String>,
    /// The columns the join needs from it, prefixed, in the order its
    /// `reltarget` collects them (`build_base_rel_tlists`, then the join
    /// clauses): what a scan under a Hash returns (`CP_SMALL_TLIST`).
    pub needed: Vec<String>,
    /// The name its columns are prefixed with: the alias, else the table.
    pub refname: String,
    /// Each WHERE conjunct over this relation alone, as the plain plan
    /// prints its scan's `Filter` and as VERBOSE prints it, prefixed.
    pub quals: Vec<(String, String)>,
    /// Each ON comparison as the plain plan prints it when this relation's
    /// scan evaluates it as a `Filter` (its own column bare, the other
    /// side's prefixed), and as VERBOSE prints it, both prefixed.
    pub join_quals: Vec<(String, String)>,
    /// A one-column PRIMARY KEY's index name and its column, prefixed:
    /// an Index Only Scan of it returns the index's target list
    /// (`indextlist`), not the table's.
    pub pkey: Option<(String, String)>,
    /// Each equality an inner join's equivalence class gives this
    /// relation's ON key from a WHERE constant on the other relation's
    /// key (`generate_base_implied_equalities_const`, RP-1065), or an
    /// outer join gives its nullable side's from its preserved side's
    /// (`reconsider_outer_join_clauses`, RP-1149), as the
    /// plain plan prints it (`(a = 3)`) and as VERBOSE does (`(k.a = 3)`).
    pub class_quals: Vec<(String, String)>,
}

/// `EXPLAIN VERBOSE` of a SELECT joining two relations on an ON of
/// column comparisons, with a WHERE whose every conjunct reads one
/// relation (RP-966): each relation's lists, and
/// the join's target list, prefixed (`show_plan_tlist`'s `useprefix`
/// holds with two relations in the range table).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct VerboseJoin {
    pub rels: [VerboseRel; 2],
    pub output: Vec<String>,
    /// Every ON clause is an equality (a hash join's keys); otherwise
    /// some are other comparisons, which only a nested loop serves.
    pub all_equal: bool,
    /// The ON holds both: a hash or merge join keys on its equalities and
    /// checks the other comparisons as its `Join Filter` (RP-1240).
    pub on_filter: bool,
    /// The WHERE holds a comparison of a column of each relation, which
    /// the join evaluates as its `Join Filter`.
    pub join_filter: bool,
    /// A cross-relation WHERE conjunct is not a comparison of two columns,
    /// so no `join_quals` entry can prefix it as an inner scan's `Filter`.
    pub unprinted_filter: bool,
    /// An ON clause compares an expression rather than two columns: only
    /// a hash join, whose `Hash Cond` prints it, is printed (RP-966).
    pub expr_on: bool,
    /// An ON equality compares an expression: one side of a merge join
    /// sorts by it, as no side does for a join filter's (RP-1240).
    pub expr_key: bool,
    /// The ORDER BY's keys as a `Sort Key` prints them, prefixed: `k.a`,
    /// `e.b DESC`. A key the target list lacks is a resjunk entry at the
    /// end of `output` (`findTargetlistEntrySQL92`).
    pub sort_keys: Vec<String>,
    /// The query has a LIMIT or an OFFSET: a `Limit` node tops the plan.
    pub limit: bool,
    /// A RIGHT join: only its nested loop is printed from here (RP-1317),
    /// its hash and merge joins from [`VerboseChain`].
    pub right: bool,
}

/// [`VerboseJoin`] for `SELECT <columns or *> FROM a [LEFT | RIGHT] JOIN b
/// ON a.x = b.y [AND ...]`; `None` for any other shape.
pub fn explain_verbose_join(
    s: &pg_query::protobuf::SelectStmt,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
) -> Option<VerboseJoin> {
    if !s.group_clause.is_empty()
        || s.having_clause.is_some()
        || !s.distinct_clause.is_empty()
        || !s.window_clause.is_empty()
        || !s.locking_clause.is_empty()
        || s.with_clause.is_some()
    {
        return None;
    }
    let [item] = s.from_clause.as_slice() else {
        return None;
    };
    let Some(N::JoinExpr(j)) = item.node.as_ref() else {
        return None;
    };
    if j.is_natural || !j.using_clause.is_empty() || j.alias.is_some() {
        return None;
    }
    let jt = pg_query::protobuf::JoinType::try_from(j.jointype).ok()?;
    // A FULL join with no WHERE (RP-1297): its ON restricts neither side,
    // and a WHERE could reduce it (`reduce_outer_joins`).
    let full = jt == pg_query::protobuf::JoinType::JoinFull && s.where_clause.is_none();
    let right = jt == pg_query::protobuf::JoinType::JoinRight;
    if !full
        && !right
        && !matches!(
            jt,
            pg_query::protobuf::JoinType::JoinInner | pg_query::protobuf::JoinType::JoinLeft
        )
    {
        return None;
    }
    let side = |n: &Option<Box<Node>>| -> Option<(String, TableDef, Option<String>)> {
        let Some(N::RangeVar(rv)) = n.as_deref()?.node.as_ref() else {
            return None;
        };
        let def = lookup(&rv.relname)?;
        let alias = rv.alias.as_ref().map(|a| a.aliasname.clone());
        let refname = alias
            .clone()
            .unwrap_or_else(|| crate::schemas::split_key(&def.name).1);
        Some((refname, def, alias))
    };
    let sides = [side(&j.larg)?, side(&j.rarg)?];
    if sides[0].0 == sides[1].0 {
        return None;
    }
    // A column reference's relation and column, by name.
    let resolve = |c: &pg_query::protobuf::ColumnRef| -> Option<(usize, String)> {
        let names: Vec<&str> = c
            .fields
            .iter()
            .map(|f| match f.node.as_ref() {
                Some(N::String(s)) => Some(s.sval.as_str()),
                _ => None,
            })
            .collect::<Option<_>>()?;
        let has = |i: usize, col: &str| sides[i].1.columns.iter().any(|c| c.name == col);
        match names.as_slice() {
            [rel, col] => {
                let i = sides.iter().position(|s| s.0 == *rel)?;
                has(i, col).then(|| (i, col.to_string()))
            }
            [col] => match (has(0, col), has(1, col)) {
                (true, false) => Some((0, col.to_string())),
                (false, true) => Some((1, col.to_string())),
                _ => None,
            },
            _ => None,
        }
    };
    let mut needed: [Vec<String>; 2] = [Vec::new(), Vec::new()];
    let mut join_quals: [Vec<(String, String)>; 2] = [Vec::new(), Vec::new()];
    let mut need = |i: usize, col: &str| {
        if !needed[i].iter().any(|c| c == col) {
            needed[i].push(col.to_string());
        }
    };
    let mut output = Vec::new();
    let pre = |i: usize, col: &str| format!("{}.{}", q(&sides[i].0), q(col));
    for t in &s.target_list {
        let Some(N::ResTarget(rt)) = t.node.as_ref() else {
            return None;
        };
        let Some(N::ColumnRef(c)) = rt.val.as_deref()?.node.as_ref() else {
            return None;
        };
        let last_star = c
            .fields
            .last()
            .is_some_and(|f| matches!(f.node.as_ref(), Some(N::AStar(_))));
        if last_star {
            let which: Vec<usize> = match c.fields.as_slice() {
                [_] => vec![0, 1],
                [rel, _] => match rel.node.as_ref() {
                    Some(N::String(s)) => vec![sides.iter().position(|x| x.0 == s.sval)?],
                    _ => return None,
                },
                _ => return None,
            };
            for i in which {
                for col in &sides[i].1.columns {
                    output.push(pre(i, &col.name));
                    need(i, &col.name);
                }
            }
            continue;
        }
        let (i, col) = resolve(c)?;
        output.push(pre(i, &col));
        need(i, &col);
    }
    // The ORDER BY: each key a column of one side, which the plan's Sort
    // prints prefixed; one the target list lacks is a resjunk entry that
    // every node above the join's inputs returns too (RP-966).
    let mut sort_keys = Vec::new();
    for item in &s.sort_clause {
        let Some(N::SortBy(sb)) = item.node.as_ref() else {
            return None;
        };
        let Some(N::ColumnRef(c)) = sb.node.as_deref()?.node.as_ref() else {
            return None;
        };
        let (i, col) = resolve(c)?;
        use pg_query::protobuf::{SortByDir, SortByNulls};
        if !matches!(
            SortByNulls::try_from(sb.sortby_nulls).ok()?,
            SortByNulls::SortbyNullsDefault | SortByNulls::Undefined
        ) || !sb.use_op.is_empty()
        {
            return None;
        }
        let dir = match SortByDir::try_from(sb.sortby_dir).ok()? {
            SortByDir::SortbyDefault | SortByDir::SortbyAsc | SortByDir::Undefined => "",
            SortByDir::SortbyDesc => " DESC",
            SortByDir::SortbyUsing => return None,
        };
        let key = pre(i, &col);
        if !output.contains(&key) {
            output.push(key.clone());
        }
        need(i, &col);
        // A column's declared collation, as the plain plan's key names it
        // (RP-1820).
        let collation = sides[i]
            .1
            .columns
            .iter()
            .find(|c| c.name == col)
            .and_then(crate::collation::column_collation)
            .map(|c| c.trim_matches('"').to_string())
            .filter(|c| c != "default")
            .map(|c| format!(" COLLATE {}", q(&c)))
            .unwrap_or_default();
        sort_keys.push(format!("{key}{collation}{dir}"));
    }
    let limit = s.limit_count.is_some() || s.limit_offset.is_some();
    if limit
        && pg_query::protobuf::LimitOption::try_from(s.limit_option).ok()
            == Some(pg_query::protobuf::LimitOption::WithTies)
    {
        return None;
    }
    // A conjunct over one relation as its scan's `Filter` prints it: bare
    // in the plain plan, prefixed under VERBOSE.
    let none_lookup = |_: &str| None;
    let none_views = |_: &str| None;
    let cat = Catalog {
        lookup: &none_lookup,
        view_sql: &none_views,
        functions: &crate::ruleutils::installed_functions,
    };
    let print = |part: &Node, i: usize, unqualified: bool| -> Option<String> {
        let (refname, def, _) = &sides[i];
        let mut p = Printer::new(&cat, 0);
        p.unqualified = unqualified;
        p.fold_consts = true;
        p.pretty_indent = false;
        p.scopes.push(vec![Rte {
            collations: def_collations(def),
            refname: refname.clone(),
            name: refname.clone(),
            columns: def
                .columns
                .iter()
                .map(|c| (c.name.clone(), base_type(&c.pg_type)))
                .collect(),
            qualified_only: false,
            ..Default::default()
        }]);
        p.expr(part)?;
        Some(p.buf)
    };
    let mut on_restrictions: Vec<std::borrow::Cow<Node>> = Vec::new();
    // The ON: equalities between a column of each side.
    let mut parts = Vec::new();
    let mut all_equal = true;
    let mut any_equal = false;
    let mut expr_on = false;
    let mut expr_key = false;
    // Each ON equality of a column of each side: an equivalence class.
    let mut on_equalities: Vec<((usize, String), (usize, String))> = Vec::new();
    and_clauses(j.quals.as_deref()?, &mut parts);
    for part in &parts {
        let part: &Node = part;
        // A conjunct of an inner ON over one relation restricts that
        // relation alone, as a WHERE conjunct does (`distribute_qual_to_rels`
        // pushes it to the base relation): its scan's `Filter`.
        if jt == pg_query::protobuf::JoinType::JoinInner {
            if let (Some(_), None) | (None, Some(_)) = (print(part, 0, true), print(part, 1, true))
            {
                on_restrictions.push(std::borrow::Cow::Borrowed(part));
                continue;
            }
        }
        let Some(N::AExpr(a)) = part.node.as_ref() else {
            return None;
        };
        let op = a.name.iter().find_map(|n| match n.node.as_ref() {
            Some(N::String(s)) => Some(s.sval.as_str()),
            _ => None,
        });
        if a.kind() != pg_query::protobuf::AExprKind::AexprOp
            || !matches!(op, Some("=" | "<" | ">" | "<=" | ">=" | "<>"))
        {
            return None;
        }
        all_equal &= op == Some("=");
        any_equal |= op == Some("=");
        let col = |n: &Option<Box<Node>>| match n.as_deref()?.node.as_ref() {
            Some(N::ColumnRef(c)) => resolve(c),
            _ => None,
        };
        let (Some((li, lc)), Some((ri, rc))) = (col(&a.lexpr), col(&a.rexpr)) else {
            // An expression of one relation compared with an expression
            // of the other (`e.a = k.a + 1`): its columns are needed
            // below the join, which prints the clause itself as its
            // `Hash Cond`, already prefixed (RP-966).
            let mut rels = [None, None];
            for (slot, n) in rels.iter_mut().zip([&a.lexpr, &a.rexpr]) {
                let mut refs = Vec::new();
                let mut other = false;
                let mut copy = n.as_deref()?.clone();
                crate::walk_expr(&mut copy, &mut |n| {
                    match n.node.as_ref() {
                        Some(N::ColumnRef(c)) => refs.push(c.clone()),
                        Some(N::SubLink(_)) => other = true,
                        _ => {}
                    }
                    Ok(())
                })
                .ok()?;
                if other {
                    return None;
                }
                let refs: Vec<(usize, String)> =
                    refs.iter().map(&resolve).collect::<Option<_>>()?;
                let i = refs.first()?.0;
                if refs.iter().any(|r| r.0 != i) {
                    return None;
                }
                *slot = Some((i, refs));
            }
            let [Some((li, lrefs)), Some((ri, rrefs))] = rels else {
                return None;
            };
            if li == ri {
                return None;
            }
            for (i, c) in lrefs.iter().chain(&rrefs) {
                need(*i, c);
            }
            expr_on = true;
            expr_key |= op == Some("=");
            continue;
        };
        if li == ri {
            return None;
        }
        let op = op.unwrap_or_default();
        let side_text = |i: usize, c: &str, own: usize| {
            if i == own {
                q(c)
            } else {
                format!("{}.{}", q(&sides[i].0), q(c))
            }
        };
        let full = format!(
            "({}.{} {op} {}.{})",
            q(&sides[li].0),
            q(&lc),
            q(&sides[ri].0),
            q(&rc)
        );
        for own in [0usize, 1] {
            let plain = format!(
                "({} {op} {})",
                side_text(li, &lc, own),
                side_text(ri, &rc, own)
            );
            join_quals[own].push((plain, full.clone()));
        }
        if op == "=" {
            on_equalities.push(((li, lc.clone()), (ri, rc.clone())));
        }
        need(li, &lc);
        need(ri, &rc);
    }
    // The WHERE: each conjunct a restriction of one relation, which its
    // scan evaluates as its `Filter`; its columns are not needed above.
    let mut quals: [Vec<(String, String)>; 2] = [Vec::new(), Vec::new()];
    let mut class_quals: [Vec<(String, String)>; 2] = [Vec::new(), Vec::new()];
    let mut join_filter = false;
    let mut unprinted_filter = false;
    {
        // An inner ON's restrictions first: `deconstruct_recurse`
        // distributes a join's quals before its FromExpr's WHERE.
        let mut parts = on_restrictions;
        if let Some(w) = s.where_clause.as_deref() {
            and_clauses(w, &mut parts);
        }
        for part in &parts {
            let part: &Node = part;
            let i = match (print(part, 0, true), print(part, 1, true)) {
                (Some(_), None) => 0,
                (None, Some(_)) => 1,
                (None, None) => {
                    // A comparison of a column of each relation: the
                    // join's `Join Filter`, its columns needed above.
                    let Some(N::AExpr(a)) = part.node.as_ref() else {
                        return None;
                    };
                    if a.kind() != pg_query::protobuf::AExprKind::AexprOp {
                        return None;
                    }
                    let col = |n: &Option<Box<Node>>| match n.as_deref()?.node.as_ref() {
                        Some(N::ColumnRef(c)) => resolve(c),
                        _ => None,
                    };
                    let (Some((li, lc)), Some((ri, rc))) = (col(&a.lexpr), col(&a.rexpr)) else {
                        // An expression of one relation compared with the
                        // other's (`length(e.b) < k.a`): its columns are
                        // needed above, and its text is printed already
                        // prefixed or as an `Index Cond` (RP-966).
                        let mut refs = Vec::new();
                        let mut subquery = false;
                        let mut copy = part.clone();
                        crate::walk_expr(&mut copy, &mut |n| {
                            match n.node.as_ref() {
                                Some(N::ColumnRef(c)) => refs.push(c.clone()),
                                Some(N::SubLink(_)) => subquery = true,
                                _ => {}
                            }
                            Ok(())
                        })
                        .ok()?;
                        if subquery {
                            return None;
                        }
                        let refs: Vec<(usize, String)> =
                            refs.iter().map(&resolve).collect::<Option<_>>()?;
                        if !refs.iter().any(|r| r.0 == 0) || !refs.iter().any(|r| r.0 == 1) {
                            return None;
                        }
                        for (i, c) in &refs {
                            need(*i, c);
                        }
                        // A parameterised inner scan evaluates it as its
                        // `Filter`: its own columns bare in the plain
                        // plan, every column prefixed under VERBOSE.
                        let both = |bare: Option<&String>| -> Option<String> {
                            let mut p = Printer::new(&cat, 0);
                            p.fold_consts = true;
                            p.pretty_indent = false;
                            p.bare_rel = bare.cloned();
                            p.scopes.push(
                                sides
                                    .iter()
                                    .map(|(refname, def, _)| Rte {
                                        refname: refname.clone(),
                                        name: refname.clone(),
                                        columns: def
                                            .columns
                                            .iter()
                                            .map(|c| (c.name.clone(), base_type(&c.pg_type)))
                                            .collect(),
                                        qualified_only: false,
                                        ..Default::default()
                                    })
                                    .collect(),
                            );
                            p.expr(part)?;
                            Some(p.buf)
                        };
                        if let Some(full) = both(None) {
                            for own in [0usize, 1] {
                                if let Some(plain) = both(Some(&sides[own].0)) {
                                    join_quals[own].push((plain, full.clone()));
                                }
                            }
                        }
                        join_filter = true;
                        unprinted_filter = true;
                        continue;
                    };
                    if li == ri {
                        return None;
                    }
                    // A parameterised inner scan evaluates it as its
                    // `Filter`, as it does an ON comparison (RP-966).
                    let op = a.name.iter().find_map(|n| match n.node.as_ref() {
                        Some(N::String(s)) => Some(s.sval.as_str()),
                        _ => None,
                    });
                    if let Some(op @ ("=" | "<" | ">" | "<=" | ">=" | "<>")) = op {
                        let side_text = |i: usize, c: &str, own: usize| {
                            if i == own {
                                q(c)
                            } else {
                                format!("{}.{}", q(&sides[i].0), q(c))
                            }
                        };
                        let full = format!(
                            "({}.{} {op} {}.{})",
                            q(&sides[li].0),
                            q(&lc),
                            q(&sides[ri].0),
                            q(&rc)
                        );
                        for own in [0usize, 1] {
                            let plain = format!(
                                "({} {op} {})",
                                side_text(li, &lc, own),
                                side_text(ri, &rc, own)
                            );
                            join_quals[own].push((plain, full.clone()));
                        }
                    }
                    need(li, &lc);
                    need(ri, &rc);
                    join_filter = true;
                    continue;
                }
                _ => return None,
            };
            // `<constant> = <ON key>` is rebuilt with the key on the left,
            // as every member's equality in the class (RP-1137).
            let commuted = (jt == pg_query::protobuf::JoinType::JoinInner)
                .then(|| commuted_constant_equality(part))
                .flatten()
                .filter(|c| {
                    column_equals_constant(c)
                        .and_then(resolve)
                        .is_some_and(|k| on_equalities.iter().any(|(x, y)| *x == k || *y == k))
                });
            let part: &Node = commuted.as_ref().unwrap_or(part);
            let plain = print(part, i, true)?;
            // `<ON key> = <constant>` joins the ON's equivalence class
            // over an inner join, which then gives the other side's key
            // the same equality (RP-1065).
            // Over an outer join only the preserved side's key carries its
            // constant, to the nullable side's
            // (`reconsider_outer_join_clauses`, RP-1149); its own
            // equality stays as written.
            let carries = |i: usize| match jt {
                pg_query::protobuf::JoinType::JoinInner => true,
                pg_query::protobuf::JoinType::JoinLeft => i == 0,
                pg_query::protobuf::JoinType::JoinRight => i == 1,
                _ => false,
            };
            let keyed = commuted_constant_equality(part);
            let keyed: &Node = keyed.as_ref().unwrap_or(part);
            if carries(i) {
                if let Some((ki, kc)) = column_equals_constant(keyed).and_then(resolve) {
                    let text = print(keyed, i, true)?;
                    // The key bare, or a varchar's cast to text.
                    let forms = [("", ""), ("(", ")::text")];
                    let found = forms.iter().find_map(|(open, cast)| {
                        let rest = text.strip_prefix(&format!("({open}{}{cast} = ", q(&kc)))?;
                        Some((open, cast, rest))
                    });
                    if let Some((open, cast, rest)) = found {
                        for (x, y) in &on_equalities {
                            let other = if *x == (ki, kc.clone()) {
                                y
                            } else if *y == (ki, kc.clone()) {
                                x
                            } else {
                                continue;
                            };
                            let col = q(&other.1);
                            let rel = q(&sides[other.0].0);
                            class_quals[other.0].push((
                                format!("({open}{col}{cast} = {rest}"),
                                format!("({open}{rel}.{col}{cast} = {rest}"),
                            ));
                        }
                    }
                }
            }
            quals[i].push((plain, print(part, i, false)?));
        }
    }
    let rel = |i: usize| {
        let (refname, def, alias) = &sides[i];
        VerboseRel {
            quals: quals[i].clone(),
            join_quals: join_quals[i].clone(),
            class_quals: class_quals[i].clone(),
            ..verbose_rel(refname, def, alias, &needed[i])
        }
    };
    Some(VerboseJoin {
        rels: [rel(0), rel(1)],
        output,
        all_equal,
        on_filter: any_equal && !all_equal,
        join_filter,
        unprinted_filter,
        expr_on,
        expr_key,
        sort_keys,
        limit,
        right,
    })
}

/// A relation of a verbose join with no restrictions: its names, its
/// physical target list, the `needed` columns (bare names) prefixed, and
/// its one-column PRIMARY KEY's index.
fn verbose_rel(
    refname: &str,
    def: &TableDef,
    alias: &Option<String>,
    needed: &[String],
) -> VerboseRel {
    let (schema, bare) = crate::schemas::split_key(&def.name);
    let suffix = alias
        .as_ref()
        .map(|a| format!(" {}", q(a)))
        .unwrap_or_default();
    VerboseRel {
        relation: format!("{}.{}{suffix}", q(&schema), q(&bare)),
        plain: format!("{}{suffix}", q(&bare)),
        columns: def
            .columns
            .iter()
            .map(|c| format!("{}.{}", q(refname), q(&c.name)))
            .collect(),
        needed: needed
            .iter()
            .map(|c| format!("{}.{}", q(refname), q(c)))
            .collect(),
        refname: q(refname),
        pkey: match def
            .columns
            .iter()
            .filter(|c| c.pk)
            .collect::<Vec<_>>()
            .as_slice()
        {
            [c] => Some((
                q(&def
                    .extra
                    .get_str("pk_name")
                    .map(str::to_string)
                    .unwrap_or_else(|_| format!("{bare}_pkey"))),
                format!("{}.{}", q(refname), q(&c.name)),
            )),
            _ => None,
        },
        ..Default::default()
    }
}

/// `EXPLAIN VERBOSE` of a SELECT joining a relation to an inner join of
/// two relations nested on its right: `s LEFT JOIN (e JOIN k ON ...) ON
/// true` (RP-1121). The nested join's quals are a two-relation join's,
/// so its nodes print as [`VerboseJoin`]'s do; above it, every node
/// prints its target list too.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct VerboseNestedJoin {
    /// The relation joined to the pair: its `needed` is its `reltarget`
    /// (the target list's columns, then the outer ON's), which a scan
    /// under a Hash or a Materialize returns (`CP_SMALL_TLIST`).
    pub rel: VerboseRel,
    /// The nested pair, as a two-relation join. Each relation's `needed`
    /// is its `reltarget` (the target list's columns, then the pair's ON's,
    /// then the outer ON's: `deconstruct_recurse` distributes a lower
    /// join's quals first), and `output` is the pair's join-relation target
    /// list (`build_joinrel_tlist`): each relation's columns still needed
    /// above the pair, the relations in FROM order (`make_join_rel(rel1,
    /// rel2)` of the pair's own join search).
    pub pair: VerboseJoin,
    /// The query's target list, prefixed.
    pub output: Vec<String>,
    /// The outer join is a LEFT JOIN, the relation its preserved side;
    /// otherwise an inner join, its ON `true`.
    pub left: bool,
}

/// [`VerboseNestedJoin`] for `SELECT <columns or *> FROM a [LEFT] JOIN (b
/// JOIN c ON ...) ON <true, or column equalities of a with b or c>`;
/// `None` for any other shape.
pub fn explain_verbose_nested_join(
    s: &pg_query::protobuf::SelectStmt,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
) -> Option<VerboseNestedJoin> {
    use pg_query::protobuf::JoinType;
    if !s.group_clause.is_empty()
        || s.having_clause.is_some()
        || !s.distinct_clause.is_empty()
        || !s.window_clause.is_empty()
        || !s.locking_clause.is_empty()
        || s.with_clause.is_some()
        || s.where_clause.is_some()
        || !s.sort_clause.is_empty()
        || s.limit_count.is_some()
        || s.limit_offset.is_some()
    {
        return None;
    }
    let [item] = s.from_clause.as_slice() else {
        return None;
    };
    let plain_join = |n: &Node| -> Option<(pg_query::protobuf::JoinExpr, JoinType)> {
        let Some(N::JoinExpr(j)) = n.node.as_ref() else {
            return None;
        };
        if j.is_natural || !j.using_clause.is_empty() || j.alias.is_some() {
            return None;
        }
        Some(((**j).clone(), JoinType::try_from(j.jointype).ok()?))
    };
    let (j, jt) = plain_join(item)?;
    let left = match jt {
        JoinType::JoinLeft => true,
        JoinType::JoinInner => false,
        _ => return None,
    };
    let (p, pt) = plain_join(j.rarg.as_deref()?)?;
    if pt != JoinType::JoinInner {
        return None;
    }
    let side = |n: &Option<Box<Node>>| -> Option<(String, TableDef, Option<String>)> {
        let Some(N::RangeVar(rv)) = n.as_deref()?.node.as_ref() else {
            return None;
        };
        let def = lookup(&rv.relname)?;
        let alias = rv.alias.as_ref().map(|a| a.aliasname.clone());
        let refname = alias
            .clone()
            .unwrap_or_else(|| crate::schemas::split_key(&def.name).1);
        Some((refname, def, alias))
    };
    let sides = [side(&j.larg)?, side(&p.larg)?, side(&p.rarg)?];
    if sides[0].0 == sides[1].0 || sides[0].0 == sides[2].0 || sides[1].0 == sides[2].0 {
        return None;
    }
    let has = |i: usize, col: &str| sides[i].1.columns.iter().any(|c| c.name == col);
    let resolve = |c: &pg_query::protobuf::ColumnRef| -> Option<(usize, String)> {
        let names: Vec<&str> = c
            .fields
            .iter()
            .map(|f| match f.node.as_ref() {
                Some(N::String(s)) => Some(s.sval.as_str()),
                _ => None,
            })
            .collect::<Option<_>>()?;
        match names.as_slice() {
            [rel, col] => {
                let i = sides.iter().position(|s| s.0 == *rel)?;
                has(i, col).then(|| (i, col.to_string()))
            }
            [col] => {
                let mut hits = (0..3).filter(|&i| has(i, col));
                let i = hits.next()?;
                hits.next().is_none().then(|| (i, col.to_string()))
            }
            _ => None,
        }
    };
    // The target list, `*` expanded in FROM order.
    let mut outputs: Vec<(usize, String)> = Vec::new();
    for t in &s.target_list {
        let Some(N::ResTarget(rt)) = t.node.as_ref() else {
            return None;
        };
        let Some(N::ColumnRef(c)) = rt.val.as_deref()?.node.as_ref() else {
            return None;
        };
        let star = c
            .fields
            .last()
            .is_some_and(|f| matches!(f.node.as_ref(), Some(N::AStar(_))));
        if !star {
            outputs.push(resolve(c)?);
            continue;
        }
        let which: Vec<usize> = match c.fields.as_slice() {
            [_] => vec![0, 1, 2],
            [rel, _] => match rel.node.as_ref() {
                Some(N::String(s)) => vec![sides.iter().position(|x| x.0 == s.sval)?],
                _ => return None,
            },
            _ => return None,
        };
        for i in which {
            outputs.extend(sides[i].1.columns.iter().map(|c| (i, c.name.clone())));
        }
    }
    // The outer ON: `true`, or (a LEFT JOIN's) equalities of a column of
    // the relation with one of the pair's, whose columns it reads after
    // the pair's ON (`deconstruct_recurse` distributes the lower join's
    // quals first).
    let on = j.quals.as_deref()?;
    let mut on_cols: Vec<(usize, String)> = Vec::new();
    let on_true = matches!(
        on.node.as_ref(),
        Some(N::AConst(c)) if matches!(c.val.as_ref(), Some(Val::Boolval(b)) if b.boolval)
    );
    if !on_true {
        if !left {
            return None;
        }
        let mut parts = Vec::new();
        and_clauses(on, &mut parts);
        for part in &parts {
            let Some(N::AExpr(a)) = part.node.as_ref() else {
                return None;
            };
            let op = a.name.iter().find_map(|n| match n.node.as_ref() {
                Some(N::String(s)) => Some(s.sval.as_str()),
                _ => None,
            });
            if a.kind() != pg_query::protobuf::AExprKind::AexprOp || op != Some("=") {
                return None;
            }
            let col = |n: &Option<Box<Node>>| match n.as_deref()?.node.as_ref() {
                Some(N::ColumnRef(c)) => resolve(c),
                _ => None,
            };
            let (l, r) = (col(&a.lexpr)?, col(&a.rexpr)?);
            if (l.0 == 0) == (r.0 == 0) {
                return None;
            }
            on_cols.extend([l, r]);
        }
    }
    // The pair as a two-relation SELECT of the target list's columns it
    // holds: its relations' `reltarget`s begin as the query's do.
    let column = |i: usize, c: &str| Node {
        node: Some(N::ColumnRef(pg_query::protobuf::ColumnRef {
            fields: [sides[i].0.as_str(), c]
                .iter()
                .map(|f| Node {
                    node: Some(N::String(pg_query::protobuf::String {
                        sval: f.to_string(),
                    })),
                })
                .collect(),
            location: -1,
        })),
    };
    let pair_select = pg_query::protobuf::SelectStmt {
        target_list: outputs
            .iter()
            .filter(|(i, _)| *i != 0)
            .map(|(i, c)| Node {
                node: Some(N::ResTarget(Box::new(pg_query::protobuf::ResTarget {
                    val: Some(Box::new(column(*i, c))),
                    location: -1,
                    ..Default::default()
                }))),
            })
            .collect(),
        from_clause: vec![(*j.rarg.clone()?).clone()],
        ..Default::default()
    };
    let mut pair = explain_verbose_join(&pair_select, lookup)?;
    let pre = |i: usize, c: &str| format!("{}.{}", q(&sides[i].0), q(c));
    let above: Vec<String> = outputs
        .iter()
        .chain(&on_cols)
        .map(|(i, c)| pre(*i, c))
        .collect();
    for (r, i) in [(0usize, 1usize), (1, 2)] {
        for (_, c) in on_cols.iter().filter(|(x, _)| *x == i) {
            let col = pre(i, c);
            if !pair.rels[r].needed.contains(&col) {
                pair.rels[r].needed.push(col);
            }
        }
    }
    pair.output = pair
        .rels
        .iter()
        .flat_map(|r| r.needed.iter())
        .filter(|c| above.contains(c))
        .cloned()
        .collect();
    let mut needed: Vec<String> = Vec::new();
    for (_, c) in outputs.iter().chain(&on_cols).filter(|(i, _)| *i == 0) {
        if !needed.contains(c) {
            needed.push(c.clone());
        }
    }
    let (refname, def, alias) = &sides[0];
    Some(VerboseNestedJoin {
        rel: verbose_rel(refname, def, alias, &needed),
        pair,
        output: outputs.iter().map(|(i, c)| pre(*i, c)).collect(),
        left,
    })
}

#[cfg(test)]
mod out_parameter_function_tests {
    use super::*;

    #[test]
    fn a_record_of_out_parameters_in_from_prints_its_column_list() {
        // PostgreSQL 15.19 (RP-798): `pg_settings` is `SELECT * FROM
        // pg_show_all_settings() AS A`; ruleutils expands the star to the
        // OUT parameters and prints them as the alias's column list.
        let none_t = |_: &str| None;
        let none_v = |_: &str| None;
        let cat = Catalog {
            lookup: &none_t,
            view_sql: &none_v,
            functions: &crate::ruleutils::installed_functions,
        };
        let got = viewdef(
            "SELECT * FROM pg_show_all_settings() AS A(n, s)",
            None,
            &cat,
        )
        .unwrap();
        assert!(
            got.starts_with(" SELECT a.n,\n    a.s,\n    a.unit,"),
            "{got}"
        );
        assert!(
            got.ends_with(
                "FROM pg_show_all_settings() a(n, s, unit, category, short_desc, extra_desc, \
                 context, vartype, source, min_val, max_val, enumvals, boot_val, reset_val, \
                 sourcefile, sourceline, pending_restart);"
            ),
            "{got}"
        );
    }
}

/// One relation of a [`VerboseChain`] (RP-966).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ChainRel {
    /// The relation as the node names it: `public.e`, `public.e e2`.
    pub relation: String,
    /// The relation as the plain plan names it: `e`, `e e2`.
    pub plain: String,
    /// Every column, prefixed: a scan's physical target list.
    pub columns: Vec<String>,
    /// Its `reltarget`, prefixed, each with whether a join above any set
    /// of relations still needs it: the target list's columns first, then
    /// the ON clauses' in the order `deconstruct_jointree` distributes them.
    pub reltarget: Vec<(String, ChainNeed)>,
    /// Each WHERE conjunct over this relation alone, as the plain plan
    /// prints its scan's `Filter` and as VERBOSE prints it, prefixed.
    pub quals: Vec<(String, String)>,
    /// A one-column PRIMARY KEY's index name and its column, prefixed: an
    /// Index Only Scan of it returns the index's target list.
    pub pkey: Option<(String, String)>,
    /// The equality a WHERE constant's equivalence class gives this
    /// relation's member (RP-1065), plain and prefixed, as
    /// [`VerboseRel::class_quals`].
    pub class_quals: Vec<(String, String)>,
}

/// Why a column of a [`ChainRel`] is needed above a join (its
/// `attr_needed`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ChainNeed {
    /// The query's target list reads it.
    pub output: bool,
    /// The relations of its equivalence class
    /// (`generate_base_implied_equalities` adds its Vars with the class's
    /// relids), and of each outer join whose ON reads it (the join's
    /// `ojscope`, [`ChainOuter`]): it is needed above any join that does
    /// not hold all of them.
    pub ec_rels: Vec<usize>,
    /// The two relations of each inner ON clause that reads it: with a
    /// constant in its class it is needed above a join only while one of
    /// those clauses reaches outside it (`distribute_qual_to_rels` adds
    /// each clause's Vars with the clause's relids;
    /// `generate_base_implied_equalities_const` adds none).
    pub clause_rels: Vec<[usize; 2]>,
}

/// A LEFT or FULL JOIN of a [`VerboseChain`] as `make_outerjoininfo`
/// records it: the relations each side must hold where it is joined. Both
/// together are the `ojscope` its ON's columns are needed for.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ChainOuter {
    /// `min_lefthand`: the preserved side's (a FULL JOIN's left side's).
    pub left: Vec<usize>,
    /// `min_righthand`.
    pub right: Vec<usize>,
    pub full: bool,
}

/// `EXPLAIN VERBOSE` of a SELECT of columns over two or more relations
/// joined left-deep on ONs of column equalities, each join of the kind
/// `reduce_outer_joins` leaves it, with a WHERE whose every conjunct reads
/// one relation no outer join can null (RP-966).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct VerboseChain {
    /// The relations in the join tree's order, a RIGHT JOIN's sides
    /// swapped as `reduce_outer_joins_pass2` swaps them: the order the
    /// join search pairs them in, so a pair's target list is its lower
    /// relation's columns, then its higher one's (`build_joinrel_tlist`).
    pub rels: Vec<ChainRel>,
    pub output: Vec<String>,
    /// The joins still outer, the lower ones first.
    pub outer: Vec<ChainOuter>,
    /// A WHERE `<member> = <constant>` fixes the ON's one equivalence
    /// class (RP-1065): every join is a Nested Loop with no clause, each
    /// member's scan taking its `class_quals`.
    pub class_constant: bool,
}

/// [`VerboseChain`] for `SELECT <columns> FROM a JOIN b ON a.x = b.y
/// [JOIN c ON ...]`; `None` for any other shape. A pair's plan is
/// [`explain_verbose_join`]'s where that models it.
pub fn explain_verbose_chain(
    s: &pg_query::protobuf::SelectStmt,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
) -> Option<VerboseChain> {
    if !s.group_clause.is_empty()
        || s.having_clause.is_some()
        || !s.distinct_clause.is_empty()
        || !s.sort_clause.is_empty()
        || s.limit_count.is_some()
        || s.limit_offset.is_some()
        || !s.window_clause.is_empty()
    {
        return None;
    }
    use pg_query::protobuf::JoinType;
    // Each join of the kind `reduce_outer_joins` leaves it.
    let reduced = crate::joins::reduced_join_kinds(s, lookup);
    let [item] = reduced.from_clause.as_slice() else {
        return None;
    };
    // Unwind the left-deep chain: the leftmost relation, then each join's
    // kind, right side and ON, innermost join first.
    let mut joins: Vec<(JoinType, &pg_query::protobuf::RangeVar, &Node)> = Vec::new();
    let mut node: &Node = item;
    let first = loop {
        match node.node.as_ref() {
            Some(N::JoinExpr(j)) => {
                let kind = JoinType::try_from(j.jointype).ok()?;
                if j.is_natural
                    || !j.using_clause.is_empty()
                    || j.alias.is_some()
                    || !matches!(
                        kind,
                        JoinType::JoinInner
                            | JoinType::JoinLeft
                            | JoinType::JoinRight
                            | JoinType::JoinFull
                    )
                {
                    return None;
                }
                let Some(N::RangeVar(rv)) = j.rarg.as_deref()?.node.as_ref() else {
                    return None;
                };
                joins.push((kind, rv, j.quals.as_deref()?));
                node = j.larg.as_deref()?;
            }
            Some(N::RangeVar(rv)) => break rv,
            _ => return None,
        }
    };
    if joins.is_empty() {
        return None;
    }
    joins.reverse();
    // A RIGHT JOIN is the LEFT JOIN of its sides swapped, its relation
    // before the ones under it.
    let right_join = joins.iter().any(|(k, _, _)| *k == JoinType::JoinRight);
    if right_join && joins.len() > 2 {
        // A join relation of three of these is not always first built
        // from its lowest pair, as its target list's order supposes.
        return None;
    }
    let mut order_of: std::collections::VecDeque<&pg_query::protobuf::RangeVar> =
        std::collections::VecDeque::from([first]);
    for (kind, rv, _) in &joins {
        if *kind == JoinType::JoinRight {
            order_of.push_front(rv);
        } else {
            order_of.push_back(rv);
        }
    }
    let mut sides: Vec<(String, TableDef, Option<String>)> = Vec::new();
    for rv in order_of {
        if !rv.schemaname.is_empty() {
            return None;
        }
        let def = lookup(&rv.relname)?;
        let alias = rv.alias.as_ref().map(|a| a.aliasname.clone());
        let refname = alias
            .clone()
            .unwrap_or_else(|| crate::schemas::split_key(&def.name).1);
        if sides.iter().any(|s| s.0 == refname) {
            return None;
        }
        sides.push((refname, def, alias));
    }
    // Each relation as the statement wrote it, by its place in the tree.
    let place = |rv: &pg_query::protobuf::RangeVar| -> Option<usize> {
        let refname = match &rv.alias {
            Some(a) => a.aliasname.clone(),
            None => crate::schemas::split_key(&lookup(&rv.relname)?.name).1,
        };
        sides.iter().position(|s| s.0 == refname)
    };
    let n = sides.len();
    let resolve = |c: &pg_query::protobuf::ColumnRef| -> Option<(usize, String)> {
        let names: Vec<&str> = c
            .fields
            .iter()
            .map(|f| match f.node.as_ref() {
                Some(N::String(s)) => Some(s.sval.as_str()),
                _ => None,
            })
            .collect::<Option<_>>()?;
        let has = |i: usize, col: &str| sides[i].1.columns.iter().any(|c| c.name == col);
        match names.as_slice() {
            [rel, col] => {
                let i = sides.iter().position(|s| s.0 == *rel)?;
                has(i, col).then(|| (i, col.to_string()))
            }
            [col] => {
                let mut hits = (0..n).filter(|&i| has(i, col));
                let i = hits.next()?;
                hits.next().is_none().then(|| (i, col.to_string()))
            }
            _ => None,
        }
    };
    let mut order: Vec<Vec<String>> = vec![Vec::new(); n];
    let mut outputs: Vec<(usize, String)> = Vec::new();
    for t in &s.target_list {
        let Some(N::ResTarget(rt)) = t.node.as_ref() else {
            return None;
        };
        if !rt.name.is_empty() {
            return None;
        }
        let Some(N::ColumnRef(c)) = rt.val.as_deref()?.node.as_ref() else {
            return None;
        };
        if c.fields
            .iter()
            .any(|f| matches!(f.node.as_ref(), Some(N::AStar(_))))
        {
            return None;
        }
        outputs.push(resolve(c)?);
    }
    for (i, c) in &outputs {
        if !order[*i].contains(c) {
            order[*i].push(c.clone());
        }
    }
    // Union-find over the columns the ONs equate.
    let mut ecs: Vec<Vec<(usize, String)>> = Vec::new();
    // An outer join's ON makes no equivalence class: each of its columns
    // is needed until its `ojscope` is joined (`distribute_qual_to_rels`
    // keeps it an outer-join clause of those relations).
    let mut outer_needs: Vec<((usize, String), Vec<usize>)> = Vec::new();
    // Each inner ON clause's columns, with the clause's two relations.
    let mut clause_needs: Vec<((usize, String), [usize; 2])> = Vec::new();
    // `deconstruct_recurse`, from the lowest join up: the relations under
    // the join, those of inner joins among them (`inner_join_rels`), those
    // an outer join can null, and the outer joins' own records.
    let mut under: Vec<usize> = vec![place(first)?];
    let mut inner_join_rels: Vec<usize> = Vec::new();
    let mut nullable: Vec<usize> = Vec::new();
    let mut outer: Vec<OuterScope> = Vec::new();
    for (kind, rv, on) in &joins {
        let added = vec![place(rv)?];
        let (left_rels, right_rels) = if *kind == JoinType::JoinRight {
            (added, under.clone())
        } else {
            (under.clone(), added)
        };
        under = left_rels.iter().chain(&right_rels).copied().collect();
        let mut on_cols: Vec<(usize, String)> = Vec::new();
        let mut parts = Vec::new();
        and_clauses(on, &mut parts);
        for part in &parts {
            let part: &Node = part;
            let Some(N::AExpr(a)) = part.node.as_ref() else {
                return None;
            };
            let op = a.name.iter().find_map(|n| match n.node.as_ref() {
                Some(N::String(s)) => Some(s.sval.as_str()),
                _ => None,
            });
            if a.kind() != pg_query::protobuf::AExprKind::AexprOp || op != Some("=") {
                return None;
            }
            let col = |n: &Option<Box<Node>>| match n.as_deref()?.node.as_ref() {
                Some(N::ColumnRef(c)) => resolve(c),
                _ => None,
            };
            let (l, r) = (col(&a.lexpr)?, col(&a.rexpr)?);
            if l.0 == r.0 {
                return None;
            }
            for (i, c) in [&l, &r] {
                if !order[*i].contains(c) {
                    order[*i].push(c.clone());
                }
            }
            if *kind != JoinType::JoinInner {
                on_cols.extend([l, r]);
                continue;
            }
            // A strict inner ON that reads a nullable relation reduced its
            // outer join, unless `reduced_join_kinds` could not tell.
            if nullable.contains(&l.0) || nullable.contains(&r.0) {
                return None;
            }
            clause_needs.push((l.clone(), [l.0, r.0]));
            clause_needs.push((r.clone(), [l.0, r.0]));
            let li = ecs.iter().position(|e| e.contains(&l));
            let ri = ecs.iter().position(|e| e.contains(&r));
            match (li, ri) {
                (Some(x), Some(y)) if x == y => {}
                (Some(x), Some(y)) => {
                    let moved = ecs.remove(x.max(y));
                    ecs[x.min(y)].extend(moved);
                }
                (Some(x), None) => ecs[x].push(r),
                (None, Some(y)) => ecs[y].push(l),
                (None, None) => ecs.push(vec![l, r]),
            }
        }
        if *kind == JoinType::JoinInner {
            inner_join_rels.clone_from(&under);
            continue;
        }
        let full = *kind == JoinType::JoinFull;
        let clause_rels: Vec<usize> = on_cols.iter().map(|(i, _)| *i).collect();
        let scope = outer_scope(
            full,
            left_rels,
            right_rels,
            &clause_rels,
            &inner_join_rels,
            &outer,
        );
        if full {
            nullable.extend(&scope.syn_left);
        }
        nullable.extend(&scope.syn_right);
        let ojscope: Vec<usize> = scope.left.iter().chain(&scope.right).copied().collect();
        outer_needs.extend(on_cols.into_iter().map(|c| (c, ojscope.clone())));
        outer.push(scope);
    }
    // Each WHERE conjunct must read exactly one relation: its scan's
    // `Filter`. Its columns are not in the `reltarget`.
    let mut quals: Vec<Vec<(String, String)>> = vec![Vec::new(); n];
    // Each WHERE `<class member> = <constant>`: its class, the member and
    // the text after `(<column> = `.
    let mut constants: Vec<(usize, (usize, String), String)> = Vec::new();
    if let Some(w) = s.where_clause.as_deref() {
        let none_lookup = |_: &str| None;
        let none_views = |_: &str| None;
        let cat = Catalog {
            lookup: &none_lookup,
            view_sql: &none_views,
            functions: &crate::ruleutils::installed_functions,
        };
        let print = |part: &Node, i: usize, unqualified: bool| -> Option<String> {
            let (refname, def, _) = &sides[i];
            let mut p = Printer::new(&cat, 0);
            p.unqualified = unqualified;
            p.fold_consts = true;
            p.pretty_indent = false;
            p.scopes.push(vec![Rte {
                collations: def_collations(def),
                refname: refname.clone(),
                name: refname.clone(),
                columns: def
                    .columns
                    .iter()
                    .map(|c| (c.name.clone(), base_type(&c.pg_type)))
                    .collect(),
                qualified_only: false,
                ..Default::default()
            }]);
            p.expr(part)?;
            Some(p.buf)
        };
        let mut parts = Vec::new();
        and_clauses(w, &mut parts);
        for part in &parts {
            let part: &Node = part;
            let mut readers = (0..n).filter(|&i| print(part, i, true).is_some());
            let i = readers.next()?;
            if readers.next().is_some() {
                return None;
            }
            // A WHERE that leaves its relation nullable is not pushed
            // below the outer join.
            if nullable.contains(&i) {
                return None;
            }
            // `<constant> = <key>` of a class with other members is
            // rebuilt with the key on the left (RP-1137).
            let commuted = commuted_constant_equality(part).filter(|c| {
                column_equals_constant(c)
                    .and_then(resolve)
                    .is_some_and(|k| ecs.iter().any(|e| e.len() > 1 && e.contains(&k)))
            });
            let part: &Node = commuted.as_ref().unwrap_or(part);
            let plain = print(part, i, true)?;
            if let Some(key) = column_equals_constant(part).and_then(resolve) {
                if let (Some(ec), Some(rest)) = (
                    ecs.iter().position(|e| e.contains(&key)),
                    plain.strip_prefix(&format!("({} = ", q(&key.1))),
                ) {
                    constants.push((ec, key, rest.to_string()));
                }
            }
            quals[i].push((plain, print(part, i, false)?));
        }
    }
    // A class one WHERE constant fixes gives every other member its
    // equality (`generate_base_implied_equalities_const`). Two constants
    // in one class are another plan (RP-1102).
    let mut class_quals: Vec<Vec<(String, String)>> = vec![Vec::new(); n];
    let mut class_constant = false;
    for (ec, key, rest) in &constants {
        if constants.iter().filter(|(e, _, _)| e == ec).count() != 1 {
            continue;
        }
        class_constant = true;
        for (j, c) in ecs[*ec].iter().filter(|m| *m != key) {
            class_quals[*j].push((
                format!("({} = {rest}", q(c)),
                format!("({}.{} = {rest}", q(&sides[*j].0), q(c)),
            ));
        }
    }
    let pre = |i: usize, c: &str| format!("{}.{}", q(&sides[i].0), q(c));
    let rels = sides
        .iter()
        .enumerate()
        .map(|(i, (_, def, alias))| {
            let (schema, bare) = crate::schemas::split_key(&def.name);
            let suffix = alias
                .as_ref()
                .map(|a| format!(" {}", q(a)))
                .unwrap_or_default();
            ChainRel {
                relation: format!("{}.{}{suffix}", q(&schema), q(&bare)),
                plain: format!("{}{suffix}", q(&bare)),
                columns: def.columns.iter().map(|c| pre(i, &c.name)).collect(),
                reltarget: order[i]
                    .iter()
                    .map(|c| {
                        let key = (i, c.clone());
                        let mut ec_rels: Vec<usize> = ecs
                            .iter()
                            .find(|e| e.contains(&key))
                            .map(|e| e.iter().map(|m| m.0).collect())
                            .unwrap_or_default();
                        for (_, rels) in outer_needs.iter().filter(|(k, _)| *k == key) {
                            ec_rels.extend(rels);
                        }
                        ec_rels.sort_unstable();
                        ec_rels.dedup();
                        let need = ChainNeed {
                            output: outputs.contains(&key),
                            ec_rels,
                            clause_rels: clause_needs
                                .iter()
                                .filter(|(k, _)| *k == key)
                                .map(|(_, rels)| *rels)
                                .collect(),
                        };
                        (pre(i, c), need)
                    })
                    .collect(),
                quals: quals[i].clone(),
                pkey: match def
                    .columns
                    .iter()
                    .filter(|c| c.pk)
                    .collect::<Vec<_>>()
                    .as_slice()
                {
                    [c] => Some((
                        q(&def
                            .extra
                            .get_str("pk_name")
                            .map(str::to_string)
                            .unwrap_or_else(|_| format!("{bare}_pkey"))),
                        pre(i, &c.name),
                    )),
                    _ => None,
                },
                class_quals: class_quals[i].clone(),
            }
        })
        .collect();
    Some(VerboseChain {
        rels,
        output: outputs.iter().map(|(i, c)| pre(*i, c)).collect(),
        outer: outer
            .into_iter()
            .map(|o| ChainOuter {
                left: o.left,
                right: o.right,
                full: o.full,
            })
            .collect(),
        class_constant,
    })
}

/// An outer join's `SpecialJoinInfo`: the relations of each side as
/// written (`syn_lefthand`, `syn_righthand`) and those it needs there
/// (`min_lefthand`, `min_righthand`).
struct OuterScope {
    syn_left: Vec<usize>,
    syn_right: Vec<usize>,
    left: Vec<usize>,
    right: Vec<usize>,
    full: bool,
    lhs_strict: bool,
}

/// `make_outerjoininfo` for a LEFT or FULL JOIN whose ON's conjuncts are
/// equalities of columns, so strict in every relation they read
/// (`clause`). `inner` is the relations inner joins below hold, `below`
/// the outer joins below, lowest first.
fn outer_scope(
    full: bool,
    syn_left: Vec<usize>,
    syn_right: Vec<usize>,
    clause: &[usize],
    inner: &[usize],
    below: &[OuterScope],
) -> OuterScope {
    let overlap = |a: &[usize], b: &[usize]| a.iter().any(|x| b.contains(x));
    let lhs_strict = !full && overlap(clause, &syn_left);
    let (mut left, mut right) = (syn_left.clone(), syn_right.clone());
    // A FULL JOIN is never reordered: each side whole.
    if !full {
        left.retain(|x| clause.contains(x));
        right.retain(|x| clause.contains(x) || inner.contains(x));
        for o in below {
            let both = || o.syn_left.iter().chain(&o.syn_right).copied();
            if o.full {
                // A FULL JOIN below is an optimization barrier.
                let holds =
                    |side: &[usize]| overlap(side, &o.syn_left) || overlap(side, &o.syn_right);
                if holds(&syn_left) {
                    left.extend(both());
                }
                if holds(&syn_right) {
                    right.extend(both());
                }
                continue;
            }
            // One in the left side keeps its place where the ON reads its
            // nullable side but is not strict in what it needs there.
            if overlap(&syn_left, &o.syn_right)
                && overlap(clause, &o.syn_right)
                && !overlap(clause, &o.right)
            {
                left.extend(both());
            }
            // One in the right side is reordered only where the ON reads
            // its preserved side alone and its own ON is strict there.
            if overlap(&syn_right, &o.syn_right)
                && (overlap(clause, &o.syn_right) || !overlap(clause, &o.left) || !o.lhs_strict)
            {
                right.extend(both());
            }
        }
        if left.is_empty() {
            left.clone_from(&syn_left);
        }
        if right.is_empty() {
            right.clone_from(&syn_right);
        }
    }
    for side in [&mut left, &mut right] {
        side.sort_unstable();
        side.dedup();
    }
    OuterScope {
        syn_left,
        syn_right,
        left,
        right,
        full,
        lhs_strict,
    }
}

#[cfg(test)]
mod verbose_chain_tests {
    use super::*;
    use secantus_pgcatalog::Column;

    fn chain(sql: &str) -> Option<VerboseChain> {
        let lookup = |name: &str| {
            matches!(name, "e" | "k" | "s" | "h").then(|| {
                TableDef::new(
                    name,
                    vec![
                        Column::new("a", "int4", name == "k"),
                        Column::new("b", "text", false),
                    ],
                )
            })
        };
        let p = pg_query::parse(sql).unwrap();
        let Some(N::SelectStmt(s)) = p.protobuf.stmts[0].stmt.as_ref().unwrap().node.as_ref()
        else {
            panic!("{sql}")
        };
        explain_verbose_chain(s, &lookup)
    }

    fn plain(c: &VerboseChain) -> Vec<&str> {
        c.rels.iter().map(|r| r.plain.as_str()).collect()
    }

    #[test]
    fn a_right_join_is_the_left_join_of_its_sides_swapped() {
        // PostgreSQL 15.20 (RP-966): the preserved relation comes first,
        // and the ON's column is needed until the whole inner pair, which
        // an inner join holds together, is joined to it.
        let c = chain("select h.b from h join e on e.a = h.a right join k on k.a = h.a").unwrap();
        assert_eq!(plain(&c), ["k", "h", "e"]);
        let outer = ChainOuter {
            left: vec![0],
            right: vec![1, 2],
            full: false,
        };
        assert_eq!(c.outer, [outer]);
        let need = |rel: usize| {
            let col = c.rels[rel].reltarget.iter().find(|t| t.0.ends_with(".a"));
            col.unwrap().1.ec_rels.clone()
        };
        assert_eq!(need(1), [0, 1, 2]);
        assert_eq!(need(2), [1, 2]);
    }

    #[test]
    fn a_join_is_of_the_kind_its_reduction_leaves() {
        // The WHERE is strict in `k`, so the FULL JOIN is a LEFT one with
        // `k` preserved, whose ON, strict in `s`, makes the LEFT JOIN
        // under it an inner one.
        let c = chain(
            "select k.b from h left join s on h.a = s.a full join k on s.a = k.a \
             where k.b <> 'x'",
        )
        .unwrap();
        assert_eq!(plain(&c)[0], "k");
        assert_eq!(c.outer.len(), 1);
        assert!(!c.outer[0].full);
        // An inner ON strict in both of a FULL JOIN's sides leaves none.
        let c = chain(
            "select k.b from k full join s on s.a = k.a \
             join e on e.a = k.a and e.b = s.b",
        )
        .unwrap();
        assert!(c.outer.is_empty());
        // A FULL JOIN below a LEFT JOIN is a barrier: both its sides.
        let c = chain("select k.b from k full join s on s.a = k.a left join e on e.a = k.a");
        let outer = c.unwrap().outer;
        assert!(outer[0].full);
        assert_eq!(
            (outer[1].left.as_slice(), &outer[1].right[..]),
            (&[0, 1][..], &[2][..])
        );
    }

    #[test]
    fn a_left_join_moves_past_one_whose_nullable_side_it_does_not_read() {
        let c = chain("select k.b from k left join s on s.a = k.a left join e on e.a = k.a");
        assert_eq!(c.unwrap().outer[1].left, [0]);
        let c = chain("select k.b from k left join s on s.a = k.a left join e on e.a = s.a");
        assert_eq!(c.unwrap().outer[1].left, [1]);
    }

    #[test]
    fn other_chains_are_not_modelled() {
        for sql in [
            // A WHERE the outer join's NULLs may pass is a filter above it.
            "select k.b from k left join s on s.a = k.a where s.b is null",
            // A RIGHT JOIN among four relations.
            "select k.b from k join s on s.a = k.a right join e on e.a = k.a \
             join h on h.a = e.a",
        ] {
            assert_eq!(chain(sql), None, "{sql}");
        }
    }
}

#[cfg(test)]
mod verbose_nested_join_tests {
    use super::*;
    use secantus_pgcatalog::Column;

    fn lookup(name: &str) -> Option<TableDef> {
        let second = if name == "s" { "c" } else { "b" };
        matches!(name, "e" | "k" | "s").then(|| {
            TableDef::new(
                name,
                vec![
                    Column::new("a", "int4", name == "k"),
                    Column::new(second, "text", false),
                ],
            )
        })
    }

    fn nested(sql: &str) -> Option<VerboseNestedJoin> {
        let p = pg_query::parse(sql).unwrap();
        let Some(N::SelectStmt(s)) = p.protobuf.stmts[0].stmt.as_ref().unwrap().node.as_ref()
        else {
            panic!("{sql}")
        };
        explain_verbose_nested_join(s, &lookup)
    }

    #[test]
    fn the_nested_join_returns_only_the_columns_needed_above_it() {
        // PostgreSQL 15.20 (RP-1121): the pair's list is each relation's
        // columns the query or the outer ON reads, in FROM order; the
        // relation's `reltarget` is the target list's columns, then the
        // ON's; the pair's ON restriction is `e`'s qual.
        let v = nested("select s.c from s left join (e join k on k.a = e.a) on s.a = e.a").unwrap();
        assert!(v.left);
        assert_eq!(v.output, ["s.c"]);
        assert_eq!(v.pair.output, ["e.a"]);
        assert_eq!(v.rel.needed, ["s.c", "s.a"]);
        assert_eq!(v.rel.columns, ["s.a", "s.c"]);
        let v = nested(
            "select k.b, s.c from s left join (e join k on e.a > 998 and k.a = e.a) on true",
        )
        .unwrap();
        assert_eq!(v.pair.output, ["k.b"]);
        assert_eq!(v.pair.rels[1].needed, ["k.b", "k.a"]);
        assert_eq!(
            v.pair.rels[0].quals,
            [("(a > 998)".to_string(), "(e.a > 998)".to_string())]
        );
        let v = nested("select * from s join (e join k on k.a = e.a) on true").unwrap();
        assert!(!v.left);
        assert_eq!(v.output, ["s.a", "s.c", "e.a", "e.b", "k.a", "k.b"]);
        assert_eq!(v.pair.output, ["e.a", "e.b", "k.a", "k.b"]);
    }

    #[test]
    fn other_shapes_are_not_modelled() {
        for sql in [
            // An inner join's ON over the pair joins an equivalence class.
            "select * from s join (e join k on k.a = e.a) on s.a = e.a",
            // A WHERE, an expression ON, a LEFT pair, a pair on the left.
            "select * from s left join (e join k on k.a = e.a) on true where s.a = 1",
            "select * from s left join (e join k on k.a = e.a) on s.a = e.a + 1",
            "select * from s left join (e left join k on k.a = e.a) on true",
            "select * from (e join k on k.a = e.a) left join s on true",
        ] {
            assert_eq!(nested(sql), None, "{sql}");
        }
    }
}

#[cfg(test)]
mod verbose_class_constant_tests {
    use super::*;
    use secantus_pgcatalog::Column;

    fn lookup(name: &str) -> Option<TableDef> {
        matches!(name, "e" | "k").then(|| {
            TableDef::new(
                name,
                vec![
                    Column::new("a", "int4", name == "k"),
                    Column::new("b", "text", false),
                ],
            )
        })
    }

    fn select(sql: &str) -> pg_query::protobuf::SelectStmt {
        let p = pg_query::parse(sql).unwrap();
        let Some(N::SelectStmt(s)) = p.protobuf.stmts[0].stmt.as_ref().unwrap().node.as_ref()
        else {
            panic!("{sql}")
        };
        (**s).clone()
    }

    fn pair(plain: &str, full: &str) -> (String, String) {
        (plain.to_string(), full.to_string())
    }

    #[test]
    fn a_where_constant_gives_the_other_on_key_its_equality() {
        // PostgreSQL 15.20 (RP-966, RP-1065): `e.a = 3` joins the ON's
        // class, so `k`'s key takes `(k.a = 3)` too; `e`'s own conjunct
        // stays its WHERE qual.
        let v = explain_verbose_join(
            &select("select e.b from e join k on e.a = k.a where e.a = 3"),
            &lookup,
        )
        .unwrap();
        assert_eq!(v.rels[0].quals, vec![pair("(a = 3)", "(e.a = 3)")]);
        assert!(v.rels[0].class_quals.is_empty());
        assert_eq!(v.rels[1].class_quals, vec![pair("(a = 3)", "(k.a = 3)")]);
        // A LEFT JOIN's outer key carries its constant to the nullable
        // side's, on whichever side it is written
        // (`reconsider_outer_join_clauses`, RP-1149); never the other way.
        // Nor is a constant compared with anything but `=` carried.
        for sql in [
            "select e.b from e left join k on e.a = k.a where e.a = 3",
            "select e.b from e left join k on e.a = k.a where 3 = e.a",
        ] {
            let v = explain_verbose_join(&select(sql), &lookup).unwrap();
            assert!(v.rels[0].class_quals.is_empty(), "{sql}");
            assert_eq!(v.rels[1].class_quals, vec![pair("(a = 3)", "(k.a = 3)")]);
        }
        for sql in [
            "select k.b from k left join e on e.a = k.a where e.a = 3",
            "select e.b from e join k on e.a = k.a where e.a < 3",
            "select e.b from e join k on e.a = k.a where e.a = length(e.b)",
        ] {
            let v = explain_verbose_join(&select(sql), &lookup).unwrap();
            assert!(v.rels.iter().all(|r| r.class_quals.is_empty()), "{sql}");
        }
    }

    #[test]
    fn a_chain_class_constant_keeps_each_column_for_its_own_clauses() {
        // PostgreSQL 15.20 (RP-966): with a constant in the class, `e.a`
        // is needed by the two ON clauses that read it, with their own
        // relations, not by the class as a whole.
        let c = explain_verbose_chain(
            &select(
                "select e.b, k.b from e join k on e.a = k.a \
                 join k k2 on k2.a = e.a where e.a = 3",
            ),
            &lookup,
        )
        .unwrap();
        assert!(c.class_constant);
        assert_eq!(c.rels[1].class_quals, vec![pair("(a = 3)", "(k.a = 3)")]);
        assert_eq!(c.rels[2].class_quals, vec![pair("(a = 3)", "(k2.a = 3)")]);
        assert_eq!(c.rels[2].pkey, Some(("k_pkey".into(), "k2.a".into())));
        let (_, need) = c.rels[0]
            .reltarget
            .iter()
            .find(|(t, _)| t == "e.a")
            .unwrap();
        assert_eq!(need.clause_rels, vec![[0, 1], [2, 0]]);
        // Two constants in one class are another plan (RP-1102).
        let c = explain_verbose_chain(
            &select(
                "select e.b from e join k on e.a = k.a \
                 join k k2 on k2.a = e.a where e.a = 3 and k2.a = 3",
            ),
            &lookup,
        )
        .unwrap();
        assert!(!c.class_constant);
    }
}

#[cfg(test)]
mod verbose_agg_tests {
    use super::*;
    use secantus_pgcatalog::Column;

    fn agg(sql: &str) -> Option<VerboseAgg> {
        let p = pg_query::parse(sql).unwrap();
        let Some(N::SelectStmt(s)) = p.protobuf.stmts[0].stmt.as_ref().unwrap().node.as_ref()
        else {
            panic!("{sql}")
        };
        let def = TableDef::new(
            "e",
            vec![
                Column::new("a", "int4", true),
                Column::new("b", "text", true),
            ],
        );
        explain_verbose_agg(s, &def)
    }

    fn at_agg(v: &VerboseAgg) -> Vec<String> {
        v.entries.iter().map(AggEntry::at_agg).collect()
    }

    /// The target lists PostgreSQL 15.20 prints under `explain (verbose,
    /// costs off)` (RP-1152).
    #[test]
    fn an_aggregate_over_one_relation_prints_its_target_lists() {
        let v = agg("select count(*) from e x where x.a > 3").unwrap();
        assert_eq!(at_agg(&v), ["count(*)"]);
        assert_eq!(v.scan.relation, "public.e x");
        assert_eq!(v.scan_output, None);

        let v = agg("select count(*) from e group by b, a % 3").unwrap();
        assert_eq!(at_agg(&v), ["count(*)", "b", "((a % 3))"]);
        assert_eq!(
            v.group_keys,
            [
                ("b".to_string(), "e.b".to_string()),
                ("(a % 3)".to_string(), "(e.a % 3)".to_string())
            ]
        );
        assert_eq!(
            v.scan_output.as_deref(),
            Some(&["b".to_string(), "(a % 3)".to_string()][..])
        );

        let v = agg("select count(*) from e group by b order by upper(b)").unwrap();
        let above: Vec<String> = v.entries.iter().map(|e| e.above(false)).collect();
        assert_eq!(above, ["(count(*))", "(upper(b))", "b"]);

        let v = agg("select a % 3, sum(a) from e where b = 'v1' group by 1").unwrap();
        assert_eq!(at_agg(&v), ["((a % 3))", "sum(a)"]);
        assert_eq!(
            v.scan_output.as_deref(),
            Some(&["(a % 3)".to_string(), "a".to_string()][..])
        );
    }

    /// Shapes this does not model print as without VERBOSE.
    #[test]
    fn other_shapes_are_not_modelled() {
        for sql in [
            "select a from e",
            "select (a % 3) + 1, count(*) from e group by a % 3",
            "select count(*) over () from e",
            "select distinct count(*) from e",
            "select count(*) from e group by rollup (b)",
            "select (select 1), count(*) from e",
            "select *, count(*) from e group by a, b",
        ] {
            assert_eq!(agg(sql), None, "{sql}");
        }
    }
}

#[cfg(test)]
mod array_equality_order {
    use super::*;

    /// `t = ARRAY[b, 1]` joins an equivalence class of its own
    /// (`process_equivalence`), put back after the other clauses: measured
    /// on PostgreSQL 15.20, `t = array[b, 1] and b < 100` prints `Filter:
    /// ((b < 100) AND (t = ARRAY[b, 1]))`, each one operator (RP-1818).
    /// An array whose elements a coercion would meet is not priced.
    #[test]
    fn an_array_built_from_a_column_is_a_class_of_its_own() {
        let order = |sql: &str, texts: &[&str]| {
            let parsed = pg_query::parse(sql).expect("parses");
            let stmt = parsed.protobuf.stmts[0].stmt.as_ref().expect("a statement");
            let Some(N::SelectStmt(s)) = stmt.node.as_ref() else {
                panic!("a select")
            };
            let Some(N::BoolExpr(b)) = s.where_clause.as_deref().and_then(|w| w.node.as_ref())
            else {
                panic!("an AND")
            };
            let parts: Vec<std::borrow::Cow<'_, Node>> =
                b.args.iter().map(std::borrow::Cow::Borrowed).collect();
            let types = |c: &str| match c {
                "t" => Some("int4[]".to_string()),
                "b" | "c" => Some("int4".to_string()),
                _ => None,
            };
            qual_permutation(&parts, texts, &types)
        };
        assert_eq!(
            order(
                "select b from a where t = array[b, 1] and b < 100",
                &["(t = ARRAY[b, 1])", "(b < 100)"]
            ),
            Some(vec![1, 0])
        );
        assert_eq!(
            order(
                "select b from a where t = array[b, 1.5] and b < 100",
                &["(t = ARRAY[(b)::numeric, 1.5])", "(b < 100)"]
            ),
            None
        );
        assert_eq!(
            order(
                "select b from a where t = array[b, c] and b < 100",
                &["(t = ARRAY[b, c])", "(b < 100)"]
            ),
            None
        );
    }
}

#[cfg(test)]
mod multidim_array_text {
    use super::*;

    fn array_of(sql: &str) -> pg_query::protobuf::AArrayExpr {
        let parsed = pg_query::parse(&format!("select {sql}")).expect("parses");
        let Some(N::SelectStmt(s)) = parsed.protobuf.stmts[0]
            .stmt
            .as_ref()
            .and_then(|n| n.node.clone())
        else {
            panic!("a SELECT")
        };
        let Some(N::ResTarget(t)) = s.target_list[0].node.clone() else {
            panic!("a target")
        };
        let Some(N::AArrayExpr(a)) = t.val.and_then(|v| v.node) else {
            panic!("an ARRAY[...]")
        };
        a
    }

    /// `array_out` of a folded multi-dimensional `ARRAY[...]` (RP-1817),
    /// and no fold where the sub-arrays' dimensions differ.
    #[test]
    fn a_multidimensional_array_folds_to_one_literal() {
        let text = |sql: &str| multidim_text(&array_of(sql), "int4", -1);
        assert_eq!(
            text("array[[1, 1], [2, 2]]"),
            Some(("{{1,1},{2,2}}".to_string(), vec![2, 2]))
        );
        assert_eq!(
            text("array[[[1, 1]]]"),
            Some(("{{{1,1}}}".to_string(), vec![1, 1, 2]))
        );
        assert_eq!(
            text("array[[1, null]]"),
            Some(("{{1,NULL}}".to_string(), vec![1, 2]))
        );
        assert_eq!(text("array[[1, 1], [2]]"), None);
    }
}
