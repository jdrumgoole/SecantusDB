//! What `EXPLAIN` prints of a sequential scan of one relation (RP-314):
//! PostgreSQL 15's `cost_seqscan` over the relation's size
//! (`table_block_relation_estimate_size`), its rows (`clamp_row_est` of the
//! tuples through `clauselist_selectivity`) and its width (`set_rel_width`:
//! each output column's `stawidth`, or its type's `get_typavgwidth`).
//!
//! A user table is sized as the planner's cost model already sizes it
//! ([`PgHandler::planner_table_lazy`]); a built-in catalog from what
//! `initdb` left: its `relpages` / `reltuples`, its heap's blocks
//! (`catalog_heap`) and its `pg_statistic` rows (RP-311). Anything the model
//! does not price -- a clause it does not estimate, an output expression --
//! has no estimate, and the scan prints PostgreSQL's layout with zeros.

use super::*;
use secantus_pgplan::optimizer::clausesel::expr_selectivity;
use secantus_pgplan::{colstats, costsize, hashagg};

mod cte_scan_cost;
mod minmax_agg;
pub(crate) use minmax_agg::{minmax_params, MinMaxPlan};

/// A plan node's `(startup cost, total cost, rows, width)`.
pub(crate) type Estimate = (f64, f64, f64, i64);

/// A scan's estimate, and the index it reads when the cheapest path is an
/// index scan (`None` for a sequential scan).
pub(crate) type ScanEstimate = (Estimate, Option<ScanIndex>);

/// One index's scan of a BitmapOr arm (RP-378): the index with the arm's
/// later-column selectivities, the arm's quals on it, the leading column's
/// selectivity, and the clauses those quals are (by position).
type ArmScan = (
    secantus_pgplan::costsize::Index,
    Vec<(String, secantus_pgplan::costsize::Qual)>,
    f64,
    Vec<usize>,
);

/// A chain of joins whose class a WHERE constant fixes
/// ([`PgHandler::chain_class_constant`], RP-1065).
#[derive(Debug)]
pub(crate) struct ChainConstant {
    /// The members the class filters by the constant, `(alias, column)`.
    pub implied: Vec<(String, String)>,
    /// The member whose scan the WHERE fixed.
    pub from: (String, String),
    /// Each table's scan, by alias: its index and whether index-only,
    /// `None` for the Seq Scan.
    pub indexes: Vec<(String, Option<(String, bool)>)>,
    /// The WHERE's conjuncts over more than one table, in its order.
    pub spanning: Vec<ChainQual>,
    /// Each table's scan, the class's constant in its filter, as EXPLAIN
    /// ANALYZE counts it (RP-1571).
    pub scans: Vec<ClassScan>,
}

/// A chain's WHERE conjunct over more than one table
/// ([`ChainConstant::spanning`]).
#[derive(Debug, PartialEq)]
pub(crate) struct ChainQual {
    /// The tables it reads.
    pub rels: Vec<String>,
    /// What it costs a row, in operators (`cost_qual_eval`).
    pub ops: f64,
    pub kind: ChainQualKind,
}

/// What PostgreSQL makes of a [`ChainQual`].
#[derive(Debug, PartialEq)]
pub(crate) enum ChainQualKind {
    /// An equality of the class the constant fixes, which
    /// `generate_base_implied_equalities_const` replaces (RP-1105).
    Class,
    /// No mergejoinable equality: a clause of its own, as written
    /// (RP-1153).
    Clause,
    /// An equality of a class of its own (`process_equivalence`), the
    /// lowest join's clause over its two members, `swap`ped where
    /// `generate_join_implied_equalities_normal` writes the right operand
    /// first (RP-1316); `constant` where one is a constant, which is then
    /// the second.
    Equality { swap: bool, constant: bool },
}

impl ChainConstant {
    /// `quals`, a SELECT's WHERE as EXPLAIN places it, as the chain's
    /// plan prints it: the class's equalities gone, another class's
    /// equality with its members in PostgreSQL's order, and the conjuncts
    /// over more than one table as a join's Join Filter lists them. A
    /// join's clauses that are no class's come first, then its classes'
    /// (`build_joinrel_restrictlist`), and `order_qual_clauses` sorts
    /// them by cost, ties in that order. `None` where a member is in two
    /// of the equalities -- one class, with restrictions of its own -- or
    /// where `quals` are not these conjuncts.
    pub(crate) fn join_where(
        &self,
        quals: &[secantus_pgplan::ruleutils::JoinQual],
    ) -> Option<Vec<secantus_pgplan::ruleutils::JoinQual>> {
        let (over, mut out): (Vec<_>, Vec<_>) = quals
            .iter()
            .cloned()
            .partition(|(_, home, _, rels, _)| home.is_none() && rels.len() > 1);
        if over.len() != self.spanning.len() {
            return None;
        }
        let mut members: Vec<String> = Vec::new();
        let mut kept = Vec::new();
        for (mut qual, span) in over.into_iter().zip(&self.spanning) {
            if qual.3.len() != span.rels.len() || !span.rels.iter().all(|r| qual.3.contains(r)) {
                return None;
            }
            let rank = match span.kind {
                ChainQualKind::Class => continue,
                ChainQualKind::Clause => 0,
                ChainQualKind::Equality { swap, constant } => {
                    let (l, r) = crate::explain::comparison_operands(&qual.0)?;
                    if qual.0 != format!("({l} = {r})") {
                        return None;
                    }
                    let (l, r) = if swap { (r, l) } else { (l, r) };
                    qual.0 = format!("({l} = {r})");
                    let mine = if constant { vec![l] } else { vec![l, r] };
                    if mine.iter().any(|m| members.contains(m)) {
                        return None;
                    }
                    members.extend(mine);
                    if constant {
                        1
                    } else {
                        2
                    }
                }
            };
            kept.push((span.ops, rank, qual));
        }
        kept.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        out.extend(kept.into_iter().map(|(_, _, q)| q));
        Some(out)
    }
}

/// Equalities of two joined keys as EXPLAIN prints a WHERE conjunct, in
/// either order.
pub(crate) fn equality_texts(pairs: &[(String, String)]) -> Vec<String> {
    use secantus_pgplan::scalar::quote_identifier as q;
    let key = |k: &str| {
        let alias = crate::join_search::alias_of(k);
        let column = crate::join_search::column_of(k).unwrap_or_default();
        format!("{}.{}", q(alias), q(column))
    };
    pairs
        .iter()
        .flat_map(|(l, r)| {
            let (l, r) = (key(l), key(r));
            [format!("({l} = {r})"), format!("({r} = {l})")]
        })
        .collect()
}

/// The index an index scan reads, and whether the scan is index-only (the
/// index holds every column the statement reads, `check_index_only`).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ScanIndex {
    pub name: String,
    pub only: bool,
    /// A bitmap heap scan over the index: its Bitmap Index Scan's
    /// estimate (RP-338), or with `or_arms` its BitmapOr's.
    pub bitmap: Option<Estimate>,
    /// A BitmapOr's arms (RP-378): each one Bitmap Index Scan, its index
    /// and estimate. Empty for any other scan.
    pub or_arms: Vec<(String, Estimate)>,
    /// A partial index's predicate, its conjuncts as `pg_get_expr` prints
    /// them: the WHERE's clauses it implies are neither its index quals
    /// nor checked on the rows it returns (`check_index_predicates`'
    /// `indrestrictinfo`, RP-1412). Empty for a full index.
    pub predicate: Vec<String>,
    /// The columns each of whose WHERE clauses the predicate implies
    /// through an operator (`b <> 'v2'` under `b = 'v1'`, RP-1949): a
    /// comparison of one with a constant is not checked either.
    pub implied: Vec<String>,
}

/// [`PgHandler::upper_scan`]'s answer: the scan's estimate, its index
/// path (none for the Seq Scan) and the presorted index scans, each its
/// `(startup, total)` and its path.
pub(crate) type UpperScan = (Estimate, Option<ScanIndex>, Vec<((f64, f64), ScanIndex)>);

/// What filters the scan of a FROM subquery `pull_up_simple_subquery`
/// merges under a plain aggregate: comparisons with InitPlans' outputs
/// (RP-440), or of expressions with constants (RP-1551).
#[derive(Clone, Copy)]
enum MergedQuals<'a> {
    Inits(&'a [secantus_pgplan::InitPlan]),
    /// The expressions' comparisons, beside the WHERE lowered with its
    /// array comparisons as filters where it has any (RP-733).
    Exprs(&'a [secantus_pgplan::ExprQual], Option<&'a Document>),
}

/// A partial B-tree whose predicate a scan's WHERE implies
/// ([`PgHandler::implied_partials`]).
pub(crate) struct ImpliedPartial {
    name: String,
    /// Sized from its own pages and tuples, `predicate` the selectivity of
    /// its whole predicate.
    index: costsize::Index,
    /// The stored fields whose WHERE clauses are its predicate's own,
    /// which its scan neither seeks nor checks.
    fields: Vec<String>,
    /// On another field, the kinds of clause it implies, each of whose
    /// clauses is no qual either (RP-1949).
    kinds: Vec<(String, QualKind)>,
    /// Its predicate's conjuncts, as `pg_get_expr` prints them.
    predicate: Vec<String>,
    /// The columns whose clauses it implies through an operator
    /// ([`ScanIndex::implied`]).
    implied: Vec<String>,
}

/// Conditions as single comparisons, as PostgreSQL holds them, one
/// restriction clause each: a document of several comparison operators on
/// a field (a `BETWEEN`, or bounds the storage filter merged) is one
/// condition an operator. Any other condition is kept whole.
fn single_comparisons(conds: Vec<(String, Bson)>) -> Vec<(String, Bson)> {
    let mut out = Vec::new();
    for (f, v) in conds {
        match &v {
            Bson::Document(d)
                if d.len() > 1
                    && d.keys().all(|k| {
                        matches!(k.as_str(), "$eq" | "$ne" | "$lt" | "$lte" | "$gt" | "$gte")
                    }) =>
            {
                for (k, x) in d {
                    let mut one = Document::new();
                    one.insert(k.clone(), x.clone());
                    out.push((f.clone(), Bson::Document(one)));
                }
            }
            _ => out.push((f, v)),
        }
    }
    out
}

/// The kind of restriction clause a qual of one column is, by which a
/// clause a partial index's predicate implies is told from another of its
/// column that stays a qual (RP-1949).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum QualKind {
    Eq,
    Ne,
    /// `>` or `>=`.
    Lower,
    /// `<` or `<=`.
    Upper,
    NotNull,
    /// `= ANY`, an `IN` list.
    In,
    /// `<> ALL`, a `NOT IN` list.
    NotIn,
}

impl QualKind {
    const ALL: [QualKind; 7] = [
        QualKind::Eq,
        QualKind::Ne,
        QualKind::Lower,
        QualKind::Upper,
        QualKind::NotNull,
        QualKind::In,
        QualKind::NotIn,
    ];

    /// The kind of one storage condition ([`single_comparisons`]).
    fn of_condition(v: &Bson) -> Option<QualKind> {
        let Bson::Document(d) = v else {
            return (!matches!(v, Bson::Null | Bson::RegularExpression(_))).then_some(QualKind::Eq);
        };
        let [(k, x)] = d.iter().collect::<Vec<_>>()[..] else {
            return None;
        };
        Some(match (k.as_str(), x) {
            ("$ne", Bson::Null) => QualKind::NotNull,
            ("$eq", _) => QualKind::Eq,
            ("$ne", _) => QualKind::Ne,
            ("$gt" | "$gte", _) => QualKind::Lower,
            ("$lt" | "$lte", _) => QualKind::Upper,
            ("$in", _) => QualKind::In,
            ("$nin", _) => QualKind::NotIn,
            _ => return None,
        })
    }

    /// The kind of a qual of the scan's cost model.
    fn of_qual(q: &costsize::Qual) -> Option<QualKind> {
        Some(match q {
            costsize::Qual::Eq => QualKind::Eq,
            costsize::Qual::Ne => QualKind::Ne,
            costsize::Qual::Range(true) => QualKind::Lower,
            costsize::Qual::Range(false) => QualKind::Upper,
            costsize::Qual::IsNull(false) => QualKind::NotNull,
            costsize::Qual::In(..) => QualKind::In,
            costsize::Qual::NotIn(_) => QualKind::NotIn,
            _ => return None,
        })
    }

    /// How EXPLAIN prints the operator of a clause of the kind, after its
    /// column.
    fn symbols(self) -> &'static [&'static str] {
        match self {
            QualKind::Eq => &["="],
            QualKind::Ne => &["<>"],
            QualKind::Lower => &[">", ">="],
            QualKind::Upper => &["<", "<="],
            QualKind::NotNull => &["IS NOT NULL"],
            QualKind::In => &["= ANY"],
            QualKind::NotIn => &["<> ALL"],
        }
    }
}

impl ImpliedPartial {
    /// Is the qual `q` on stored field `field` one the predicate implies,
    /// which its scan neither seeks nor checks?
    fn drops(&self, field: &str, q: &costsize::Qual) -> bool {
        self.fields.iter().any(|f| f == field)
            || self
                .kinds
                .iter()
                .any(|(f, k)| f == field && QualKind::of_qual(q) == Some(*k))
    }
}

/// A storage filter's `IS NOT NULL` of its field.
fn is_not_null(v: &Bson) -> bool {
    matches!(v, Bson::Document(d) if d.len() == 1 && matches!(d.get("$ne"), Some(Bson::Null)))
}

/// A storage filter's condition that no NULL satisfies: a comparison with
/// a value, which a strict operator makes (not a null test).
fn strict(v: &Bson) -> bool {
    match v {
        Bson::Null => false,
        Bson::Document(d) => {
            !d.is_empty()
                && d.iter().all(|(k, v)| {
                    matches!(k.as_str(), "$eq" | "$lt" | "$lte" | "$gt" | "$gte" | "$ne")
                        && !matches!(v, Bson::Null | Bson::Document(_))
                })
        }
        _ => true,
    }
}

/// What [`storage_conditions`] reads a filter as: its single comparisons
/// of a field, then the `OR`s of the query's own.
type StorageConditions = (Vec<(String, Bson)>, Vec<Document>);

/// A storage filter's conjuncts as single comparisons of a field
/// ([`single_comparisons`]), and the `OR`s of the query's own: an `OR` that
/// is the storage's form of one comparison (a float's NaN arm, a
/// numeric's or a timestamp's several forms, `storage_comparison`) is that
/// comparison. `None` where a conjunct cannot be read.
fn storage_conditions(filter: &Document) -> Option<StorageConditions> {
    let mut conds = Vec::new();
    let mut ors = Vec::new();
    for c in top_conjuncts(filter)? {
        if c.contains_key("$or") {
            match secantus_pgplan::storage_comparison(&c) {
                Some((f, op, v)) => {
                    let mut d = Document::new();
                    d.insert(op, v);
                    conds.push((f, Bson::Document(d)));
                }
                None => ors.push(c),
            }
        } else {
            match crate::serializable::flat_conditions(&c) {
                Some(flat) => conds.extend(flat),
                None => ors.push(c),
            }
        }
    }
    Some((single_comparisons(conds), ors))
}

/// What a node over a user table's scan asks of it (RP-382).
#[derive(Debug, Default)]
pub(crate) struct PathWant {
    /// A LIMIT's rows (its count plus its OFFSET): the path is
    /// `get_cheapest_fractional_path`'s.
    pub limit: Option<f64>,
    /// An ORDER BY's stored fields, in order and one direction: the index
    /// scans that return them in that order are priced too.
    pub order: Vec<String>,
    /// Price an index scan in that order whose correlation is not
    /// modelled at a correlation of 1, the least `cost_index` charges: a
    /// floor, which shows only that the scan loses (RP-440).
    pub floor: bool,
    /// Either NULLS ordering serves: an `IS NOT NULL` leaves no NULL to
    /// place, as `build_minmax_path` is tried with NULLS LAST and then
    /// NULLS FIRST.
    pub any_nulls: bool,
}

/// A user table's chosen scan and its presorted alternatives (RP-382).
#[derive(Debug)]
pub(crate) struct UserPath {
    /// The path chosen; `None` from `user_paths` is the sequential scan.
    pub chosen: Option<ScanEstimate>,
    /// Each index scan in the ORDER BY's order: `(startup, total)`, and
    /// the path it is (forwards; the caller turns it backwards for a
    /// descending ORDER BY).
    pub ordered: Vec<((f64, f64), ScanIndex)>,
}

impl ScanIndex {
    /// A plain Index Scan of `name`.
    pub(crate) fn plain(name: String) -> Self {
        Self {
            name,
            only: false,
            bitmap: None,
            or_arms: Vec::new(),
            predicate: Vec::new(),
            implied: Vec::new(),
        }
    }

    /// The plan node's name, as `ExplainNode` prints it.
    pub(crate) fn node_name(&self, table: &str) -> String {
        if self.bitmap.is_some() {
            return format!("Bitmap Heap Scan on {table}");
        }
        let kind = if self.only {
            "Index Only Scan"
        } else {
            "Index Scan"
        };
        format!("{kind} using {} on {table}", self.name)
    }
}

/// One of PostgreSQL's own B-tree indexes on a catalog: its oid, name,
/// key columns (stored fields, in order) and uniqueness.
pub(crate) struct CatalogIndex {
    pub oid: i64,
    pub name: String,
    pub columns: Vec<String>,
    pub unique: bool,
}

/// The built-in indexes of catalog `oid` (`pg_index_system.tsv`), their
/// key columns named as `def` stores them; `None` where a key is not a
/// column of `def`.
pub(crate) fn catalog_indexes(
    oid: i64,
    def: &secantus_pgcatalog::TableDef,
) -> Option<Vec<CatalogIndex>> {
    let mut out = Vec::new();
    for line in catalog_meta::system_index_lines() {
        let c: Vec<&str> = line.split('\t').collect();
        if c.get(1)?.parse::<i64>().ok()? != oid {
            continue;
        }
        let index: i64 = c.first()?.parse().ok()?;
        let nkey: usize = c.get(3)?.parse().ok()?;
        let unique = *c.get(4)? == "1";
        let columns = c
            .get(15)?
            .split(' ')
            .take(nkey)
            .map(|a| {
                let attnum: i64 = a.parse().ok()?;
                let i = (0..def.columns.len()).find(|&i| i64::from(def.attnum(i)) == attnum)?;
                Some(def.columns[i].field())
            })
            .collect::<Option<Vec<_>>>()?;
        let name = catalog_meta::system_class_lines().find_map(|l| {
            let c: Vec<&str> = l.split('\t').collect();
            (c.first()?.parse::<i64>().ok()? == index).then(|| c.get(1).map(|s| s.to_string()))?
        })?;
        out.push(CatalogIndex {
            oid: index,
            name,
            columns,
            unique,
        });
    }
    Some(out)
}

/// The key columns of the built-in catalog index `name` (by column name),
/// for `EXPLAIN`'s `Index Cond`; empty for any other name.
pub(crate) fn catalog_index_columns(name: &str) -> Vec<String> {
    let found = catalog_meta::system_class_lines().find_map(|l| {
        let c: Vec<&str> = l.split('\t').collect();
        (c.get(1) == Some(&name) && c.get(3) == Some(&"i"))
            .then(|| c.first()?.parse::<i64>().ok())
            .flatten()
    });
    let Some(index) = found else {
        return Vec::new();
    };
    let table = catalog_meta::system_index_lines().find_map(|l| {
        let c: Vec<&str> = l.split('\t').collect();
        (c.first()?.parse::<i64>().ok()? == index)
            .then(|| c.get(1)?.parse::<i64>().ok())
            .flatten()
    });
    let def = table.and_then(|t| {
        catalog_meta::system_class_lines().find_map(|l| {
            let c: Vec<&str> = l.split('\t').collect();
            (c.first()?.parse::<i64>().ok()? == t)
                .then(|| PgHandler::virtual_table(c.get(1)?))
                .flatten()
        })
    });
    match (table, def) {
        (Some(t), Some(def)) => catalog_indexes(t, &def)
            .and_then(|ix| ix.into_iter().find(|i| i.oid == index))
            .map(|i| {
                i.columns
                    .iter()
                    .filter_map(|f| def.columns.iter().find(|c| &c.field() == f))
                    .map(|c| c.name.clone())
                    .collect()
            })
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// `get_typavgwidth` of a column with no `stawidth`.
pub(crate) fn type_width(pg_type: &str, typmod: i32) -> i64 {
    // A pseudo-type (`void`, a call's return type, RP-340) has its own
    // typlen too.
    let typlen = secantus_pgplan::pgtypes::oid_of_name(pg_type)
        .or_else(|| secantus_pgplan::pgtypes::pseudo_type_oid(pg_type))
        .and_then(|oid| pg_type_facts::builtin(oid, "typlen"))
        .and_then(|v| match v {
            Bson::Int32(n) => Some(i64::from(n)),
            Bson::Int64(n) => Some(n),
            _ => None,
        })
        .unwrap_or(-1);
    hashagg::type_avg_width(pg_type, typmod, typlen)
}

/// What `EXPLAIN` prints of a select with no FROM (RP-325): PostgreSQL 15
/// plans it as a `Result` over an `RTE_RESULT` relation of one row
/// (`cost_resultscan`: `cpu_tuple_cost` for its row, no startup, plus the
/// target list's per-tuple cost), its width the select list's
/// (`set_pathtarget_cost_width`: each expression's type's
/// `get_typavgwidth`). A constant WHERE is a one-time filter that leaves
/// the row estimate at one. A call the planner keeps (RP-340) adds its
/// `cost_qual_eval`: see [`call_cost`]. A FROM function is a Function Scan.
pub(crate) fn result_estimate(sc: &secantus_pgplan::SelectConstant) -> Option<Estimate> {
    if sc.source.is_some() {
        return None;
    }
    let mut width = 0;
    let mut per_tuple = 0.0;
    for (_, col, pg_type, typmod) in &sc.columns {
        per_tuple += call_cost(col)?;
        width += type_width(pg_type, *typmod);
    }
    // The one-time filter's evaluation is paid before the first row and
    // counted in the total too (`create_result_path`, RP-342).
    let gate = sc.one_time_cost;
    Some((
        gate,
        gate + costsize::CPU_TUPLE_COST + per_tuple,
        1.0,
        width,
    ))
}

/// `cost_qual_eval_walker`'s per-tuple cost of one select-list column
/// (RP-340): a constant is free, and each call the planner keeps unfolded
/// -- a stable or volatile function (`current_setting`, `nextval`, ...)
/// or an `SQLValueFunction` (`session_user`, `current_user`) -- costs its
/// `procost` (1 for every one of these built-ins) times
/// `cpu_operator_cost`, plus its arguments' own cost. `None` for a
/// set-returning call (a ProjectSet, not a Result) and a FROM column.
fn call_cost(col: &secantus_pgplan::ConstCol) -> Option<f64> {
    use secantus_pgplan::ConstCol as C;
    let op = costsize::CPU_OPERATOR_COST;
    Some(match col {
        C::Value(_) => 0.0,
        C::CurrentSetting { .. }
        | C::SetConfig { .. }
        | C::BackendPid
        | C::SessionUser
        | C::CurrentUser
        | C::CurrentDatabase
        | C::Sleep(_)
        | C::PgNotify { .. } => op,
        C::BlockingPids(a) | C::NextVal(a) | C::CurrVal(a) | C::CancelBackend(a) => {
            op + call_cost(a)?
        }
        C::TerminateBackend { pid, timeout } => op + call_cost(pid)? + call_cost(timeout)?,
        C::SetVal {
            sequence,
            value,
            is_called,
        } => op + call_cost(sequence)? + call_cost(value)? + call_cost(is_called)?,
        C::SerialSequence { table, column } => op + call_cost(table)? + call_cost(column)?,
        C::ListeningChannels | C::FromColumn => return None,
    })
}

/// What `EXPLAIN` prints of a `VALUES` list of several rows (RP-326):
/// PostgreSQL 15's `cost_valuesscan` charges each row one
/// `cpu_operator_cost` for evaluating its list and one `cpu_tuple_cost`,
/// with no startup; the rows are the lists' count and the width each
/// column's type's `get_typavgwidth` under its common typmod
/// (`set_rel_width` over the RTE_VALUES' Vars). A one-row list is a
/// `Result` in PostgreSQL, and rows a set-returning function produced are
/// not a Values Scan: neither is priced here.
pub(crate) fn values_estimate(vc: &secantus_pgplan::ValuesConstant) -> Option<Estimate> {
    let typmods = vc.typmods.as_ref()?;
    if vc.rows.len() < 2 {
        return None;
    }
    let rows = vc.rows.len() as f64;
    let width = vc
        .types
        .iter()
        .zip(typmods)
        .map(|(t, m)| type_width(t, *m))
        .sum();
    const CPU_OPERATOR_COST: f64 = 0.0025;
    let total = (CPU_OPERATOR_COST + costsize::CPU_TUPLE_COST) * rows;
    Some((0.0, total, rows, width))
}

/// What `EXPLAIN` prints of the `Append` a top-level `UNION ALL` becomes
/// (RP-324). `flatten_simple_union_all` makes it an appendrel, whose rows
/// are its children's and whose width is their row-weighted average
/// (`set_append_rel_size`); PostgreSQL 15's `cost_append` for an
/// unordered, non-parallel append starts when its first child does and
/// totals its children's totals plus half a `cpu_tuple_cost` per row
/// (`APPEND_CPU_COST_MULTIPLIER`). Each child is `(estimate, costed)`:
/// the scan EXPLAIN prints, and the total the Append was priced with.
pub(crate) fn append_estimate(children: &[(Estimate, f64)]) -> Option<Estimate> {
    const APPEND_CPU_COST_MULTIPLIER: f64 = 0.5;
    let startup = children.first()?.0 .0;
    let rows: f64 = children.iter().map(|(c, _)| c.2).sum();
    let total = children.iter().map(|(_, t)| t).sum::<f64>()
        + costsize::CPU_TUPLE_COST * APPEND_CPU_COST_MULTIPLIER * rows;
    let size: f64 = children.iter().map(|(c, _)| c.2 * c.3 as f64).sum();
    let width = if rows > 0.0 {
        (size / rows).round_ties_even() as i64
    } else {
        0
    };
    Some((startup, total, rows, width))
}

/// The width of a select list of plain columns (`fields`, stored fields),
/// which the planner applies to the scan as its target
/// (`set_pathtarget_cost_width`): each entry, a repeated one again, its
/// column's `stawidth` where ANALYZE stored one above zero, else its type's
/// average. `None` for an entry that is not a column.
fn output_width(
    def: &secantus_pgcatalog::TableDef,
    analyzed: Option<&HashMap<String, Option<AnalyzedColumn>>>,
    fields: &[String],
) -> Option<i64> {
    let mut width = 0;
    for f in fields {
        let c = def.columns.iter().find(|c| &c.field() == f)?;
        let stawidth = analyzed
            .and_then(|stats| stats.get(f)?.as_ref())
            .map_or(0, |a| a.stats.width);
        width += if stawidth > 0 {
            i64::from(stawidth)
        } else {
            type_width(&c.pg_type, c.typmod)
        };
    }
    Some(width)
}

/// A clause placed on a reordered chain's join: `(written join, place in
/// its ON, its ON's clause count)` (RP-919).
pub(crate) type PlacedClause = (usize, usize, usize);

impl PgHandler {
    /// Whether a scan may be index-only (`check_index_only`): not with
    /// `enable_indexonlyscan` off, nor while a statement that locks its
    /// rows is priced, whose relations each read their `ctid`
    /// ([`explain_locked_rows`], RP-1748).
    pub(crate) fn index_only_scans(&self) -> bool {
        !EXPLAIN_LOCKED_ROWS.with(|c| c.get()) && !self.setting_is("enable_indexonlyscan", "off")
    }

    /// The children's and the node's estimates of a `UNION ALL` of two
    /// plain selects, each one user table's sequential scan of stored
    /// columns of the same types (RP-324), or `None` where it is not
    /// priced: another set operation, an ORDER BY or LIMIT over it, a
    /// side PostgreSQL would read through an index or project (a computed
    /// column, a coercion), or a nested union, which PostgreSQL flattens
    /// into one Append.
    ///
    /// A side with a WHERE is not a safe append member
    /// (`is_safe_append_member`: its quals have nowhere to go), so it
    /// stays a subquery: the Append is priced over its Subquery Scan
    /// (`cost_subqueryscan`, one `cpu_tuple_cost` per row), which
    /// `set_plan_references` then removes as trivial, leaving the scan's
    /// own estimate on the printed node.
    pub(crate) fn union_all_estimate(
        &self,
        set: &secantus_pgplan::SetOpSelect,
    ) -> Option<(Vec<Estimate>, Estimate)> {
        use secantus_pgplan::Statement;
        if !matches!(set.kind, secantus_pgplan::SetOpKind::Union)
            || !set.all
            || !set.order.is_empty()
            || set.limit.is_some()
            || set.offset != 0
            || set.with_ties
        {
            return None;
        }
        let defs = self.shared_table_defs().ok()?;
        let mut children = Vec::new();
        let mut types: Vec<Vec<String>> = Vec::new();
        for side in [&set.left, &set.right] {
            let Statement::Select(sel) = side.as_ref() else {
                return None;
            };
            if sel.residual.is_some()
                || sel.sub.is_some()
                || sel.series.is_some()
                || sel.join.is_some()
                || !sel.windows.is_empty()
                || !sel.order.is_empty()
                || sel.limit.is_some()
                || sel.offset != 0
                || !matches!(sel.distinct, secantus_pgplan::Distinct::None)
                || sel.with_ties
                || sel.casts.iter().any(Option::is_some)
            {
                return None;
            }
            let def = defs.iter().find(|d| d.name == sel.table)?;
            let fields: Vec<String> = sel.columns.iter().map(|(_, f)| f.clone()).collect();
            let typed = fields
                .iter()
                .map(|f| {
                    let c = def.columns.iter().find(|c| &c.field() == f)?;
                    Some(c.pg_type.clone())
                })
                .collect::<Option<Vec<_>>>()?;
            let (estimate, None) = self.scan_estimate(&sel.table, &sel.filter, &fields)? else {
                return None;
            };
            let costed = if sel.filter.is_empty() {
                estimate.1
            } else {
                estimate.1 + costsize::CPU_TUPLE_COST * estimate.2
            };
            children.push((estimate, costed));
            types.push(typed);
        }
        // Sides of different types are coerced, which a projection does.
        if types[0] != types[1] {
            return None;
        }
        let estimate = append_estimate(&children)?;
        Some((children.into_iter().map(|(e, _)| e).collect(), estimate))
    }

    /// Whether `table` has a unique index that is immediate, has no WHERE
    /// and keys only plain columns, every one in `fixed`
    /// (`relation_has_unique_index_for`; RP-353). A system catalog's own
    /// unique indexes count as a table's do: `pg_namespace_oid_index`
    /// proves `pg_namespace` unique on `oid` (RP-1541). `pg_catalog` is
    /// searched first, so an unqualified catalog name is the catalog.
    pub(crate) fn unique_index_fixed(&self, table: &str, fixed: &[String]) -> bool {
        if crate::catalog_meta::system_indexes().iter().any(|ix| {
            ix.unique
                && ix.schema == "pg_catalog"
                && ix.table == table
                && !ix.columns.is_empty()
                && ix.columns.iter().all(|c| fixed.contains(c))
        }) {
            return true;
        }
        let relations = self.planner_index_relations();
        let defs = self.index_defs();
        relations.iter().any(|ix| {
            let t = &ix.table;
            ix.unique
                && t.name == table
                && !ix.keys.is_empty()
                && !t
                    .unique_constraints
                    .iter()
                    .any(|u| u.name == ix.name && u.deferrable)
                && !defs
                    .iter()
                    .any(|(o, d, _)| *o == ix.oid && d.contains(" WHERE "))
                && ix.keys.iter().all(|&k| {
                    k > 0
                        && t.columns
                            .iter()
                            .enumerate()
                            .find(|(i, _)| i32::from(t.attnum(*i)) == k)
                            .is_some_and(|(_, c)| fixed.contains(&c.name))
                })
        })
    }

    /// A Nested Loop joining two tables' sequential scans with nothing to
    /// hash or merge on (RP-329): `FROM a, b`, its WHERE's conjuncts over
    /// both tables only `<`, `<=`, `>`, `>=` (`DEFAULT_INEQ_SEL` each, as
    /// `clauselist_selectivity` multiplies them). Each side is
    /// `cost_seqscan` of the columns the join reads from it
    /// (`build_base_rel_tlists`), the join's width the columns read above
    /// it (`build_joinrel_tlist`), and the plan
    /// [`joincost::cheapest_nest_loop_param`]'s: over an analysed table
    /// whose B-tree leads with a column an inequality compares to the other
    /// side's, that side's index scan parameterized by the outer row is
    /// weighed as the inner (RP-354), and the fifth element names it when
    /// it wins. A LEFT join's preserved side, filtered by its WHERE, is
    /// that relation's cheapest path (`set_cheapest`), an index path where
    /// that wins, which the last element names (RP-354). `None` -- zeros
    /// -- where an index the model does not price could serve, or anything
    /// else sits in the plan.
    /// The nullable side's key a LEFT join's WHERE tests `IS NULL` where
    /// the join's ON is strict in that key -- an equality on it, or a
    /// `<>` reading it -- so a NULL-extended row is the only one the
    /// WHERE keeps: `reduce_outer_joins` makes such a join `JOIN_ANTI`,
    /// and the `IS NULL` is no longer checked above it (RP-908). Beside it
    /// the WHERE may restrict the preserved side (RP-1027).
    pub(crate) fn left_anti_key(sel: &secantus_pgplan::Select) -> Option<String> {
        Self::left_anti_tests(sel).map(|(k, _)| k)
    }

    /// [`Self::left_anti_key`], and every nullable-side key the WHERE
    /// tests `IS NULL`: where the ON is strict in any one of them, the
    /// join is the anti join and each test is gone with it, estimating
    /// nothing (RP-1237: `where e2.a is null and e2.b is null` over `on
    /// e.a = e2.a` prints the single test's plan).
    pub(crate) fn left_anti_tests(sel: &secantus_pgplan::Select) -> Option<(String, Vec<String>)> {
        use secantus_pgplan::joins::{FilterKind, JoinKind, JoinNode};
        use secantus_pgplan::Statement;
        let Statement::JoinRows(j) = sel.sub.as_ref()?.plan.as_ref() else {
            return None;
        };
        let JoinNode::Join {
            kind: JoinKind::Left,
            left,
            right,
            on,
            on_filters,
            equi,
            expr_keys,
            ..
        } = &j.tree
        else {
            return None;
        };
        let JoinNode::Leaf { def, .. } = right.as_ref() else {
            return None;
        };
        // A residual is the WHERE's expression comparisons re-checked above
        // the join where it is those alone, each over the preserved side and
        // pushed to its scan, which prices them (RP-423's `join_exprs_of`,
        // RP-1134). The `IS NULL` beside them is no scan's, so the WHERE is
        // never `where_modelled` here.
        let preserved_exprs = |r: &secantus_pgplan::ColumnExpr| {
            join_exprs_modelled()
                && leaf_alias(left).is_some_and(join_exprs_only_of)
                && residual_conjuncts(r) == Some(join_exprs_count())
        };
        if sel.residual.as_ref().is_some_and(|r| !preserved_exprs(r)) || !j.where_filters.is_empty()
        {
            return None;
        }
        // Beside the `IS NULL`, a conjunct over the preserved side alone
        // is that side's restriction (`distribute_qual_to_rels`), run in
        // its scan below the anti join: one the planner pushed, whole,
        // into the left leaf's filter, which prices it there (RP-1027).
        let held_by_left = |c: &Document| held_by_leaf(left, c);
        let prefix = format!("{}{}", def.name, secantus_pgplan::joins::SEP);
        let mut tested: Vec<String> = Vec::new();
        for c in top_conjuncts(&sel.filter)? {
            match c.iter().collect::<Vec<_>>().as_slice() {
                [(k, bson::Bson::Null)] if k.starts_with(&prefix) => {
                    if !tested.contains(k) {
                        tested.push((*k).clone());
                    }
                }
                _ if held_by_left(&c) => {}
                _ => return None,
            }
        }
        // An expression key over the one column is strict in it where its
        // operators, casts and calls are (`ExprEquality::right_strict`):
        // the ON is strict in that column too (RP-981). A COALESCE, a CASE
        // or a NULLIF is not (RP-1393).
        // A column other than the key: the ON is strict in it where a
        // conjunct over the nullable side alone, run in its scan, compares
        // it (`e2.b = 'v1'`), or a join filter does -- a `<`, `<=`, `>` or
        // `>=` with it, bare or cast, as an operand, or a `<>` between it
        // and the other side (RP-1237).
        let strict = |k: &String| {
            equi.iter().any(|(l, r)| l == k || r == k)
                || (equi.is_empty()
                    && matches!(expr_keys.as_slice(), [e]
                        if e.right_strict
                            && expr_key_pair(e).is_some_and(|(l, r, _)| r == *k && l != *k)))
                || (on.is_some()
                    && on_filters.iter().any(|f| match &f.kind {
                        FilterKind::NotEqual(l, r) => l == k || r == k,
                        FilterKind::Inequality => f.inequality_keys.contains(k),
                        _ => false,
                    }))
                || j.nullable_strict.contains(k)
        };
        let key = tested.iter().find(|k| strict(k))?.clone();
        Some((key, tested))
    }

    /// The nullable side's columns a LEFT join's WHERE tests `IS NULL`
    /// where none is the join's key (RP-1130): a null test is not strict,
    /// so `reduce_outer_joins` leaves the join outer, and a qual over the
    /// nullable side cannot drop below it (`distribute_qual_to_rels` delays
    /// it to the join): the join's Filter, a `pushed_down` qual whose
    /// selectivity scales the join's rows after the outer join's clamp
    /// (`calc_joinrel_size_estimate`'s `pselec`). Each conjunct must be
    /// such a test or, beside them, a restriction of the preserved side
    /// pushed to its scan (as [`Self::left_anti_key`]'s), so no other qual
    /// moves the join. Where the ON reads a tested column in its join
    /// clause or a join filter, or is strict in it in a conjunct its
    /// nullable side's scan runs, the join is the anti join
    /// `reduce_outer_joins` makes of it: not this shape. That scan's
    /// filter also holds what the ON reads without being strict in it
    /// (`e2.b IS NULL`), and the side's own WHERE, a pulled-up subquery's
    /// or a view's, which is no qual of the join's (RP-1358): neither
    /// moves the join.
    pub(crate) fn left_null_filter(sel: &secantus_pgplan::Select) -> Option<Vec<String>> {
        use secantus_pgplan::joins::{JoinKind, JoinNode};
        use secantus_pgplan::Statement;
        let Statement::JoinRows(j) = sel.sub.as_ref()?.plan.as_ref() else {
            return None;
        };
        let JoinNode::Join {
            kind: JoinKind::Left,
            left,
            right,
            on: Some(on),
            on_filters,
            equi,
            expr_keys,
            ..
        } = &j.tree
        else {
            return None;
        };
        let JoinNode::Leaf {
            def, plan, columns, ..
        } = right.as_ref()
        else {
            return None;
        };
        let Statement::Select(leaf) = plan.as_ref() else {
            return None;
        };
        if (sel.residual.is_some() && Self::left_null_exprs(sel).is_none())
            || !j.where_filters.is_empty()
            || leaf.residual.is_some()
            || Self::left_anti_key(sel).is_some()
        {
            return None;
        }
        // What the ON reads, its conjuncts the scan of the nullable side
        // runs included.
        let mut on_reads = std::collections::HashSet::new();
        if !secantus_pgplan::joins::expr_reads(on, &mut on_reads) {
            return None;
        }
        for f in on_filters {
            if !secantus_pgplan::joins::expr_reads(&f.expr, &mut on_reads) {
                return None;
            }
        }
        let on_reads_key = |k: &str| {
            on_reads.contains(k)
                || equi.iter().any(|(l, r)| l == k || r == k)
                || expr_keys.iter().any(|e| {
                    e.left_column.as_deref() == Some(k) || e.right_column.as_deref() == Some(k)
                })
                || j.nullable_strict.iter().any(|s| s == k)
                || !columns
                    .iter()
                    .find(|(ck, _)| ck == k)
                    .is_some_and(|(_, out)| leaf.columns.iter().any(|(o, _)| o == out))
        };
        let prefix = format!("{}{}", def.name, secantus_pgplan::joins::SEP);
        let mut keys = Vec::new();
        for c in top_conjuncts(&sel.filter)? {
            match c.iter().collect::<Vec<_>>().as_slice() {
                [(k, bson::Bson::Null)] if k.starts_with(&prefix) => {
                    if on_reads_key(k) {
                        return None;
                    }
                    keys.push((*k).clone());
                }
                _ if held_by_leaf(left, &c) => {}
                _ => return None,
            }
        }
        (!keys.is_empty() || sel.residual.is_some()).then_some(keys)
    }

    /// The expression comparisons a LEFT join's WHERE tests its nullable
    /// side by that are not strict in it (`CASE WHEN k.b IS NULL ...`,
    /// `COALESCE(k.b, 'x') = 'v1'`), so `reduce_outer_joins` leaves the
    /// join outer: quals delayed to the join beside
    /// [`Self::left_null_filter`]'s null tests, its Filter, each a
    /// `pushed_down` qual (RP-1946). `None` where the WHERE holds no such
    /// comparison, or one over another table or not modelled.
    fn left_null_exprs(sel: &secantus_pgplan::Select) -> Option<Vec<secantus_pgplan::ExprQual>> {
        use secantus_pgplan::joins::{JoinKind, JoinNode};
        use secantus_pgplan::Statement;
        sel.residual.as_ref()?;
        let Statement::JoinRows(j) = sel.sub.as_ref()?.plan.as_ref() else {
            return None;
        };
        let JoinNode::Join {
            kind: JoinKind::Left,
            right,
            ..
        } = &j.tree
        else {
            return None;
        };
        let alias = leaf_alias(right)?;
        if !join_exprs_modelled() || !join_exprs_only_of(alias) {
            return None;
        }
        EXPLAIN_JOIN_EXPRS.with(|c| {
            c.borrow()
                .iter()
                .find(|(a, _)| a == alias)
                .and_then(|(_, q)| q.clone())
        })
    }

    /// Whether a LEFT join's WHERE restricts its preserved side alone
    /// (RP-1238): each conjunct reads that side only, so
    /// `distribute_qual_to_rels` makes it that relation's restriction, run
    /// in its scan below the join, and no conjunct is strict in the
    /// nullable side, so `reduce_outer_joins` leaves the join outer. Each
    /// must be one the planner pushed, whole, into the left leaf's filter
    /// (as [`Self::left_anti_key`]'s beside its `IS NULL`), where the scan
    /// prices it; a test of the preserved side `IS NULL` is one such.
    pub(crate) fn left_preserved_filter(sel: &secantus_pgplan::Select) -> bool {
        use secantus_pgplan::joins::{JoinKind, JoinNode};
        use secantus_pgplan::Statement;
        let Some(Statement::JoinRows(j)) = sel.sub.as_ref().map(|s| s.plan.as_ref()) else {
            return false;
        };
        let JoinNode::Join {
            kind: JoinKind::Left,
            left,
            on: Some(_),
            ..
        } = &j.tree
        else {
            return false;
        };
        // Beside them, the WHERE's expression comparisons over the
        // preserved side, each pushed to its scan, which prices them, and
        // re-checked above the join as the residual (RP-423).
        let preserved_exprs = |r: &secantus_pgplan::ColumnExpr| {
            join_exprs_modelled()
                && leaf_alias(left).is_some_and(join_exprs_only_of)
                && residual_conjuncts(r) == Some(join_exprs_count())
        };
        if sel.filter.is_empty()
            || sel.residual.as_ref().is_some_and(|r| !preserved_exprs(r))
            || !j.where_filters.is_empty()
            || j.where_spans_equality
        {
            return false;
        }
        top_conjuncts(&sel.filter).is_some_and(|cs| cs.iter().all(|c| held_by_leaf(left, c)))
    }

    pub(crate) fn nest_loop_estimate(
        &self,
        sel: &secantus_pgplan::Select,
    ) -> Option<NestLoopEstimate> {
        self.nest_loop_estimate_over(sel, None)
    }

    /// [`Self::nest_loop_estimate`] with the join's right side standing for
    /// the joined relation `rel` (RP-978): its cheapest path, rows and
    /// width, never an index scan nor parameterized.
    pub(crate) fn nest_loop_estimate_over(
        &self,
        sel: &secantus_pgplan::Select,
        over: Option<&JoinedRel>,
    ) -> Option<NestLoopEstimate> {
        use secantus_pgplan::joins::{FilterKind, JoinKind, JoinNode, JoinRows};
        use secantus_pgplan::Statement;
        let sub = sel.sub.as_ref()?;
        let Statement::JoinRows(j) = sub.plan.as_ref() else {
            return None;
        };
        if sel.series.is_some()
            || sel.join.is_some()
            || !sel.windows.is_empty()
            || !sel.order.is_empty()
            || sel.limit.is_some()
            || sel.offset != 0
            || !matches!(sel.distinct, secantus_pgplan::Distinct::None)
            || sel.with_ties
            || sel.casts.iter().any(Option::is_some)
            || ((!sel.filter.is_empty() || sel.residual.is_some())
                && !j.where_modelled
                && Self::left_anti_key(sel).is_none())
            || j.where_spans_equality
            || j.where_span_aliases.len() != j.where_filters.len()
        {
            return None;
        }
        let JoinNode::Join {
            kind,
            left,
            right,
            on,
            on_filters,
            equi,
            merged,
            expr_keys,
            ..
        } = &j.tree
        else {
            return None;
        };
        if !equi.is_empty() || !merged.is_empty() || !expr_keys.is_empty() {
            return None;
        }
        // An outer join's ON is its join clause. A WHERE conjunct over its
        // nullable side that rejects NULLs has made the join inner already
        // (`reduce_outer_joins`); one over its preserved side alone is
        // pushed to that side's scan (`distribute_qual_to_rels`), its
        // Filter, and is modelled there (RP-354). Any other WHERE runs
        // above the join, which is not.
        let anti = Self::left_anti_key(sel);
        let left_join = match kind {
            JoinKind::Inner => false,
            JoinKind::Left => {
                let JoinNode::Leaf { def, .. } = left.as_ref() else {
                    return None;
                };
                let prefix = format!("{}{}", def.name, secantus_pgplan::joins::SEP);
                let mut fields = Vec::new();
                filter_fields(&sel.filter, &mut fields)?;
                if anti.is_none()
                    && (!j.where_filters.is_empty()
                        || sel.residual.is_some()
                        || fields.iter().any(|f| !f.starts_with(&prefix)))
                {
                    return None;
                }
                true
            }
            _ => return None,
        };
        // The join's clauses: an ON's conjuncts (RP-354), then the
        // WHERE's; `distribute_qual_to_rels` puts both on the join.
        let filters: Vec<&secantus_pgplan::joins::JoinFilter> = on_filters
            .iter()
            .filter(|_| on.is_some())
            .chain(j.where_filters.iter())
            .collect();
        // An ON conjunct reading a LEFT join's preserved side only stays
        // the join's filter, a restriction clause `clause_selectivity`
        // estimates from that table's statistics (RP-354). One over an
        // inner join's side is pushed to its scan, which is not modelled
        // here; a LEFT join's nullable side's was pushed already.
        let preserved = match left.as_ref() {
            JoinNode::Leaf { def, .. } if left_join => Some(def.name.as_str()),
            _ => None,
        };
        let restriction = |f: &secantus_pgplan::joins::JoinFilter| {
            f.restrict.is_some() && f.aliases.len() == 1 && Some(f.aliases[0].as_str()) == preserved
        };
        if filters.iter().any(|f| {
            !restriction(f)
                && (!matches!(
                    f.kind,
                    FilterKind::Inequality
                        | FilterKind::NotEqual(..)
                        | FilterKind::NotEqualCast(..)
                        | FilterKind::ExprConst { .. }
                ) || f.aliases.len() < 2)
        }) {
            return None;
        }
        // A `<`, `<=`, `>` or `>=` between the sides can be an indexed
        // side's parameterized Index Cond (RP-354), priced below where an
        // operand is that side's plain key and the other reads only the
        // other side (`e.a < k.a`, `e.a + 1 < k.a`); a `<>` never is one
        // (no B-tree strategy). Any other could be one only where an
        // operand is a cast of that side's key (or the index is over an
        // expression), which is not priced: an expression of the side's
        // keys (`e.a < k.a + 1`) matches no column index, so it stays the
        // join's filter over that side's plain scan. A LEFT join's
        // preserved side is never parameterized, so never one.
        let inequalities = || {
            filters
                .iter()
                .filter(|f| !restriction(f) && matches!(f.kind, FilterKind::Inequality))
        };
        let opaque_keys: Vec<&str> = inequalities()
            .flat_map(|f| {
                f.inequality_keys
                    .iter()
                    .filter(|k| !f.bounds.iter().any(|b| b.key == **k))
                    .map(String::as_str)
            })
            .collect();
        // An operand that is not a bare key, which an index over an
        // expression could match.
        let opaque_inequality = inequalities().any(|f| f.bounds.len() < 2);
        let indexes = self.planner_index_relations();
        let project = j.project.as_deref();
        let mut filter_reads = std::collections::HashSet::new();
        for f in &filters {
            if !secantus_pgplan::joins::expr_reads(&f.expr, &mut filter_reads) {
                return None;
            }
        }
        // Each joined key's table and field, for `neqjoinsel`.
        let mut key_columns: Vec<(String, String, String)> = Vec::new();
        // Each side's table, its keys' stored fields and SQL names, and
        // the fields it reads.
        let mut leaves: Vec<SideLeaf> = Vec::new();
        // `preserved_side`: a LEFT join's outer relation, always the
        // loop's outer, its own cheapest path whatever it is.
        let mut side = |node: &JoinNode,
                        preserved_side: bool|
         -> Option<(Estimate, i64, Option<ScanIndex>)> {
            let JoinNode::Leaf { plan, def, columns } = node else {
                return None;
            };
            let Statement::Select(leaf) = plan.as_ref() else {
                return None;
            };
            // A side no `<`, `<=`, `>` or `>=` reads has no parameterized
            // path (a `<>` is never an index qual): its only paths are its
            // restriction's, the cheapest of which -- an index path where
            // that wins -- is the loop's side (`set_cheapest`, RP-1068).
            let unparameterized = !preserved_side
                && !inequalities().any(|f| {
                    f.bounds
                        .iter()
                        .any(|b| columns.iter().any(|(k, _)| *k == b.key))
                        || f.inequality_keys
                            .iter()
                            .any(|k| columns.iter().any(|(c, _)| c == k))
                });
            // A residual is priced where it is the expression comparisons
            // the join's WHERE (or an inner join's ON) pushed to this scan
            // (RP-423), as a hash join's side prices it (RP-2128): over a
            // table with no index, whose one path is its Seq Scan, the
            // comparisons its Filter.
            let exprs = match &leaf.residual {
                None => Vec::new(),
                Some(_) if !indexes.iter().any(|ix| ix.table.name == leaf.table) => {
                    join_exprs_of(leaf_alias(node)?)?
                }
                Some(_) => return None,
            };
            if leaf.sub.is_some()
                || leaf.series.is_some()
                || leaf.join.is_some()
                || !leaf.windows.is_empty()
                || !leaf.order.is_empty()
                || leaf.limit.is_some()
                || leaf.offset != 0
                || !matches!(leaf.distinct, secantus_pgplan::Distinct::None)
                || leaf.casts.iter().any(Option::is_some)
                // An indexed table's own filter may be an index scan's,
                // priced below only on a LEFT join's preserved side, or
                // where no conjunct of it is an index qual (a `<>`, RP-918).
                || (indexes.iter().any(|ix| ix.table.name == leaf.table)
                    && !preserved_side
                    && (columns.iter().any(|(k, _)| opaque_keys.contains(&k.as_str()))
                        || (opaque_inequality
                            && indexes
                                .iter()
                                .any(|ix| ix.table.name == leaf.table && ix.keys.contains(&0)))
                        || (!leaf.filter.is_empty()
                            && !self.own_quals(&leaf.table, &leaf.filter).is_some_and(|q| {
                                unparameterized
                                    || q.iter().all(|(_, q)| matches!(q, costsize::Qual::Ne))
                                    || own_bounds_only(&q)
                                    || self.quals_index_one_column(&leaf.table, &leaf.filter, &q)
                            }))))
            {
                return None;
            }
            // A leaf row's field as the table stores it: a primary key's
            // column is the stored `_id`.
            let table = self.lookup(&leaf.table)?;
            let stored = |f: &str| -> Option<String> {
                let c = def.columns.iter().find(|c| c.field() == f)?;
                table.field_of(&c.name)
            };
            // A column only the scan's own WHERE conjuncts read is not in
            // its target list (`build_base_rel_tlists`): it carries what
            // the query above the join and the join's clauses read
            // (RP-1038).
            let read: Vec<String> = columns
                .iter()
                .filter(|(key, _)| {
                    removed_read_key(key)
                        || JoinRows::carries(project, key)
                            && (project.is_none()
                                || j.needed.contains(key)
                                || filter_reads.contains(key))
                })
                .map(|(_, f)| stored(f))
                .collect::<Option<_>>()?;
            let above: Vec<String> = columns
                .iter()
                .filter(|(key, _)| j.needed.contains(key) || project.is_none())
                .map(|(_, f)| stored(f))
                .collect::<Option<_>>()?;
            // A side's own cheapest path may be an index path though a
            // join clause could parameterize it too: `add_path` keeps both,
            // and the loop weighs each (RP-1124).
            let (scan, index) = if exprs.is_empty() {
                self.scan_estimate(&leaf.table, &leaf.filter, &read)?
            } else {
                self.residual_scan_path(&leaf.table, &leaf.filter, &exprs, &read, &[])?
            };
            let (width, None) = self.scan_estimate(&leaf.table, &Document::new(), &above)? else {
                return None;
            };
            let mut keys = Vec::new();
            for (key, f) in columns {
                key_columns.push((key.clone(), leaf.table.clone(), stored(f)?));
                let name = def.columns.iter().find(|c| c.field() == *f)?.name.clone();
                keys.push((key.clone(), stored(f)?, name));
            }
            // Only a parameterized index scan reads them; the check above
            // has refused an indexed inner whose quals are not modelled.
            let quals = if preserved_side {
                Vec::new()
            } else {
                self.own_quals(&leaf.table, &leaf.filter)
                    .unwrap_or_default()
            };
            // Its own index quals on the column the join bounds join that
            // scan's Index Cond (RP-979, RP-1124): their selectivity, and
            // not its filters' (RP-1244), scales the parameterized scan's.
            let index_sel = if quals.is_empty() {
                HashMap::new()
            } else {
                self.own_index_selectivity(&leaf.table, &leaf.filter)?
            };
            leaves.push(SideLeaf {
                table: leaf.table.clone(),
                keys,
                read,
                quals,
                index_sel,
            });
            Some((scan, width.3, index))
        };
        let (a, a_above, a_index) = side(left, left_join)?;
        let (b, b_above, b_index) = match (side(right, false), over) {
            (Some(_), Some(rel)) => (rel.est, rel.above, None),
            (side, _) => side?,
        };
        let qual: f64 = filters
            .iter()
            .map(|f| f.ops * costsize::CPU_OPERATOR_COST)
            .sum();
        // A hashed IN list's table, built once at the join's startup. Only
        // a restriction kept on the join may hold one, so it is the same
        // on every path, the parameterized one included; one in a clause
        // movable into the inner's scan would be that scan's startup.
        if filters
            .iter()
            .any(|f| !restriction(f) && f.startup_ops > 0.0)
        {
            return None;
        }
        let qual_startup: f64 = filters
            .iter()
            .map(|f| f.startup_ops * costsize::CPU_OPERATOR_COST)
            .sum();
        // `clauselist_selectivity`: the conjuncts' product, in order. A
        // `<>` (or IS DISTINCT FROM) is `neqjoinsel`, one minus
        // `eqjoinsel` over the two columns' statistics; one never
        // analysed is not modelled here. A restriction is its table's
        // `clause_selectivity`, except that one bound of a column against
        // a constant joins the range clauses (`addRangeClause`), which are
        // multiplied in last, a column's two bounds as one range.
        let mut sel_factor = 1.0_f64;
        let mut ranges: Vec<Document> = Vec::new();
        let mut exprs: Vec<secantus_pgplan::ExprQual> = Vec::new();
        for f in &filters {
            if let (true, Some(r)) = (restriction(f), &f.restrict) {
                if !r.exprs.is_empty() {
                    exprs.extend(r.exprs.iter().cloned());
                } else if single_bound(&r.filter) {
                    ranges.push(r.filter.clone());
                } else {
                    let _patterns = with_explain_patterns(&r.patterns);
                    sel_factor *=
                        self.restriction_selectivity(&leaves.first()?.table, &r.filter)?;
                }
                continue;
            }
            let s = match &f.kind {
                FilterKind::Inequality => 1.0 / 3.0,
                FilterKind::NotEqual(l, r) => {
                    let stats = |k: &str| {
                        let (_, table, field) = key_columns.iter().find(|(c, _, _)| c == k)?;
                        self.analysed_key(table, field)
                    };
                    neqjoinsel(&stats(l)?, &stats(r)?)?
                }
                FilterKind::NotEqualCast(l, r) => neqjoinsel_cast(self, &key_columns, l, r)?,
                FilterKind::ExprConst { negate } => {
                    secantus_pgplan::joins::expr_const_selectivity(*negate)
                }
                _ => return None,
            };
            sel_factor *= s;
        }
        if !ranges.is_empty() {
            let filter = match ranges.len() {
                1 => ranges.remove(0),
                _ => bson::doc! { "$and": ranges },
            };
            sel_factor *= self.restriction_selectivity(&leaves.first()?.table, &filter)?;
        }
        // An expression's comparisons, as a single relation's scan
        // estimates them: no statistics, two bounds on one expression a
        // range (RP-354).
        if !exprs.is_empty() {
            sel_factor *= self.restriction_expr_selectivity(&leaves.first()?.table, &exprs)?;
        }
        // Each side as the inner of a nested loop through its index,
        // parameterized by the other side's row: `param[0]` is `b` inner
        // (a LEFT join's nullable side), `param[1]` is `a`.
        let mut param: [Option<secantus_pgplan::joincost::ParamInner>; 2] = [None, None];
        let mut param_scans: [Option<ParamScan>; 2] = [None, None];
        let [la, lb] = leaves.as_slice() else {
            return None;
        };
        // A restriction on the outer side is not movable into the inner's
        // scan (`join_clause_is_movable_into`): it stays the join's
        // filter, checked on each pair the scan returns.
        let movable: Vec<&secantus_pgplan::joins::JoinFilter> = filters
            .iter()
            .copied()
            .filter(|f| !restriction(f))
            .collect();
        let kept: f64 = filters
            .iter()
            .filter(|f| restriction(f))
            .map(|f| f.ops * costsize::CPU_OPERATOR_COST)
            .sum();
        for (slot, (inner_leaf, outer_leaf, outer_rows, inner_rows)) in
            [(lb, la, a.2, b.2), (la, lb, b.2, a.2)]
                .into_iter()
                .enumerate()
        {
            if left_join && slot == 1 {
                break;
            }
            // A joined relation's paths are not parameterized here.
            if over.is_some() && slot == 0 {
                continue;
            }
            // `get_parameterized_baserel_size`: the join clauses moved
            // into the scan, estimated as restrictions of the inner.
            let param_sel = param_selectivity(self, inner_leaf, &movable, &key_columns)?;
            let found = self.param_index_inner(
                inner_leaf,
                &movable,
                outer_rows,
                inner_rows * param_sel,
                inner_rows,
            );
            match found {
                ParamFound::None => {}
                ParamFound::Unmodelled => return None,
                ParamFound::Scan(mut p, scan) => {
                    p.qual = kept;
                    p.memo = self.memo_key(outer_leaf, inner_leaf, &movable, outer_rows)?;
                    param[slot] = Some(p);
                    param_scans[slot] = Some(*scan);
                }
            }
        }
        // An anti join (RP-908): `compute_semi_anti_join_factors` over
        // its `<>` clauses, whose `neqjoinsel` for JOIN_ANTI is the share
        // of the outer operand not NULL; `final_cost_nestloop` stops each
        // outer row's inner scan at its first match, and
        // `calc_joinrel_size_estimate` keeps the outer rows matching none.
        if anti.is_some() {
            if param.iter().any(Option::is_some) || qual_startup != 0.0 {
                return None;
            }
            // A `<`, `<=`, `>` or `>=` is `DEFAULT_INEQ_SEL` at JOIN_ANTI
            // as at JOIN_INNER (`scalarltjoinsel`, RP-1237).
            let mut jselec = 1.0_f64;
            for f in &filters {
                jselec *= match &f.kind {
                    FilterKind::NotEqual(l, _) => {
                        let (_, table, field) = key_columns.iter().find(|(c, _, _)| c == l)?;
                        1.0 - self.analysed_key(table, field)?.null_frac
                    }
                    FilterKind::Inequality => secantus_pgplan::colstats::DEFAULT_INEQ_SEL,
                    _ => return None,
                };
            }
            let match_count = if jselec > 0.0 {
                (sel_factor * b.2 / jselec).max(1.0)
            } else {
                1.0
            };
            let plan = secantus_pgplan::joincost::cheapest_nest_loop_anti(
                a,
                b,
                qual,
                (jselec, match_count),
            );
            let rows = costsize::clamp_row_est(a.2 * (1.0 - jselec));
            return Some((
                plan,
                a,
                b,
                (plan.startup, plan.total, rows, a_above + b_above),
                None,
                [a_index, b_index],
            ));
        }
        let plan = secantus_pgplan::joincost::cheapest_nest_loop_param(
            a,
            b,
            qual,
            qual_startup,
            param,
            left_join,
        );
        let rows = if left_join {
            // `calc_joinrel_size_estimate`'s JOIN_LEFT: never fewer rows
            // than the outer side.
            (a.2 * b.2 * sel_factor).max(a.2)
        } else {
            a.2 * b.2 * sel_factor
        };
        let rows = costsize::clamp_row_est(rows);
        let join = (plan.startup, plan.total, rows, a_above + b_above);
        let (mut a_index, mut b_index) = (a_index, b_index);
        let (a, b, scan) = if plan.param {
            let slot = usize::from(plan.b_outer);
            // The inner is its parameterized scan, not its own path.
            if plan.b_outer {
                a_index = None;
            } else {
                b_index = None;
            }
            let p = param[slot]?;
            let est = |e: Estimate| (p.startup, p.total, p.rows, e.3);
            let mut scan = param_scans[slot].take();
            if let Some(s) = scan.as_mut() {
                s.memoize = plan.memoize;
            }
            if plan.b_outer {
                (est(a), b, scan)
            } else {
                (a, est(b), scan)
            }
        } else {
            (a, b, None)
        };
        // The preserved side is the loop's outer, never moved.
        if left_join && a_index.is_some() && plan.b_outer {
            return None;
        }
        Some((plan, a, b, join, scan, [a_index, b_index]))
    }

    /// A left-deep chain of Nested Loops over three to eight tables'
    /// sequential scans, written `a JOIN b ON .. JOIN c ON ..`, every
    /// clause a `<`, `<=`, `>` or `>=` (`DEFAULT_INEQ_SEL`) or a `<>`
    /// between two analysed columns (`neqjoinsel`) linking two of them
    /// (RP-354). A table with an index has no filter of its own and its
    /// clauses link it to one other table, whose rows parameterize its
    /// index scan as an inner (with its Memoize, as the two-table
    /// estimate prices them). `standard_join_search` as
    /// PostgreSQL runs it: `join_search_one_level` builds each level's
    /// join relations, in order, from each relation of the level below
    /// with each table a clause links it to (a level-two pair once, in
    /// FROM order) and then, from level four, from bushy pairs of two
    /// lower levels' relations a clause links. `make_join_rel` weighs each
    /// pair both ways into the one relation's path list
    /// ([`joincost::cheapest_nest_loop_of_param`]); its rows are set once, by the
    /// first pair built (`build_join_rel`, `calc_joinrel_size_estimate`).
    /// A relation's width is the columns read above it
    /// (`build_joinrel_tlist`): the query's, and a clause's to a table
    /// outside it. `None` -- zeros -- unless every join PostgreSQL keeps
    /// joins one table above the relation below it (a left-deep tree).
    /// The joins come back lowest first, in the order PostgreSQL keeps
    /// (RP-919), which [`Self::nest_loop_chain_order`] gives the tree.
    /// (`join_collapse_limit` keeps more than eight from being searched
    /// as one.)
    pub(crate) fn nest_loop_chain_estimate(
        &self,
        sel: &secantus_pgplan::Select,
    ) -> Option<NestLoopTree> {
        self.nest_loop_chain(sel)
    }

    /// The tree of the chain's joins PostgreSQL's search keeps, each table
    /// by its index in the written chain, when it is not the written
    /// left-deep one (RP-919).
    pub(crate) fn nest_loop_chain_order(
        &self,
        sel: &secantus_pgplan::Select,
    ) -> Option<NestLoopTree> {
        let tree = self.nest_loop_chain(sel)?;
        (!tree.is_written()).then_some(tree)
    }

    /// `sel` with its chain of inner joins in the order PostgreSQL's
    /// search keeps ([`Self::nest_loop_chain_order`]), so its rows come
    /// out of that plan's loops and EXPLAIN prints its tree (RP-919). Each
    /// ON's clauses move, each alone, to the lowest join holding the tables
    /// it reads (`distribute_qual_to_rels`), those landing on one join
    /// ANDed; a WHERE stays the query's. `None` where the order is the
    /// written one. With it, each new join's clauses, bottom first, as
    /// `(written join, place in its ON, its ON's clause count)`, both joins
    /// counted from the bottom (`join_conds`' post-order).
    pub(crate) fn reorder_nest_loop_chain(
        &self,
        sel: &secantus_pgplan::Select,
    ) -> Option<(secantus_pgplan::Select, Vec<Vec<PlacedClause>>)> {
        use secantus_pgplan::joins::{JoinKind, JoinNode};
        use secantus_pgplan::Statement;
        let order = self.nest_loop_chain_order(sel)?;
        let sub = sel.sub.as_ref()?;
        let Statement::JoinRows(j) = sub.plan.as_ref() else {
            return None;
        };
        // The written spine: its tables bottom first, and each ON's
        // clauses, each with the tables it reads (`distribute_qual_to_rels`
        // places each alone).
        struct On {
            /// The written join, counted from the bottom.
            written: usize,
            /// Its place among that ON's clauses.
            at: usize,
            /// That ON's clause count, and the ON itself.
            of: usize,
            whole: Option<secantus_pgplan::ColumnExpr>,
            filter: secantus_pgplan::joins::JoinFilter,
        }
        let mut leaves: Vec<JoinNode> = Vec::new();
        let mut ons: Vec<On> = Vec::new();
        let mut node = &j.tree;
        let mut depth = 0;
        while let JoinNode::Join {
            kind: JoinKind::Inner,
            left,
            right,
            on,
            on_filters,
            ..
        } = node
        {
            leaves.push(right.as_ref().clone());
            if on.is_some() {
                if on_filters.is_empty() {
                    return None;
                }
                for (at, f) in on_filters.iter().enumerate() {
                    ons.push(On {
                        written: depth,
                        at,
                        of: on_filters.len(),
                        whole: on.clone(),
                        filter: f.clone(),
                    });
                }
            }
            depth += 1;
            node = left;
        }
        for o in &mut ons {
            o.written = depth - 1 - o.written;
        }
        // Bottom first, each ON's clauses in their written order.
        ons.sort_by_key(|o| (o.written, o.at));
        leaves.push(node.clone());
        leaves.reverse();
        let alias = |n: &JoinNode| -> Option<String> {
            let JoinNode::Leaf { def, .. } = n else {
                return None;
            };
            Some(def.name.clone())
        };
        let keys = |n: &JoinNode| -> Vec<String> {
            match n {
                JoinNode::Leaf { columns, .. } => columns.iter().map(|(k, _)| k.clone()).collect(),
                JoinNode::Join {
                    left_keys,
                    right_keys,
                    ..
                } => left_keys.iter().chain(right_keys).cloned().collect(),
                JoinNode::Lateral { .. } => Vec::new(),
            }
        };
        // The tree bottom up, each clause on the lowest join holding the
        // tables it reads; `from` in post-order, as `join_conds` counts.
        #[allow(clippy::too_many_arguments)]
        fn build(
            t: &NestLoopTree,
            leaves: &[JoinNode],
            ons: &[On],
            placed: &mut [bool],
            from: &mut Vec<Vec<PlacedClause>>,
            alias: &dyn Fn(&JoinNode) -> Option<String>,
            keys: &dyn Fn(&JoinNode) -> Vec<String>,
        ) -> Option<(JoinNode, Vec<String>)> {
            let (l, r) = match t {
                NestLoopTree::Leaf(i) => {
                    let leaf = leaves.get(*i)?.clone();
                    let a = alias(&leaf)?;
                    return Some((leaf, vec![a]));
                }
                NestLoopTree::Join(_, l, r) => (l, r),
            };
            let (left, mut held) = build(l, leaves, ons, placed, from, alias, keys)?;
            let (right, more) = build(r, leaves, ons, placed, from, alias, keys)?;
            held.extend(more);
            let here: Vec<usize> = (0..ons.len())
                .filter(|&i| !placed[i] && ons[i].filter.aliases.iter().all(|a| held.contains(a)))
                .collect();
            for &i in &here {
                placed[i] = true;
            }
            let mut on = None;
            let mut on_aliases: Vec<String> = Vec::new();
            let mut on_filters = Vec::new();
            // One written ON whole keeps its own expression.
            let whole = here.first().is_some_and(|&f| {
                let o = &ons[f];
                here.len() == o.of && here.iter().all(|&i| ons[i].written == o.written)
            });
            for &i in &here {
                let o = &ons[i];
                on = if whole {
                    o.whole.clone()
                } else {
                    match on {
                        None => Some(o.filter.expr.clone()),
                        Some(e) => Some(secantus_pgplan::and_row_exprs(&e, &o.filter.expr)?),
                    }
                };
                for a in &o.filter.aliases {
                    if !on_aliases.contains(a) {
                        on_aliases.push(a.clone());
                    }
                }
                on_filters.push(o.filter.clone());
            }
            from.push(
                here.iter()
                    .map(|&i| (ons[i].written, ons[i].at, ons[i].of))
                    .collect(),
            );
            let (left_keys, right_keys) = (keys(&left), keys(&right));
            let node = JoinNode::Join {
                kind: JoinKind::Inner,
                left: Box::new(left),
                right: Box::new(right),
                on_other: on.is_some(),
                on,
                on_aliases,
                on_filters,
                equi: Vec::new(),
                equi_reversed: Vec::new(),
                merged: Vec::new(),
                expr_keys: Vec::new(),
                ec: None,
                left_keys,
                right_keys,
            };
            Some((node, held))
        }
        let mut placed = vec![false; ons.len()];
        let mut from = Vec::new();
        let (tree, held) = build(&order, &leaves, &ons, &mut placed, &mut from, &alias, &keys)?;
        if held.len() != leaves.len() {
            return None;
        }
        if placed.iter().any(|p| !p) {
            return None;
        }
        let mut j = j.clone();
        j.tree = tree;
        let mut out = sel.clone();
        let mut s = sub.clone();
        s.plan = Box::new(Statement::JoinRows(j));
        out.sub = Some(s);
        Some((out, from))
    }

    fn nest_loop_chain(&self, sel: &secantus_pgplan::Select) -> Option<NestLoopTree> {
        use secantus_pgplan::joins::{FilterKind, JoinFilter, JoinKind, JoinNode, JoinRows};
        use secantus_pgplan::Statement;
        let sub = sel.sub.as_ref()?;
        let Statement::JoinRows(j) = sub.plan.as_ref() else {
            return None;
        };
        if sel.series.is_some()
            || sel.join.is_some()
            || !sel.windows.is_empty()
            || sel.limit.is_some_and(|l| l < 0)
            || sel.offset < 0
            || !matches!(sel.distinct, secantus_pgplan::Distinct::None)
            || sel.with_ties
            || sel.casts.iter().any(Option::is_some)
            || ((!sel.filter.is_empty() || sel.residual.is_some()) && !j.where_modelled)
            || j.where_spans_equality
        {
            return None;
        }
        // An inner join with an ON of its own clauses only, or a comma
        // join's with none (its clauses the WHERE's, RP-919), no column it
        // could hash or merge on.
        fn inner_join(
            node: &JoinNode,
        ) -> Option<(&JoinNode, &JoinNode, &[secantus_pgplan::joins::JoinFilter])> {
            let JoinNode::Join {
                kind: JoinKind::Inner,
                left,
                right,
                on,
                on_filters,
                equi,
                merged,
                expr_keys,
                ..
            } = node
            else {
                return None;
            };
            if !equi.is_empty()
                || !merged.is_empty()
                || !expr_keys.is_empty()
                || (on.is_none() && !on_filters.is_empty())
            {
                return None;
            }
            Some((left.as_ref(), right.as_ref(), on_filters.as_slice()))
        }
        // The left spine: each join's ON, and the tables from the
        // bottom's two upward.
        let mut nodes: Vec<&JoinNode> = Vec::new();
        let mut filter_lists: Vec<&[JoinFilter]> = Vec::new();
        let mut node = &j.tree;
        while let Some((lower, leaf, filters)) = inner_join(node) {
            nodes.push(leaf);
            filter_lists.push(filters);
            node = lower;
        }
        nodes.push(node);
        nodes.reverse();
        filter_lists.reverse();
        let n = nodes.len();
        if !(3..=8).contains(&n) {
            return None;
        }
        let indexes = self.planner_index_relations();
        let project = j.project.as_deref();
        // Each table: its alias, the stored table, its keys with their
        // stored fields, and the fields its scan reads.
        struct Leaf<'n> {
            alias: &'n str,
            table: &'n str,
            filter: &'n Document,
            keys: Vec<(&'n str, String)>,
            /// Each key's SQL column, in `keys`' order.
            names: Vec<String>,
            read: Vec<String>,
            indexed: bool,
        }
        let mut leaves: Vec<Leaf> = Vec::new();
        for node in nodes.iter().copied() {
            let JoinNode::Leaf { plan, def, columns } = node else {
                return None;
            };
            let Statement::Select(leaf) = plan.as_ref() else {
                return None;
            };
            if leaf.residual.is_some()
                || leaf.sub.is_some()
                || leaf.series.is_some()
                || leaf.join.is_some()
                || !leaf.windows.is_empty()
                || !leaf.order.is_empty()
                || leaf.limit.is_some()
                || leaf.offset != 0
                || !matches!(leaf.distinct, secantus_pgplan::Distinct::None)
                || leaf.casts.iter().any(Option::is_some)
            {
                return None;
            }
            // An indexed table's own filter could be an index scan's path;
            // without one its index serves only as an inner's
            // parameterized by the rows of the others, priced below.
            let indexed = indexes.iter().any(|ix| ix.table.name == leaf.table);
            if indexed && !leaf.filter.is_empty() {
                return None;
            }
            let table = self.lookup(&leaf.table)?;
            let mut keys = Vec::new();
            let mut names = Vec::new();
            for (key, f) in columns {
                let c = def.columns.iter().find(|c| c.field() == *f)?;
                keys.push((key.as_str(), table.field_of(&c.name)?));
                names.push(c.name.clone());
            }
            let read = keys
                .iter()
                .filter(|(key, _)| JoinRows::carries(project, key) || removed_read_key(key))
                .map(|(_, f)| f.clone())
                .collect();
            leaves.push(Leaf {
                alias: def.name.as_str(),
                table: leaf.table.as_str(),
                filter: &leaf.filter,
                keys,
                names,
                read,
                indexed,
            });
        }
        // Each clause: its cost a row, the tables it links (a bit each,
        // in FROM order), the keys it reads and its selectivity.
        struct Clause<'k> {
            qual: f64,
            set: u32,
            keys: Vec<&'k str>,
            sel: f64,
            filter: &'k JoinFilter,
        }
        let stats = |k: &str| {
            let leaf = leaves
                .iter()
                .find(|l| l.keys.iter().any(|(key, _)| *key == k))?;
            let (_, field) = leaf.keys.iter().find(|(key, _)| *key == k)?;
            self.analysed_key(leaf.table, field)
        };
        let key_columns: Vec<(String, String, String)> = leaves
            .iter()
            .flat_map(|l| {
                l.keys
                    .iter()
                    .map(|(key, field)| (key.to_string(), l.table.to_string(), field.clone()))
            })
            .collect();
        let mut clauses: Vec<Clause> = Vec::new();
        // A WHERE conjunct over two tables joins them as an ON's would:
        // `deconstruct_jointree` makes an inner join's WHERE and ON quals
        // one list, each evaluated at the lowest join holding its tables.
        for f in filter_lists
            .iter()
            .copied()
            .flatten()
            .chain(j.where_filters.iter())
        {
            let secantus_pgplan::ColumnExpr::Row { fields, .. } = &f.expr else {
                return None;
            };
            if f.restrict.is_some() || f.aliases.len() != 2 {
                return None;
            }
            let sel = match &f.kind {
                FilterKind::Inequality => 1.0 / 3.0,
                FilterKind::NotEqual(l, r) => neqjoinsel(&stats(l)?, &stats(r)?)?,
                FilterKind::NotEqualCast(l, r) => neqjoinsel_cast(self, &key_columns, l, r)?,
                FilterKind::ExprConst { negate } => {
                    secantus_pgplan::joins::expr_const_selectivity(*negate)
                }
                _ => return None,
            };
            let mut set = 0u32;
            for alias in &f.aliases {
                set |= 1 << leaves.iter().position(|l| l.alias == alias)?;
            }
            if set.count_ones() != 2 {
                return None;
            }
            clauses.push(Clause {
                qual: f.ops * costsize::CPU_OPERATOR_COST,
                set,
                keys: fields.iter().map(|(_, k, _)| k.as_str()).collect(),
                sel,
                filter: f,
            });
        }
        // The clauses must link every table: a relation with none to the
        // tables outside it is a clauseless join, not modelled.
        let full = (1u32 << n) - 1;
        let mut reached = 1u32;
        loop {
            let next = clauses
                .iter()
                .filter(|c| c.set & reached != 0)
                .fold(reached, |acc, c| acc | c.set);
            if next == reached {
                break;
            }
            reached = next;
        }
        if reached != full {
            return None;
        }
        let scans: Vec<Estimate> = leaves
            .iter()
            .map(|l| match self.scan_estimate(l.table, l.filter, &l.read)? {
                (e, None) => Some(e),
                _ => None,
            })
            .collect::<Option<_>>()?;
        // Each indexed table's scan parameterized by the one table its
        // clauses link it to (`create_index_paths`' join clauses), as the
        // two-table estimate prices it: `get_loop_count` is that table's
        // own rows whichever relation holding it is the loop's outer, and
        // every clause moves into the scan, so the join checks none. A
        // table linked to two or more would have paths parameterized by
        // each and by both, and joins of it parameterized by the rest,
        // which are not modelled.
        let side_leaf = |l: &Leaf| SideLeaf {
            table: l.table.to_string(),
            keys: l
                .keys
                .iter()
                .zip(&l.names)
                .map(|((k, f), name)| (k.to_string(), f.clone(), name.clone()))
                .collect(),
            read: l.read.clone(),
            // A chain's indexed table has no filter of its own.
            quals: Vec::new(),
            index_sel: HashMap::new(),
        };
        let mut params: Vec<Option<(u32, secantus_pgplan::joincost::ParamInner, ParamScan)>> =
            vec![None; n];
        for (i, l) in leaves.iter().enumerate() {
            if !l.indexed {
                continue;
            }
            let own: Vec<&Clause> = clauses.iter().filter(|c| c.set & (1 << i) != 0).collect();
            let other = own.first()?.set & !(1 << i);
            if own.iter().any(|c| c.set & !(1 << i) != other) {
                return None;
            }
            let movable: Vec<&JoinFilter> = own.iter().map(|c| c.filter).collect();
            // An operand that is not this table's bare key could match an
            // index over an expression, or a cast of the key: not priced.
            let inequalities = || {
                movable
                    .iter()
                    .filter(|f| matches!(f.kind, FilterKind::Inequality))
            };
            let opaque_key = inequalities().any(|f| {
                f.inequality_keys.iter().any(|k| {
                    !f.bounds.iter().any(|b| b.key == *k) && l.keys.iter().any(|(key, _)| key == k)
                })
            });
            let expression_index = indexes
                .iter()
                .any(|ix| ix.table.name == l.table && ix.keys.contains(&0));
            if opaque_key || (expression_index && inequalities().any(|f| f.bounds.len() < 2)) {
                return None;
            }
            let t = other.trailing_zeros() as usize;
            let (inner, outer) = (side_leaf(l), side_leaf(&leaves[t]));
            let param_sel = param_selectivity(self, &inner, &movable, &key_columns)?;
            let outer_rows = scans[t].2;
            match self.param_index_inner(
                &inner,
                &movable,
                outer_rows,
                scans[i].2 * param_sel,
                scans[i].2,
            ) {
                ParamFound::None => {}
                ParamFound::Unmodelled => return None,
                ParamFound::Scan(mut p, scan) => {
                    p.memo = self.memo_key(&outer, &inner, &movable, outer_rows)?;
                    params[i] = Some((other, p, *scan));
                }
            }
        }
        // `b`'s scan parameterized by a relation of `a`, as `b`'s inner.
        let param_of = |a: u32, b: u32| {
            if b.count_ones() != 1 {
                return None;
            }
            let (by, p, _) = params[b.trailing_zeros() as usize].as_ref()?;
            (a & by != 0).then_some(*p)
        };
        // The width of the columns of the tables in `set` read above it.
        let width = |set: u32| -> Option<i64> {
            let mut total = 0;
            for (i, l) in leaves.iter().enumerate() {
                if set & (1 << i) == 0 {
                    continue;
                }
                let above: Vec<String> = l
                    .keys
                    .iter()
                    .filter(|(key, _)| {
                        project.is_none()
                            || j.needed.iter().any(|n| n == key)
                            || clauses
                                .iter()
                                .any(|c| c.set & !set != 0 && c.keys.contains(key))
                    })
                    .map(|(_, f)| f.clone())
                    .collect();
                let (e, None) = self.scan_estimate(l.table, &Document::new(), &above)? else {
                    return None;
                };
                total += e.3;
            }
            Some(total)
        };
        // The clauses joining `a` to `b`: their cost a row and their
        // selectivity.
        let restrict = |a: u32, b: u32| -> (f64, f64) {
            let mut qual = 0.0;
            let mut sel_factor = 1.0;
            for c in &clauses {
                if c.set & a != 0 && c.set & b != 0 && c.set & !(a | b) == 0 {
                    qual += c.qual;
                    sel_factor *= c.sel;
                }
            }
            (qual, sel_factor)
        };
        let linked = |a: u32, b: u32| clauses.iter().any(|c| c.set & a != 0 && c.set & b != 0);
        // Each relation: its estimate (its cheapest-total path's costs),
        // its paths `(startup, total)` in `add_path`'s order, and for a
        // join each path's nested loop and the pair it was built from.
        // Under a LIMIT a relation keeps a path cheaper to start beside a
        // cheaper one in total (`consider_startup`, RP-919).
        use secantus_pgplan::joincost::{NestLoopInput, NestLoopKept};
        struct Rel {
            est: Estimate,
            paths: Vec<(f64, f64)>,
            cheapest: usize,
            kept: Vec<(NestLoopKept, (u32, u32))>,
        }
        let startup_counts = sel.limit.is_some();
        let input = |r: &Rel| NestLoopInput {
            paths: r.paths.clone(),
            cheapest: r.cheapest,
            rows: r.est.2,
            width: r.est.3,
        };
        let mut rels: std::collections::HashMap<u32, Rel> = (0..n)
            .map(|i| {
                let e = scans[i];
                (
                    1u32 << i,
                    Rel {
                        est: e,
                        paths: vec![(e.0, e.1)],
                        cheapest: 0,
                        kept: Vec::new(),
                    },
                )
            })
            .collect();
        let mut levels: Vec<Vec<u32>> = vec![Vec::new(), (0..n).map(|i| 1u32 << i).collect()];
        for level in 2..=n {
            // `make_join_rel`'s calls, in `join_search_one_level`'s order.
            // A proper subset of linked tables always has a clause to one
            // outside it, so no relation takes the clauseless branch.
            let mut calls: Vec<(u32, u32)> = Vec::new();
            for (at, &old) in levels[level - 1].iter().enumerate() {
                let first = if level == 2 { at + 1 } else { 0 };
                for &other in &levels[1][first..] {
                    if old & other == 0 && linked(old, other) {
                        calls.push((old, other));
                    }
                }
            }
            let mut k = 2;
            while k <= level - k {
                let other_level = level - k;
                for (at, &old) in levels[k].iter().enumerate() {
                    let first = if k == other_level { at + 1 } else { 0 };
                    for &other in &levels[other_level][first..] {
                        if old & other == 0 && linked(old, other) {
                            calls.push((old, other));
                        }
                    }
                }
                k += 1;
            }
            let mut made: Vec<u32> = Vec::new();
            for &(a, b) in &calls {
                if !made.contains(&(a | b)) {
                    made.push(a | b);
                }
            }
            for &set in &made {
                let built: Vec<(u32, u32)> = calls
                    .iter()
                    .copied()
                    .filter(|&(a, b)| a | b == set)
                    .collect();
                let pairs: Vec<(NestLoopInput, NestLoopInput, f64)> = built
                    .iter()
                    .map(|&(a, b)| (input(&rels[&a]), input(&rels[&b]), restrict(a, b).0))
                    .collect();
                let pair_params: Vec<[Option<secantus_pgplan::joincost::ParamInner>; 2]> = built
                    .iter()
                    .map(|&(a, b)| [param_of(a, b), param_of(b, a)])
                    .collect();
                let (a, b) = built[0];
                let rows =
                    costsize::clamp_row_est(rels[&a].est.2 * rels[&b].est.2 * restrict(a, b).1);
                let kept = secantus_pgplan::joincost::nest_loop_pathlist(
                    &pairs,
                    &pair_params,
                    startup_counts,
                )?;
                let paths: Vec<(f64, f64)> = kept
                    .iter()
                    .map(|k| (k.plan.startup, k.plan.total))
                    .collect();
                let cheapest = secantus_pgplan::joincost::cheapest_total_of(&paths)?;
                let (s0, t0) = paths[cheapest];
                rels.insert(
                    set,
                    Rel {
                        est: (s0, t0, rows, width(set)?),
                        paths,
                        cheapest,
                        kept: kept.into_iter().map(|k| (k, built[k.pair])).collect(),
                    },
                );
            }
            levels.push(made);
        }
        // The top's path: its cheapest in total or, under a LIMIT, the one
        // the LIMIT -- past its OFFSET -- reads least of
        // (`get_cheapest_fractional_path`).
        let top = &rels[&full];
        // An ORDER BY sorts the cheapest in total: no path of the chain
        // is ordered, so none is presorted (RP-919).
        let at = match sel.limit.filter(|_| sel.order.is_empty()) {
            Some(count) => secantus_pgplan::joincost::limit_choice_of(
                &top.paths,
                top.est.2,
                count.max(0) as f64,
                sel.offset as f64,
            )?,
            None => top.cheapest,
        };
        // Down the kept paths from the top: each join's two relations,
        // the relation the loop reads as its outer at the path it kept,
        // the inner at its cheapest; the outer is the tree's left, and
        // either may be a join (a bushy tree, RP-919).
        fn descend(
            set: u32,
            at: usize,
            rels: &std::collections::HashMap<u32, Rel>,
            scans: &[Estimate],
            params: &[Option<(u32, secantus_pgplan::joincost::ParamInner, ParamScan)>],
        ) -> Option<NestLoopTree> {
            if set.count_ones() == 1 {
                return Some(NestLoopTree::Leaf(set.trailing_zeros() as usize));
            }
            let rel = rels.get(&set)?;
            let (kept, (p, q)) = *rel.kept.get(at)?;
            let mut plan = kept.plan;
            // The loop's outer is the tree's left, so its rows come out
            // in the plan's order.
            let (left, right) = if plan.b_outer { (q, p) } else { (p, q) };
            plan.b_outer = false;
            let path_of = |r: u32, at: usize| -> Option<(usize, Estimate)> {
                let rel = rels.get(&r)?;
                let (s, t) = *rel.paths.get(at)?;
                Some((at, (s, t, rel.est.2, rel.est.3)))
            };
            let (lat, mut a) = path_of(left, kept.outer_path)?;
            let (rat, mut b) = path_of(right, rels.get(&right)?.cheapest)?;
            // A table's estimate is its scan's.
            if left.count_ones() == 1 {
                a = scans[left.trailing_zeros() as usize];
            }
            if right.count_ones() == 1 {
                b = scans[right.trailing_zeros() as usize];
            }
            // The parameterized inner: its scan's estimate, read through
            // its index, under its Memoize where that is kept.
            let mut scan = None;
            if plan.param {
                if right.count_ones() != 1 {
                    return None;
                }
                let (_, p, s) = params[right.trailing_zeros() as usize].as_ref()?;
                b = (p.startup, p.total, p.rows, b.3);
                let mut s = s.clone();
                s.memoize = plan.memoize;
                scan = Some(s);
            }
            Some(NestLoopTree::Join(
                Box::new((
                    plan,
                    a,
                    b,
                    (plan.startup, plan.total, rel.est.2, rel.est.3),
                    scan,
                )),
                Box::new(descend(left, lat, rels, scans, params)?),
                Box::new(descend(right, rat, rels, scans, params)?),
            ))
        }
        descend(full, at, &rels, &scans, &params)
    }

    /// `get_memoize_path` over a scan of `inner` parameterized by the row
    /// of `outer` (`outer_rows` rows), the join clauses `moved` into it
    /// (RP-916): its cache key (`paraminfo_get_equal_hashops`), each
    /// clause's operand over `outer`, and that key's distinct count as
    /// `estimate_num_groups` reads it -- the Vars the operands read, each
    /// once, a column never analysed a default. `Some(None)` where
    /// PostgreSQL makes no Memoize: `enable_memoize` off, a clause that is
    /// not a two-operand operator with one operand over each side, or an
    /// operand whose type has no hash support. `None` where this cannot
    /// tell: an operand of a type whose hash support it does not know, or
    /// an expression an expression index on `outer` could hold statistics
    /// for.
    fn memo_key(
        &self,
        outer: &SideLeaf,
        inner: &SideLeaf,
        moved: &[&secantus_pgplan::joins::JoinFilter],
        outer_rows: f64,
    ) -> Option<Option<secantus_pgplan::joincost::MemoKey>> {
        self.memo_key_with(outer, inner, moved, outer_rows, &[])
    }

    /// [`Self::memo_key`] beside a join clause the scan takes as its index
    /// qual (RP-1615): `seed` is its operand over `outer`, the Vars it
    /// reads, the first of the cache key's expressions.
    fn memo_key_with(
        &self,
        outer: &SideLeaf,
        inner: &SideLeaf,
        moved: &[&secantus_pgplan::joins::JoinFilter],
        outer_rows: f64,
        seed: &[String],
    ) -> Option<Option<secantus_pgplan::joincost::MemoKey>> {
        if self.setting_is("enable_memoize", "off") || moved.is_empty() {
            return Some(None);
        }
        let reads = |keys: &[String], leaf: &SideLeaf| {
            !keys.is_empty()
                && keys
                    .iter()
                    .all(|k| leaf.keys.iter().any(|(lk, ..)| lk == k))
        };
        let expression_index = self
            .planner_index_relations()
            .iter()
            .any(|ix| ix.table.name == outer.table && ix.keys.contains(&0));
        let mut vars: Vec<String> = seed.to_vec();
        for f in moved {
            let Some([l, r]) = &f.operands else {
                return Some(None);
            };
            let o = if reads(&l.keys, outer) && reads(&r.keys, inner) {
                l
            } else if reads(&r.keys, outer) && reads(&l.keys, inner) {
                r
            } else {
                return Some(None);
            };
            if !hash_support(o.type_oid?)? {
                return Some(None);
            }
            if !o.bare && expression_index {
                return None;
            }
            for k in &o.keys {
                if !vars.contains(k) {
                    vars.push(k.clone());
                }
            }
        }
        let mut key = secantus_pgplan::joincost::MemoKey {
            ndistinct: 1.0,
            max_ndistinct: 1.0,
            vars: 0,
            default: false,
            tuples: 0.0,
            rel_rows: outer_rows,
        };
        for v in &vars {
            let (_, field, _) = outer.keys.iter().find(|(k, ..)| k == v)?;
            match self.analysed_key(&outer.table, field) {
                Some(stats) => {
                    key.ndistinct *= stats.ndistinct;
                    key.max_ndistinct = key.max_ndistinct.max(stats.ndistinct);
                    key.tuples = stats.tuples;
                }
                None => key.default = true,
            }
            key.vars += 1;
        }
        Some(Some(key))
    }

    /// `leaf` as the inner side of a nested loop through one of its
    /// table's B-trees, its index qual one of `filters`' inequalities
    /// between one of its key columns and an expression of the outer side
    /// (RP-354):
    /// `create_index_paths`' join clauses, `get_loop_count` the outer
    /// side's `outer_rows`. Every other join clause moves into the scan
    /// too (`join_clause_is_movable_into`), checked on each row it fetches,
    /// so the join checks none and the scan returns `param_rows` -- the
    /// inner rows times every join clause's selectivity, as
    /// `get_parameterized_baserel_size` multiplies them; `inner_rows` is
    /// the plain scan's. [`ParamFound::Unmodelled`] where an index could serve
    /// in a way not priced here: clauses on two columns, a hash or partial
    /// index or a table never analysed.
    fn param_index_inner(
        &self,
        leaf: &SideLeaf,
        filters: &[&secantus_pgplan::joins::JoinFilter],
        outer_rows: f64,
        param_rows: f64,
        inner_rows: f64,
    ) -> ParamFound {
        let relations = self.planner_index_relations();
        let table_indexes: Vec<_> = relations
            .iter()
            .filter(|ix| ix.table.name == leaf.table)
            .collect();
        if table_indexes.is_empty() {
            return ParamFound::None;
        }
        let key_fields = |ix: &crate::IndexRelation| -> Option<Vec<String>> {
            ix.keys
                .iter()
                .map(|k| {
                    let i = usize::try_from(*k).ok()?.checked_sub(1)?;
                    Some(ix.table.columns.get(i)?.field())
                })
                .collect()
        };
        // The comparisons bounding one of this side's keys, as `(this
        // side's stored field, SQL column, its operator written this side
        // first, the filter's cost, its other operand's)`.
        let mut clauses = Vec::new();
        for f in filters {
            for b in &f.bounds {
                if let Some(own) = leaf.keys.iter().find(|(key, _, _)| *key == b.key) {
                    clauses.push((own.1.clone(), own.2.clone(), b.op.clone(), f.ops, b.arg_ops));
                }
            }
        }
        let mut serving = Vec::new();
        for ix in &table_indexes {
            let Some(fields) = key_fields(ix) else {
                return ParamFound::Unmodelled;
            };
            for (field, ..) in &clauses {
                if let Some(at) = fields.iter().position(|f| f == field) {
                    serving.push((*ix, field.clone(), at > 0));
                }
            }
        }
        if serving.is_empty() {
            return ParamFound::None;
        }
        // One column (the primary key is listed as both the SQL key and
        // the storage's `_id` index: one relation), its every clause an
        // index qual (`match_join_clauses_to_index`): two bounds (`e.a <
        // k.a and e.a > k.a`) are one `Index Cond` of both. The column may
        // be a later one of the index (`match_clause_to_index` matches
        // every key column): `e.a < c2.y` over an index on `(x, y)` is
        // `Index Cond: (y > e.a)`.
        let field = serving[0].1.clone();
        if serving.iter().any(|(_, f, _)| *f != field) {
            return ParamFound::Unmodelled;
        }
        let Some(key) = self.analysed_key(&leaf.table, &field) else {
            return ParamFound::Unmodelled;
        };
        // The clause's collation, which an index must share, turns on its
        // other operand too, which a bound does not carry.
        if Self::column_collation(&key.column).is_some() {
            return ParamFound::Unmodelled;
        }
        let own: Vec<_> = clauses.iter().filter(|(f, ..)| *f == field).collect();
        let column = &own[0].1;
        let bounds: Vec<bool> = own
            .iter()
            .map(|(_, _, op, ..)| op.starts_with('>'))
            .collect();
        let ops: f64 = own.iter().map(|(_, _, _, ops, _)| ops).sum();
        let arg_ops: f64 = own.iter().map(|(.., arg_ops)| arg_ops).sum();
        // The other join clauses, a filter on each row the scan fetches.
        let rest_ops = filters.iter().map(|f| f.ops).sum::<f64>() - ops;
        let mut rest: Vec<(String, costsize::Qual)> = if rest_ops > 0.0 {
            vec![(String::new(), costsize::Qual::Filter(rest_ops))]
        } else {
            Vec::new()
        };
        // The side's own restriction, checked on each row too (RP-918).
        rest.extend(leaf.quals.iter().cloned());
        // Each index holding the column is a parameterized path of its
        // own (`build_index_paths`, in the index list's oid order), and
        // `add_path` keeps the cheapest: with the same parameterization,
        // rows and no useful pathkeys, a path's total decides beyond the
        // 1.01 fuzz, its startup between fuzzily equal totals, and between
        // fuzzily equal paths the new one replaces the old only when
        // cheaper beyond a 1.0000000001 fuzz (`e.a < c4.y` over indexes on
        // `(x, y)` and `(y)`: `Index Scan using c4_y`).
        let mut best: Option<(f64, f64, String, bool)> = None;
        let mut seen: Vec<Vec<String>> = Vec::new();
        for (ix, ..) in &serving {
            let Some(columns) = key_fields(ix) else {
                return ParamFound::Unmodelled;
            };
            if seen.contains(&columns) {
                continue;
            }
            let Some(mut ki) = self.key_index_of(&leaf.table, &columns, &key, inner_rows) else {
                return ParamFound::Unmodelled;
            };
            seen.push(columns.clone());
            // An index holding every column the side reads is scanned
            // index-only (`check_index_only`), its heap fetches cut by the
            // visibility map's all-visible fraction (`cost_index`); with
            // `enable_indexonlyscan` off it is a plain index scan.
            let index_only = self.index_only_scans()
                && leaf
                    .read
                    .iter()
                    .all(|f| index_returns(&ki.index.columns, f));
            if index_only {
                ki.index.visible = ki.allvisfrac;
            }
            let own_sel = |f: &str| leaf.index_sel.get(f).copied().unwrap_or(1.0);
            let Some((startup, total)) = costsize::param_range_index_scan(
                &ki.rel, &ki.index, &field, &rest, &bounds, &own_sel, arg_ops, outer_rows,
            ) else {
                return ParamFound::Unmodelled;
            };
            // The SQL name of the relation, not the storage's `_id` one.
            let Some(name) = serving
                .iter()
                .filter(|(other, ..)| key_fields(other).as_ref() == Some(&columns))
                .map(|(other, ..)| other.name.clone())
                .find(|n| !n.starts_with('_'))
                .or_else(|| Some(ix.name.clone()))
            else {
                return ParamFound::Unmodelled;
            };
            let replaces = best
                .as_ref()
                .is_none_or(|(s, t, ..)| costsize::fuzzily_cheaper((startup, total), (*s, *t)));
            if replaces {
                best = Some((startup, total, name, index_only));
            }
        }
        let Some((startup, total, name, index_only)) = best else {
            return ParamFound::Unmodelled;
        };
        let alias = leaf
            .keys
            .first()
            .and_then(|(k, _, _)| k.split(secantus_pgplan::joins::SEP).next())
            .unwrap_or(&leaf.table)
            .to_string();
        ParamFound::Scan(
            secantus_pgplan::joincost::ParamInner {
                startup,
                total,
                rows: costsize::clamp_row_est(param_rows),
                qual: 0.0,
                memo: None,
            },
            Box::new(ParamScan {
                index: name,
                alias,
                column: column.clone(),
                index_only,
                read: leaf.read.clone(),
                memoize: None,
                bitmap: None,
            }),
        )
    }

    /// A Hash Join of two tables' sequential scans on one column equality
    /// of an inner JOIN's ON, both columns analysed (RP-330): each side is
    /// `cost_seqscan` of the columns the join reads from it, the clause's
    /// selectivity `eqjoinsel_inner` over the two columns' MCV lists, the
    /// hashed side's buckets `estimate_hash_bucket_stats`, and the join
    /// `cost_hashjoin` over the side PostgreSQL's `add_path` keeps hashed
    /// (RP-359). Returns the printed outer scan's, the hashed scan's and
    /// the join's estimates, and whether the left table is the hashed one;
    /// the Hash node is its input's total. `None` -- zeros -- for any
    /// other shape.
    /// For EXPLAIN ANALYZE below a join (RP-390): the filter the scan of
    /// `alias` runs, over its stored fields -- its leaf's own filter ANDed
    /// with the WHERE conjuncts above the join that read only it, as
    /// `distribute_qual_to_rels` pushes them down. `None` where the join
    /// is not two plain table leaves, or a conjunct reads several tables
    /// or is not a plain comparison.
    pub(crate) fn join_leaf_scan_filter(
        &self,
        sel: &secantus_pgplan::Select,
        alias: &str,
    ) -> Option<Document> {
        self.join_leaf_scan_filter_with(sel, alias, false)
    }

    /// [`Self::join_leaf_scan_filter`]; with `preserved`, also the scan of
    /// a LEFT join's preserved side, which the WHERE conjuncts reading only
    /// it filter below the join (`distribute_qual_to_rels`: a qual over
    /// the outer side of an outer join is not delayed): its rows are the
    /// same whether they filter above or below, as that side is never
    /// NULL-extended (RP-2020).
    pub(crate) fn join_leaf_scan_filter_with(
        &self,
        sel: &secantus_pgplan::Select,
        alias: &str,
        preserved: bool,
    ) -> Option<Document> {
        use secantus_pgplan::joins::{JoinKind, JoinNode, SEP};
        use secantus_pgplan::Statement;
        // A residual is a filter of no scan only where it is one operator
        // over two or more tables: a comma join's `e.a < k.a`, its join
        // clause. Any other may hold a conjunct over one table, which is
        // that table's scan's filter.
        if let Some(residual) = &sel.residual {
            if !joins_tables(residual) {
                return None;
            }
        }
        if sel.join.is_some() {
            return None;
        }
        let Statement::JoinRows(j) = sel.sub.as_ref()?.plan.as_ref() else {
            return None;
        };
        // An anti join absorbs its `IS NULL` tests, and every other
        // conjunct is one its preserved side's leaf holds whole
        // ([`Self::left_anti_tests`]): each scan's filter is its leaf's.
        let anti = Self::left_anti_key(sel).is_some();
        if !j.where_modelled && !anti {
            return None;
        }
        let JoinNode::Join {
            kind, left, right, ..
        } = &j.tree
        else {
            return None;
        };
        let prefix = format!("{alias}{SEP}");
        // A LEFT join's WHERE runs above it (`reduce_outer_joins`), but for
        // its preserved side's scan where `preserved` asks.
        let on_preserved = preserved
            && *kind == JoinKind::Left
            && matches!(left.as_ref(), JoinNode::Leaf { columns, .. }
                if columns.iter().any(|(k, _)| k.starts_with(&prefix)));
        if *kind != JoinKind::Inner && !sel.filter.is_empty() && !anti && !on_preserved {
            return None;
        }
        let (leaf, columns) = [left.as_ref(), right.as_ref()].into_iter().find_map(|n| {
            let JoinNode::Leaf { plan, columns, .. } = n else {
                return None;
            };
            let Statement::Select(leaf) = plan.as_ref() else {
                return None;
            };
            columns
                .iter()
                .any(|(k, _)| k.starts_with(&prefix))
                .then_some((leaf, columns))
        })?;
        if leaf.residual.is_some() || leaf.sub.is_some() || leaf.series.is_some() {
            return None;
        }
        let stored = |name: &str| -> Option<String> {
            leaf.columns
                .iter()
                .find(|(out, _)| out == name)
                .map(|(_, f)| f.clone())
        };
        let mut clauses: Vec<bson::Bson> = Vec::new();
        if !leaf.filter.is_empty() {
            clauses.push(bson::Bson::Document(leaf.filter.clone()));
        }
        let pushed = PushedConjuncts::new(&leaf.filter);
        let above = if anti {
            Vec::new()
        } else {
            conjuncts_above(&sel.filter, &[left, right])?.0
        };
        for (k, v) in above {
            if !k.starts_with(&prefix) {
                // Another table's: it must be some leaf's own column.
                if !k.contains(SEP) {
                    return None;
                }
                continue;
            }
            let (_, f) = columns.iter().find(|(ck, _)| *ck == k)?;
            let field = stored(f)?;
            if pushed.holds(&field, &v) {
                continue;
            }
            let mut d = Document::new();
            d.insert(field, v);
            clauses.push(bson::Bson::Document(d));
        }
        Some(match clauses.len() {
            0 => Document::new(),
            1 => match clauses.pop() {
                Some(bson::Bson::Document(d)) => d,
                _ => return None,
            },
            _ => bson::doc! { "$and": clauses },
        })
    }

    /// The sides of a join planned as joined rows on one clause, for
    /// EXPLAIN ANALYZE: a class-constant join's one further equality
    /// (RP-1320), each side filtered by its classes' constants, else the
    /// join's only equality. `None` for a join on several keys, or one
    /// whose scans run expression comparisons.
    fn one_clause_sides(&self, sel: &secantus_pgplan::Select) -> Option<(JoinedSide, JoinedSide)> {
        let further = self
            .joined_class_sides(sel)
            .filter(|class| class.more.len() == 1)
            .and_then(|mut class| class.more.pop());
        let (a, b) = match further {
            Some(pair) => pair,
            None => {
                let (a, b, more, ..) = self.joined_sides_of(sel, true)?;
                if !more.is_empty() {
                    return None;
                }
                (a, b)
            }
        };
        (a.exprs.is_empty() && b.exprs.is_empty()).then_some((a, b))
    }

    /// The filter over stored fields of the scan of `alias` in a
    /// class-constant join with a further equality, its classes' constants
    /// in it (RP-1320). `None` for any other join, or a scan that also
    /// runs expression comparisons.
    pub(crate) fn class_scan_filter(
        &self,
        sel: &secantus_pgplan::Select,
        alias: &str,
    ) -> Option<Document> {
        let scans = self.class_join_scans(sel)?;
        let scan = scans.into_iter().find(|s| s.alias == alias)?;
        (!scan.exprs && !scan.joined_on.is_empty()).then_some(scan.filter)
    }

    /// For EXPLAIN ANALYZE of a hash join on one key (RP-386): the outer
    /// side's key, the hashed side's, and the fields the hashed side's
    /// scan projects (its target list, in the order the planner builds
    /// it: what the join's output reads, then the key), by the two sides'
    /// aliases. A key is a stored field, or an expression over one
    /// (RP-1033). `None` for a join on several keys.
    pub(crate) fn hash_join_reads(
        &self,
        sel: &secantus_pgplan::Select,
        outer_alias: &str,
        inner_alias: &str,
    ) -> Option<(HashKey, HashKey, Vec<String>)> {
        if let Some(j) = &sel.join {
            if j.left_sub.is_some() || j.right_sub.is_some() {
                return None;
            }
            let (a, b) = j.on.as_ref()?;
            let col = |alias: &str| {
                if a.0 == alias {
                    Some(&a.1)
                } else if b.0 == alias {
                    Some(&b.1)
                } else {
                    None
                }
            };
            let table = |alias: &str| {
                [&j.left, &j.right]
                    .into_iter()
                    .find(|(_, al)| al == alias)
                    .map(|(t, _)| t.clone())
            };
            let defs = self.shared_table_defs().ok()?;
            let def_of = |alias: &str| {
                let t = table(alias)?;
                defs.iter().find(|d| d.name == t).cloned()
            };
            let (outer_def, inner_def) = (def_of(outer_alias)?, def_of(inner_alias)?);
            let outer_key = outer_def.field_of(col(outer_alias)?)?;
            let inner_key = inner_def.field_of(col(inner_alias)?)?;
            let mut read = join_select_reads(sel, j, inner_alias, &inner_def)?;
            if !read.contains(&inner_key) {
                read.push(inner_key.clone());
            }
            return Some((HashKey::field(outer_key), HashKey::field(inner_key), read));
        }
        let (a, b) = self.one_clause_sides(sel)?;
        let (outer, inner) = if a.alias == outer_alias && b.alias == inner_alias {
            (a, b)
        } else if b.alias == outer_alias && a.alias == inner_alias {
            (b, a)
        } else {
            return None;
        };
        let outer_key = side_hash_key(sel, &outer)?;
        let inner_key = side_hash_key(sel, &inner)?;
        Some((outer_key, inner_key, inner.read))
    }

    /// For EXPLAIN ANALYZE of a merge join on one key (RP-1033): each
    /// side's key and the fields its scan projects into the Sort above it
    /// (its target list, as [`Self::hash_join_reads`] reads the hashed
    /// side's), outer side first, and for a key that is an expression the
    /// type of the column it computes after them
    /// (`prepare_sort_from_pathkeys`). `None` for a join on several keys.
    pub(crate) fn merge_join_reads(
        &self,
        sel: &secantus_pgplan::Select,
        outer_alias: &str,
        inner_alias: &str,
    ) -> Option<[MergeSide; 2]> {
        if let Some(j) = &sel.join {
            if j.left_sub.is_some() || j.right_sub.is_some() {
                return None;
            }
            let (a, b) = j.on.as_ref()?;
            let col = |alias: &str| {
                if a.0 == alias {
                    Some(&a.1)
                } else if b.0 == alias {
                    Some(&b.1)
                } else {
                    None
                }
            };
            let defs = self.shared_table_defs().ok()?;
            let side = |alias: &str| -> Option<MergeSide> {
                let (t, _) = [&j.left, &j.right]
                    .into_iter()
                    .find(|(_, al)| al == alias)?;
                let def = defs.iter().find(|d| d.name == *t)?;
                let key = def.field_of(col(alias)?)?;
                let mut read = join_select_reads(sel, j, alias, def)?;
                if !read.contains(&key) {
                    read.push(key.clone());
                }
                Some(MergeSide {
                    key: HashKey::field(key),
                    read,
                    key_type: None,
                })
            };
            return Some([side(outer_alias)?, side(inner_alias)?]);
        }
        let (a, b) = self.one_clause_sides(sel)?;
        let (outer, inner) = if a.alias == outer_alias && b.alias == inner_alias {
            (a, b)
        } else if b.alias == outer_alias && a.alias == inner_alias {
            (b, a)
        } else {
            return None;
        };
        let side = |s: &JoinedSide| -> Option<MergeSide> {
            Some(MergeSide {
                key: side_hash_key(sel, s)?,
                read: s.read.clone(),
                key_type: s.key_expr.as_ref().map(|(_, t)| t.clone()),
            })
        };
        Some([side(&outer)?, side(&inner)?])
    }

    /// A Hash node's input, a bare Seq Scan of `table` reading `read`
    /// and hashing on `field`, priced as `hash_side` prices a join's
    /// side: the rows and width `ExecChooseHashTableSize` sizes the table
    /// from, where the plan above it is not priced (RP-390).
    pub(crate) fn bare_hash_input_estimate(
        &self,
        table: &str,
        field: &str,
        read: &[String],
    ) -> Option<Estimate> {
        let side = self.hash_side(table, &Document::new(), field, read, read)?;
        side.index.is_none().then_some(side.scan)
    }

    /// The estimates of the `Hash Semi Join` an IN or EXISTS sublink was
    /// pulled up into (RP-411), its outer side reading `sel`'s targets:
    /// the outer scan's, the hashed inner scan's and the join's, and the
    /// inner side's `HashAggregate` where the inner join of the inner side
    /// made unique is the cheaper path (`create_unique_path`), and the
    /// index the inner scan reads, where it reads one.
    pub(crate) fn semi_join_estimate(
        &self,
        sj: &secantus_pgplan::SemiJoin,
        sel: &secantus_pgplan::Select,
    ) -> Option<SemiJoinEstimate> {
        if sel.table != sj.outer.0 || sel.join.is_some() || sel.sub.is_some() {
            return None;
        }
        let (target, width, fields) = target_cost(sel)?;
        let field = |table: &str, col: &str| {
            self.lookup(table)?
                .columns
                .iter()
                .find(|c| c.name == col)
                .map(|c| c.field())
        };
        let (outer_key, inner_key) = (
            field(&sj.outer.0, &sj.outer_col)?,
            field(&sj.inner.0, &sj.inner_col)?,
        );
        let mut read = fields.clone();
        if !read.contains(&outer_key) {
            read.push(outer_key.clone());
        }
        // The WHERE's conjuncts over the outer relation filter its scan;
        // the sublink is the plan's residual, never in its filter.
        if sj.outer_quals.len() > sj.outer_exprs.len() && sel.filter.is_empty() {
            return None;
        }
        for q in &sj.outer_exprs {
            for f in &q.fields {
                if !read.contains(f) {
                    read.push(f.clone());
                }
            }
        }
        let mut a = self.hash_side_with(
            &sj.outer.0,
            &sel.filter,
            &sj.outer_exprs,
            &outer_key,
            &read,
            &fields,
        )?;
        // The subquery's WHERE filters the inner scan, which returns its
        // key alone.
        let inner_read = [inner_key.clone()];
        let mut b = self.hash_side(&sj.inner.0, &sj.inner_filter, &inner_key, &inner_read, &[])?;
        // The inner side made unique is grouped on its key, whose groups
        // `estimate_num_groups` counts from the column an expression reads.
        let group_nd = b.stats.0;
        for (h, e) in [(&mut a, &sj.outer_expr), (&mut b, &sj.inner_expr)] {
            match e {
                // A RelabelType, which `examine_variable` strips: the
                // column's own statistics.
                Some(e) if e.is_column() => h.pg_type = e.pg_type.clone(),
                Some(e) => key_is_expression(h, f64::from(e.ops), &e.pg_type),
                None => {}
            }
        }
        let ((outer, inner, mut join, _, [_, index]), unique) = hash_semi_join_of(a, b, group_nd)?;
        join.1 += target * join.2;
        join.3 += width;
        Some((outer, inner, join, unique, index))
    }

    /// A side that reads no column but its key is read index-only through
    /// the key's index (`check_index_only`), its heap fetches cut by the
    /// visibility map's all-visible fraction (`cost_index`); with
    /// `enable_indexonlyscan` off it is a plain index scan (RP-978).
    fn mark_key_only(&self, h: &mut HashSide, key_only: bool) {
        h.key_only_read = key_only && self.index_only_scans();
        if h.key_only_read {
            if let Some(k) = h.key_index.as_mut() {
                k.index.visible = k.allvisfrac;
            }
        }
    }

    pub(crate) fn hash_join_estimate(&self, sel: &secantus_pgplan::Select) -> Option<JoinEstimate> {
        self.hash_join_estimate_over(sel, None)
    }

    /// [`Self::hash_join_estimate`] of `sel`, a join cleared of the LIMIT
    /// of `count` rows past `offset` it is under, with no ORDER BY
    /// (RP-1375): the path `get_cheapest_fractional_path` takes for those
    /// rows, typically a nested loop over a materialised inner that
    /// returns its first rows at once. The Limit over it is the caller's.
    pub(crate) fn limited_join_estimate(
        &self,
        sel: &secantus_pgplan::Select,
        count: f64,
        offset: f64,
    ) -> Option<JoinEstimate> {
        if !sel.order.is_empty() {
            return None;
        }
        let mut paths = KeyedPaths {
            limit: Some((count, offset)),
            ..KeyedPaths::default()
        };
        if let Some(est) = self.hash_join_estimate_over_with(sel, None, Some(&mut paths)) {
            return Some(est);
        }
        // On the narrow path too, a select list of the two tables' columns.
        if sel.join.is_none() || self.narrow_sort_column(sel)?.is_some() {
            return None;
        }
        let mut paths = KeyedPaths {
            limit: Some((count, offset)),
            ..KeyedPaths::default()
        };
        self.join_select_hash_estimate_with(sel, None, Some(&mut paths))
    }

    /// [`Self::hash_join_estimate`] with the side whose key is a column of
    /// `rel.alias` standing for the joined relation `rel` (RP-978): its
    /// cheapest path, rows and width, its key's statistics still its base
    /// table's (`examine_variable` finds the column there), and nothing an
    /// index of that table gives a base relation's paths -- a join
    /// relation is never proven unique (`rel_supports_distinctness`), and
    /// none of its paths is an index scan. A key a B-tree of its table
    /// leads with can make a path of the joined relation parameterized by
    /// the other side, or one in the key's order, which are not weighed
    /// here: `None`, but where `rel.weighed` says they were
    /// ([`Self::nested_pair_plan`]).
    pub(crate) fn hash_join_estimate_over(
        &self,
        sel: &secantus_pgplan::Select,
        over: Option<&JoinedRel>,
    ) -> Option<JoinEstimate> {
        self.hash_join_estimate_over_with(sel, over, None)
    }

    /// [`Self::hash_join_estimate_over`], also writing to `paths` the
    /// paths [`hash_join_of_with`] weighed, where the join is priced
    /// there (RP-1119).
    fn hash_join_estimate_over_with(
        &self,
        sel: &secantus_pgplan::Select,
        over: Option<&JoinedRel>,
        paths: Option<&mut KeyedPaths>,
    ) -> Option<JoinEstimate> {
        let (mut a, mut b, mut more, filter, left_join, target_width, full_join) =
            self.joined_sides_of(sel, over.is_none())?;
        let anti = left_join && Self::left_anti_key(sel).is_some();
        // Under a LIMIT (RP-1375) only the plain inner or LEFT join's
        // paths are weighed for its fraction, and the anti join's
        // (RP-1466).
        let limited = paths.as_ref().is_some_and(|p| p.limit.is_some());
        if limited && (full_join || over.is_some() || Self::left_null_filter(sel).is_some()) {
            return None;
        }
        // A LEFT join whose WHERE fixes its outer key: the nullable side
        // is filtered by the constant too, and that ON clause is a
        // redundant join clause (`reconsider_outer_join_clauses`,
        // RP-1149), beside further ones and as an anti join too (RP-1495).
        let fixed = if left_join && over.is_none() {
            self.carry_outer_constants(&mut a, &mut b, &mut more)?.len()
        } else {
            0
        };
        let redundant = fixed > 0;
        if redundant && limited {
            return None;
        }
        if redundant && (anti || !more.is_empty() || filter.ops != 0.0) {
            if more.len() > MORE_HASH_CLAUSES || !self.no_further_index(&a, &b, &more) {
                return None;
            }
            let side = |p: &JoinedSide| {
                if p.key_expr.is_some() {
                    return None;
                }
                self.fixed_side(&p.table, &p.filter, &p.exprs, &p.field, &p.read, &p.above)
            };
            let more: Vec<(HashSide, HashSide)> = more
                .iter()
                .map(|(l, r)| Some((side(l)?, side(r)?)))
                .collect::<Option<_>>()?;
            let mut est = fixed_outer_join_of(side(&a)?, side(&b)?, &more, fixed, anti, filter)?;
            est.2 .3 += target_width;
            return Some(est);
        }
        // A WHERE conjunct pushed into a side's scan (RP-365) is priced as
        // that scan's filter, through an index where that is the cheaper
        // path (RP-369, in `hash_side`). Not where it names the join key: a
        // constant there joins the key's equivalence class, which leaves no
        // join clause (RP-363; joined rows, [`Self::class_join`]). But a
        // constant on a LEFT join's nullable key is its ON's own, whose
        // class is below the outer join (`ec_below_outer_join`): never
        // `EC_MUST_BE_REDUNDANT`, so the ON's equality stays a join clause,
        // a merge's too, and the constant restricts that side's scan
        // (RP-1327).
        let nullable = left_join.then(|| b.alias.clone());
        let below_outer = |p: &JoinedSide| {
            nullable.as_ref() == Some(&p.alias)
                && matches!(key_constant(&p.filter, &p.field), Some(Some(_)))
        };
        let priced = |p: &JoinedSide| {
            if redundant {
                return self.fixed_side(&p.table, &p.filter, &p.exprs, &p.field, &p.read, &p.above);
            }
            if !p.filter.is_empty()
                && filter_names(&p.filter, &p.field)
                && !keeps_join_clause(&p.filter, &p.field)
                && !below_outer(p)
            {
                return None;
            }
            // That side's scan is its cheapest one, a bitmap or an
            // index-only scan too; its index's other paths are weighed
            // from `key_index`, the constant one of their quals.
            let mut h = if below_outer(p) {
                self.fixed_side(&p.table, &p.filter, &p.exprs, &p.field, &p.read, &p.above)?
            } else {
                self.hash_side_or(
                    &p.table,
                    &p.filter,
                    &p.exprs,
                    &p.field,
                    &p.read,
                    &p.above,
                    over.is_none(),
                )?
            };
            // An index-only scan must hold what the scan's expression
            // comparisons read too (`check_index_only`).
            let key_only = p
                .read
                .iter()
                .chain(p.exprs.iter().flat_map(|q| &q.fields))
                .all(|f| *f == p.field);
            self.mark_key_only(&mut h, key_only);
            if let Some(rel) = over.filter(|r| r.alias == p.alias) {
                // A key its ON fixes to a constant below the outer join is
                // read as a base table's is (RP-1327, RP-1596).
                if (h.key_indexed && !rel.weighed && !below_outer(p)) || p.key_expr.is_some() {
                    return None;
                }
                rel.stand_in(&mut h);
            }
            // A side whose key is an expression: no statistics for it, so
            // `get_variable_numdistinct`'s 200 default, no MCVs and no
            // NULLs (`eqjoinsel`, `estimate_hash_bucket_stats`); not unique
            // and in no index's order (RP-981).
            if let Some((ops, ty)) = &p.key_expr {
                key_is_expression(&mut h, f64::from(*ops), ty);
            }
            barrier_stand_in(&p.alias, &mut h);
            Some(h)
        };
        // `hash_join_of` prices at most `MORE_HASH_CLAUSES` further
        // clauses: past them, pricing each side's scan for nothing would
        // cost a scan per clause the client wrote (RP-388).
        if more.len() > MORE_HASH_CLAUSES {
            return None;
        }
        if over.is_some_and(|r| !more.is_empty() || ![&a.alias, &b.alias].contains(&&r.alias)) {
            return None;
        }
        let more: Vec<(HashSide, HashSide)> = more
            .iter()
            .map(|(l, r)| Some((priced(l)?, priced(r)?)))
            .collect::<Option<_>>()?;
        if full_join {
            if !more.is_empty() {
                return None;
            }
            let mut est = hash_full_join_of(priced(&a)?, priced(&b)?, filter)?;
            est.2 .3 += target_width;
            return Some(est);
        }
        if anti {
            // A join filter beside the hash clauses is one more of the
            // anti join's quals (RP-1237), priced where its JOIN_ANTI
            // selectivity is; so is each further hash clause.
            filter.anti_selectivity?;
            let limit = paths.as_ref().and_then(|p| p.limit);
            let mut est = hash_anti_join_of(priced(&a)?, priced(&b)?, &more, filter, limit)?;
            est.2 .3 += target_width;
            return Some(est);
        }
        let mut est = hash_join_of_with(
            priced(&a)?,
            priced(&b)?,
            &more,
            left_join,
            redundant,
            filter,
            paths,
        )?;
        est.2 .3 += target_width;
        Some(est)
    }

    /// Whether `joined`, the EXPLAIN of a join with a `security_barrier`
    /// view's table in its place, is a plain join the two-table estimates
    /// price with that table as the view's subquery (RP-1326). Read while
    /// [`explain_barrier_side`] holds.
    pub(crate) fn barrier_join_priced(&self, joined: &secantus_pgplan::Statement) -> bool {
        use secantus_pgplan::Statement;
        let Statement::Explain { inner, options } = joined else {
            return false;
        };
        let Statement::Select(sel) = inner.as_ref() else {
            return false;
        };
        !options.dummy_relation
            && options.one_time_false == 0
            && options.nullable_gate.is_none()
            && options.init_plans.is_empty()
            && Self::left_anti_key(sel).is_none()
            && self
                .hash_join_estimate(sel)
                .or_else(|| self.join_select_hash_estimate(sel))
                .is_some()
            && priced_barrier_side().is_some()
    }

    /// `reconsider_outer_join_clauses` for a LEFT join of `a`, its
    /// preserved side, to `b`, planned as joined rows (RP-1149): where the
    /// WHERE sets the outer key equal to a constant, the nullable side's
    /// key is equal to it too, added to `b`'s filter unless its ON already
    /// holds it. Returns the filters that adds, `(alias, column)` each,
    /// and the outer key, as [`Self::join_select_left_implied`] does for
    /// the narrow path; `Some(None)` where nothing fixes the key, and
    /// `None` where something may but it is not modelled: a key that is an
    /// expression or keys of two types that are not both integers, several
    /// constants, or a nullable side its ON sets equal to another one.
    fn carry_outer_constant(
        &self,
        a: &mut JoinedSide,
        b: &mut JoinedSide,
    ) -> Option<Option<LeftImplied>> {
        let Some(value) = key_constant(&a.filter, &a.field) else {
            return Some(None);
        };
        let value = value?;
        if a.key_expr.is_some() || b.key_expr.is_some() {
            return None;
        }
        let column = |p: &JoinedSide| {
            let def = self.lookup(&p.table)?;
            def.columns.iter().find(|c| c.field() == p.field).cloned()
        };
        let (ca, cb) = (column(a)?, column(b)?);
        // `a = 5.0` over an integer is `(a)::numeric = 5.0`: no member of
        // the key's class, a restriction that leaves the join clause.
        // Keys of two types are compared with the constant by their
        // family's operator across them (`select_equality_operator`).
        if !one_equality_family(&ca.pg_type, &cb.pg_type) || !constant_in_class(&ca.pg_type, &value)
        {
            return None;
        }
        let mut added = Vec::new();
        match key_constant(&b.filter, &b.field) {
            Some(own) => {
                if secantus_pgplan::compare_values(&own?, &value) != Some(std::cmp::Ordering::Equal)
                {
                    return None;
                }
            }
            None => {
                added.push((b.alias.clone(), cb.name.clone()));
                add_key_constant(b, value);
            }
        }
        Some(Some((added, (a.alias.clone(), ca.name.clone()))))
    }

    /// [`Self::carry_outer_constant`] over every join clause of the ON
    /// (RP-1495): those whose outer key the WHERE fixes become the first
    /// pairs, in the ON's order, as `reconsider_outer_join_clauses` throws
    /// each back ahead of those nothing fixes, and each pair's nullable
    /// side is the one scan their constants all filter (RP-1595). Returns
    /// one [`LeftImplied`] for each fixed clause, none where nothing fixes
    /// a key, and `None` where another clause reads the nullable key a
    /// constant is carried to.
    fn carry_outer_constants(
        &self,
        a: &mut JoinedSide,
        b: &mut JoinedSide,
        more: &mut Vec<(JoinedSide, JoinedSide)>,
    ) -> Option<Vec<LeftImplied>> {
        let fixed_of = |l: &JoinedSide| key_constant(&l.filter, &l.field).is_some();
        if !fixed_of(a) && !more.iter().any(|(l, _)| fixed_of(l)) {
            return Some(Vec::new());
        }
        let mut all = vec![(std::mem::take(a), std::mem::take(b))];
        all.append(more);
        let (mut fixed, rest): (Vec<_>, Vec<_>) = all.into_iter().partition(|(l, _)| fixed_of(l));
        let reads = |field: &str| {
            fixed
                .iter()
                .chain(&rest)
                .filter(|(_, r)| r.field == field)
                .count()
        };
        if fixed.iter().any(|(_, r)| reads(&r.field) > 1) {
            return None;
        }
        let mut filter = std::rc::Rc::clone(&fixed[0].1.filter);
        let mut implied = Vec::new();
        for (l, r) in fixed.iter_mut() {
            r.filter = std::rc::Rc::clone(&filter);
            implied.push(self.carry_outer_constant(l, r)??);
            filter = std::rc::Rc::clone(&r.filter);
        }
        let mut pairs = fixed.into_iter().chain(rest);
        let (l, r) = pairs.next()?;
        (*a, *b) = (l, r);
        more.extend(pairs);
        b.filter = std::rc::Rc::clone(&filter);
        for (_, r) in more.iter_mut() {
            r.filter = std::rc::Rc::clone(&filter);
        }
        Some(implied)
    }

    /// Whether no index reads a column of `more`, the join clauses beside
    /// a fixed one (RP-1495): such an index makes a scan parameterized by
    /// the outer row, or a merge's presorted input, neither weighed by
    /// [`fixed_outer_join_of`]. An expression key may read any column.
    fn no_further_index(
        &self,
        a: &JoinedSide,
        b: &JoinedSide,
        more: &[(JoinedSide, JoinedSide)],
    ) -> bool {
        let indexes = self.planner_index_relations();
        let reads = |table: &str, field: &str| {
            indexes.iter().any(|ix| {
                ix.table.name == table
                    && ix.keys.iter().any(|k| {
                        usize::try_from(*k)
                            .ok()
                            .and_then(|k| k.checked_sub(1))
                            .and_then(|i| ix.table.columns.get(i))
                            .is_none_or(|c| c.field() == field)
                    })
            })
        };
        !more
            .iter()
            .any(|(l, r)| reads(&a.table, &l.field) || reads(&b.table, &r.field))
    }

    /// The hashed side of the two-table LEFT or inner join `sel` is over,
    /// where EXPLAIN's estimator picks the hash join that hashes the right
    /// side and a table is analysed, which the executor's own join method
    /// does not weigh (RP-1598): what sizes its hash table, and the
    /// constant the WHERE fixes the outer key to. `None` for any other
    /// plan.
    pub(crate) fn hashed_inner_of(&self, sel: &secantus_pgplan::Select) -> Option<HashedInner> {
        use secantus_pgplan::joins::{JoinKind, JoinNode};
        let Statement::JoinRows(j) = sel.sub.as_ref()?.plan.as_ref() else {
            return None;
        };
        let JoinNode::Join {
            kind: JoinKind::Inner | JoinKind::Left,
            left,
            right,
            ..
        } = &j.tree
        else {
            return None;
        };
        // An analysed table is sized from the pages ANALYZE recorded, so
        // this reads no row of it.
        let analysed = |n: &secantus_pgplan::joins::JoinNode| {
            plain_leaf_table(n).is_some_and(|(table, _)| {
                self.planner_table_lazy(&table, &|| None)
                    .is_some_and(|pt| pt.analyzed.is_some())
            })
        };
        if plain_leaf_table(left).is_none()
            || plain_leaf_table(right).is_none()
            || !(analysed(left) || analysed(right))
        {
            return None;
        }
        let (_, inner, _, pick, _) = self.hash_join_estimate(sel)?;
        // An inner join hashing its left side runs with the sides swapped,
        // each held whole (RP-2027), as a narrow join whose plan reorders
        // its sides is (RP-028).
        let left = match pick {
            JoinPick::Hash { swap: false } => false,
            JoinPick::Hash { swap: true }
                if matches!(
                    j.tree,
                    JoinNode::Join {
                        kind: JoinKind::Inner,
                        ..
                    }
                ) && [left, right].iter().all(|n| {
                    plain_leaf_table(n).is_some_and(|(t, _)| self.join_small_enough(&t))
                }) =>
            {
                true
            }
            _ => return None,
        };
        // Under a fixed outer key, the constant its one clause is fixed to.
        let constant = if self.joined_left_implied(sel).is_empty() {
            None
        } else {
            let (outer, ..) = self.joined_sides(sel)?;
            Some(key_constant(&outer.filter, &outer.field)??)
        };
        Some(HashedInner {
            rows: inner.2,
            width: inner.3,
            constant,
            left,
        })
    }

    /// [`Self::join_select_left_implied`] for a LEFT join planned as
    /// joined rows (RP-1149), one for each clause whose outer key the
    /// WHERE fixes (RP-1595): none where nothing is fixed or the join is
    /// not modelled.
    pub(crate) fn joined_left_implied(&self, sel: &secantus_pgplan::Select) -> Vec<LeftImplied> {
        let Some((mut a, mut b, mut more, _, left_join, _)) = self.joined_sides(sel) else {
            return Vec::new();
        };
        if !left_join {
            return Vec::new();
        }
        self.carry_outer_constants(&mut a, &mut b, &mut more)
            .unwrap_or_default()
    }

    /// The redundant clauses of a LEFT or anti join planned as joined rows
    /// whose WHERE fixes their outer keys, for the order its join clauses
    /// print in (RP-1495, RP-1595).
    pub(crate) fn joined_fixed_clause(
        &self,
        sel: &secantus_pgplan::Select,
    ) -> Option<explain::FixedClause> {
        let (mut a, mut b, mut more, filter, left_join, _) = self.joined_sides(sel)?;
        if !left_join {
            return None;
        }
        let fixed = self.carry_outer_constants(&mut a, &mut b, &mut more)?.len();
        let dotted = |k: &str| k.replace(secantus_pgplan::joins::SEP, ".");
        let keys = std::iter::once((&a, &b))
            .chain(more.iter().map(|(l, r)| (l, r)))
            .take(fixed)
            .map(|(l, r)| (dotted(&l.key), dotted(&r.key)))
            .collect::<Vec<_>>();
        if keys.is_empty() {
            return None;
        }
        Some(explain::FixedClause {
            keys,
            filters_last: filter.costly?,
        })
    }

    /// The plan of `s LEFT JOIN (x JOIN y)` whose ON reads the pair's key
    /// table through a column a B-tree leads with (RP-978), as
    /// `standard_join_search` weighs it: the pair's whole pathlist first --
    /// that table read whole in the index's order or probed by `s`'s key
    /// beside its other scans, a path still needing `s` kept as `s` is the
    /// outer join's (`param_source_rels`) -- then `s` joined to every path
    /// of it. `pair` is the inner join's statement, `top` the LEFT join's
    /// with the pair standing as its key's table, and `rel` the pair as
    /// priced alone.
    ///
    /// `None` where a part is not modelled, or the plan is one not drawn:
    /// a merge join of either level, a nested loop in the pair. A clause's
    /// selectivity here is its keys' distinct counts', so a clause whose
    /// MCV lists say otherwise is declined, as is a pair whose cheapest
    /// path is not the one `rel` was priced with.
    pub(crate) fn nested_pair_plan(
        &self,
        pair: &secantus_pgplan::Select,
        top: &secantus_pgplan::Select,
        rel: &JoinedRel,
    ) -> Option<NestedPairPlan> {
        let plain = |f: &JoinFilterCost| f.count == 0 && f.pushed_selectivity == 1.0;
        let (a, b, more, filter, left, _, full) = self.joined_sides_of(pair, false)?;
        if left || full || !more.is_empty() || !plain(&filter) {
            return None;
        }
        let (s, k, more, filter, left, target_width, _) = self.joined_sides_of(top, false)?;
        if !left || !more.is_empty() || !plain(&filter) || k.alias != rel.alias {
            return None;
        }
        if [&a, &b, &s, &k]
            .iter()
            .any(|p| p.key_expr.is_some() || !p.exprs.is_empty())
        {
            return None;
        }
        let key_first = a.alias == rel.alias;
        let pair_key = if key_first { &a } else { &b };
        let side = |p: &JoinedSide, field: &str, read: &[String]| -> Option<HashSide> {
            if filter_names(&p.filter, field) {
                return None;
            }
            let mut h = self.hash_side_with(&p.table, &p.filter, &[], field, read, &p.above)?;
            self.mark_key_only(&mut h, read.iter().all(|f| f == field));
            (!h.one_row && h.index.is_none() && !h.no_stats && !h.default_nd).then_some(h)
        };
        let (ha, hb) = (side(&a, &a.field, &a.read)?, side(&b, &b.field, &b.read)?);
        let hs = side(&s, &s.field, &s.read)?;
        // The key table under the LEFT join's key, its scan reading what
        // the pair needs of it.
        let hk = side(pair_key, &k.field, &pair_key.read)?;
        let same_key = pair_key.field == k.field;
        let found = nested_search(&ha, &hb, &hs, &hk, (key_first, same_key), rel.est.3)?;
        if found.pair.2 != rel.est.2 || (found.pair.1 - rel.est.1).abs() > 1e-6 {
            return None;
        }
        let (won, inner, key_path) = match found.plan {
            NestedPlan::Hash { total } => return Some(NestedPairPlan::Hash { total }),
            NestedPlan::Param { top, pair, key } => (top, pair, key),
        };
        let h_other = if key_first { &hb } else { &ha };
        Some(NestedPairPlan::Param(Box::new(ParamPair {
            preserved: hs.scan,
            other: h_other.scan,
            key: (key_path.0, key_path.1, key_path.2, hk.scan.3),
            pair: (inner.0, inner.1, inner.2, rel.est.3),
            top: (won.0, won.1, won.2, hs.above + rel.above + target_width),
            key_left: key_first,
            scan: ParamScan {
                index: hk.key_index_name.clone()?,
                alias: rel.alias.clone(),
                column: k
                    .key
                    .rsplit(secantus_pgplan::joins::SEP)
                    .next()?
                    .to_string(),
                index_only: hk.key_only_read,
                read: Vec::new(),
                memoize: None,
                bitmap: None,
            },
        })))
    }

    /// The two sides of an inner join of two stored tables planned as
    /// joined rows, on its first equality and then each further one: each
    /// side's table, its scan's filter (its own WHERE and the conjuncts
    /// pushed down to it), its key's stored field, and the fields its scan
    /// reads and carries above the join, the ON's join filter (see
    /// [`JoinFilterCost`]), and whether it is a LEFT join (RP-379), whose
    /// left table is preserved. `None` for any other shape
    /// ([`Self::hash_join_estimate`] lists them).
    #[allow(clippy::type_complexity)]
    fn joined_sides(
        &self,
        sel: &secantus_pgplan::Select,
    ) -> Option<(
        JoinedSide,
        JoinedSide,
        Vec<(JoinedSide, JoinedSide)>,
        JoinFilterCost,
        bool,
        i64,
    )> {
        let (a, b, more, filter, left_join, width, _) = self.joined_sides_of(sel, false)?;
        Some((a, b, more, filter, left_join, width))
    }

    /// [`Self::joined_sides`], with `full` also a FULL join of the two
    /// tables on one equality over an expression and no WHERE (RP-1297),
    /// beside a join filter or not (RP-1240), whose sides are its left and
    /// right tables, neither preserved over the other; the last value says
    /// it is one.
    #[allow(clippy::type_complexity)]
    fn joined_sides_of<'q>(
        &self,
        sel: &'q secantus_pgplan::Select,
        full: bool,
    ) -> Option<(
        JoinedSide,
        JoinedSide,
        Vec<(JoinedSide, JoinedSide)>,
        JoinFilterCost,
        bool,
        i64,
        bool,
    )> {
        use secantus_pgplan::joins::{JoinKind, JoinNode, JoinRows};
        use secantus_pgplan::Statement;
        let sub = sel.sub.as_ref()?;
        let Statement::JoinRows(j) = sub.plan.as_ref() else {
            return None;
        };
        if sel.series.is_some()
            || sel.join.is_some()
            || !sel.windows.is_empty()
            || !sel.order.is_empty()
            || sel.limit.is_some()
            || sel.offset != 0
            || !matches!(sel.distinct, secantus_pgplan::Distinct::None)
            || sel.with_ties
            || (!j.where_modelled
                && Self::left_anti_key(sel).is_none()
                && Self::left_null_filter(sel).is_none())
        {
            return None;
        }
        let JoinNode::Join {
            kind: kind @ (JoinKind::Inner | JoinKind::Left | JoinKind::Full),
            left,
            right,
            on,
            on_other,
            on_filters,
            equi,
            equi_reversed,
            merged,
            expr_keys,
            ..
        } = &j.tree
        else {
            return None;
        };
        let left_join = *kind == JoinKind::Left;
        // A FULL join's WHERE is applied above it, where it can reduce the
        // join (`reduce_outer_joins`): priced with none, on one expression
        // equality (RP-1297), beside a join filter or not (RP-1240), or on
        // one equality between two columns (RP-1356).
        let full_join = *kind == JoinKind::Full;
        if full_join
            && (!full
                || !sel.filter.is_empty()
                || sel.residual.is_some()
                || equi.len() + expr_keys.len() != 1)
        {
            return None;
        }
        // A constant in the select list is a column of the join's target
        // list, of its type's width (`set_pathtarget_cost_width`) and no
        // cost to evaluate (RP-435); any other computed entry stays
        // unpriced.
        let mut target_width = 0;
        for c in sel.casts.iter().flatten() {
            // Or one `eval_const_expressions` folds to one (RP-1751).
            target_width += const_entry_width(c)?;
        }
        // A LEFT join's WHERE is applied above it, where a conjunct on the
        // nullable side can reduce it to an inner join
        // (`reduce_outer_joins`): only one with no WHERE is priced
        // (RP-379).
        // One whose WHERE keeps only its NULL-extended rows is an anti
        // join, priced by the caller (RP-908); that WHERE is not pushed to
        // a scan.
        let anti_tests = if left_join {
            Self::left_anti_tests(sel)
        } else {
            None
        };
        let anti = anti_tests.is_some();
        // One whose WHERE only tests its nullable side's other columns
        // `IS NULL` stays a LEFT join, that WHERE its Filter (RP-1130).
        let null_filter = if left_join {
            Self::left_null_filter(sel)
        } else {
            None
        };
        // A WHERE whose every conjunct is an expression comparison over
        // the preserved side is pushed to that side's scan and cannot
        // reduce the join (RP-423).
        let preserved_exprs = left_join
            && !anti
            && sel.filter.is_empty()
            && j.where_modelled
            && join_exprs_modelled()
            && leaf_alias(left).is_some_and(join_exprs_only_of);
        // One whose WHERE restricts its preserved side alone is pushed to
        // that side's scan, below the join it leaves outer (RP-1238).
        let preserved_filter = left_join && !anti && Self::left_preserved_filter(sel);
        if left_join
            && !anti
            && !preserved_exprs
            && !preserved_filter
            && null_filter.is_none()
            && (!sel.filter.is_empty() || sel.residual.is_some())
        {
            return None;
        }
        // An ON's conjuncts beside its equalities are the join's filter,
        // checked on each pair the hash clauses match (RP-375). Priced
        // where each is `<`, `<=`, `>` or `>=` between the two tables
        // (`DEFAULT_INEQ_SEL`) or a `<>` between two of their columns
        // (`neqjoinsel`, RP-379); any other stays unpriced.
        // A `<>` with an expression or a cast operand is `neqjoinsel` over
        // an operand with no statistics (RP-1039).
        // An OR each of whose arms restricts one of the tables is the
        // arms' restriction selectivities combined (RP-1432).
        let priced_kind = |f: &secantus_pgplan::joins::JoinFilter| {
            f.aliases.len() == 2
                && (matches!(
                    f.kind,
                    secantus_pgplan::joins::FilterKind::Inequality
                        | secantus_pgplan::joins::FilterKind::NotEqual(..)
                        | secantus_pgplan::joins::FilterKind::NotEqualCast(..)
                        | secantus_pgplan::joins::FilterKind::ExprConst { .. }
                ) || (matches!(f.kind, secantus_pgplan::joins::FilterKind::Or(_))
                    && !f.or_arms.is_empty()))
        };
        if *on_other && (on_filters.is_empty() || !on_filters.iter().all(priced_kind)) {
            return None;
        }
        let on_filters: Vec<&secantus_pgplan::joins::JoinFilter> = on_filters.iter().collect();
        // A join on an equality between a column of one side and an
        // expression over one column of the other is hashed on the
        // expression (RP-981): keyed here by the column it reads, priced
        // by the caller with no statistics for it. Beside column pairs it
        // is one more hash clause (`hash_inner_and_outer` takes every
        // hashable clause of the restriction list, RP-1058), after them.
        // A bare column two clauses share, or one expression two share,
        // puts them in one equivalence class, which PostgreSQL turns into
        // one join clause and a restriction of a side (`e.a = k.a - 1 and
        // e.a = k.a` hashes on `e.a = k.a` and filters `k` by `(a - 1) =
        // a`, RP-1117): modelled where [`classes_modelled`] says.
        let classes = if merged.is_empty() && !expr_keys.is_empty() {
            join_classes(equi, equi_reversed, expr_keys)
        } else {
            None
        };
        if classes
            .as_ref()
            .is_some_and(|c| !classes_modelled(sel, j, c))
        {
            return None;
        }
        // The class's join clauses, its column pairs first, and each side's
        // restrictions: `(left side, keys read, operators)`.
        let class_equi: Vec<(String, String)>;
        let mut class_restricts: Vec<(bool, Vec<String>, u32)> = Vec::new();
        let (equi, expr_pairs): (&Vec<(String, String)>, Vec<(String, String, KeyExprs)>) =
            match &classes {
                Some(c) => {
                    let reads = |m: &ClassMember<'_>| -> Option<Vec<String>> {
                        if let Some(k) = m.column {
                            return Some(vec![k.to_string()]);
                        }
                        let mut keys = std::collections::HashSet::new();
                        if !secantus_pgplan::joins::expr_reads(m.expr?, &mut keys)
                            || keys.is_empty()
                        {
                            return None;
                        }
                        let mut keys: Vec<String> = keys.into_iter().collect();
                        keys.sort();
                        Some(keys)
                    };
                    let mut pairs = Vec::new();
                    let mut exprs = Vec::new();
                    for &(l, r) in &c.joins {
                        let (x, y) = (&c.members[l], &c.members[r]);
                        match (x.column, y.column) {
                            (Some(a), Some(b)) => pairs.push((a.to_string(), b.to_string())),
                            (Some(a), None) => {
                                let [k] = reads(y)?.try_into().ok()?;
                                let ty = secantus_pgplan::column_expr_type(y.expr?).to_string();
                                exprs.push((a.to_string(), k, [None, Some((y.ops?, ty))]));
                            }
                            (None, Some(b)) => {
                                let [k] = reads(x)?.try_into().ok()?;
                                let ty = secantus_pgplan::column_expr_type(x.expr?).to_string();
                                exprs.push((k, b.to_string(), [Some((x.ops?, ty)), None]));
                            }
                            (None, None) => return None,
                        }
                    }
                    for &(a, b) in &c.restricts {
                        let (x, y) = (&c.members[a], &c.members[b]);
                        let mut keys = reads(x)?;
                        for k in reads(y)? {
                            if !keys.contains(&k) {
                                keys.push(k);
                            }
                        }
                        // Each operand's operators, and the equality's.
                        class_restricts.push((x.left, keys, x.ops? + y.ops? + 1));
                    }
                    class_equi = pairs;
                    (&class_equi, exprs)
                }
                None => {
                    // A join on an equality between a column of one side
                    // and an expression over one column of the other is
                    // hashed on the expression (RP-981): keyed here by the
                    // column it reads, priced by the caller with no
                    // statistics for it. Beside column pairs it is one more
                    // hash clause (`hash_inner_and_outer` takes every
                    // hashable clause of the restriction list, RP-1058),
                    // after them.
                    let pairs = if merged.is_empty() {
                        expr_keys.iter().map(expr_key_pair).collect::<Option<_>>()?
                    } else {
                        Vec::new()
                    };
                    // With a join filter beside them, a shared member is
                    // not modelled.
                    if !expr_keys.is_empty() {
                        let mut members: Vec<String> = equi
                            .iter()
                            .flat_map(|(l, r)| [l.clone(), r.clone()])
                            .collect();
                        let mut exprs: Vec<&secantus_pgplan::ColumnExpr> = Vec::new();
                        for e in expr_keys {
                            // Each operand a member: a bare column, or an
                            // expression (both may be, RP-1131).
                            for (column, expr) in
                                [(&e.left_column, &e.left), (&e.right_column, &e.right)]
                            {
                                match column {
                                    Some(bare) if members.contains(bare) => return None,
                                    Some(bare) => members.push(bare.clone()),
                                    None if exprs.contains(&expr) => return None,
                                    None => exprs.push(expr),
                                }
                            }
                        }
                    }
                    (equi, pairs)
                }
            };
        let synth: Vec<(String, String)>;
        let equi: &Vec<(String, String)> = if expr_pairs.is_empty() {
            equi
        } else {
            synth = equi
                .iter()
                .cloned()
                .chain(expr_pairs.iter().map(|(l, r, _)| (l.clone(), r.clone())))
                .collect();
            &synth
        };
        // Each clause's expression, where its side is one: `None` for a
        // column pair.
        let clause_exprs: Vec<Option<&KeyExprs>> =
            std::iter::repeat_n(None, equi.len() - expr_pairs.len())
                .chain(expr_pairs.iter().map(|(_, _, x)| Some(x)))
                .collect();
        let ((left_key, right_key), rest) = equi.split_first()?;
        // The join clauses are an ON's, or -- a comma join, `FROM e, k
        // WHERE e.b = k.b` -- the WHERE's conjuncts over both tables, those
        // same equalities: PostgreSQL makes an inner join's WHERE and ON
        // quals one list (`deconstruct_jointree`), so both plan alike
        // (RP-372; several equalities, RP-374). Any other conjunct over
        // both tables stays unpriced.
        let pairs: std::collections::HashSet<(&str, &str)> = equi
            .iter()
            .flat_map(|(a, b)| [(a.as_str(), b.as_str()), (b.as_str(), a.as_str())])
            .collect();
        let same_pair = |(l, r): &(String, String)| pairs.contains(&(l.as_str(), r.as_str()));
        // Beside them, a comma join's WHERE may hold inequalities between
        // the two tables: its join filter, as an ON's (RP-375), and an OR
        // over both, as an ON's (RP-1374).
        let comma_filters: Vec<&secantus_pgplan::joins::JoinFilter> = j
            .where_filters
            .iter()
            .filter(|f| {
                matches!(
                    f.kind,
                    secantus_pgplan::joins::FilterKind::Inequality
                        | secantus_pgplan::joins::FilterKind::NotEqual(..)
                        | secantus_pgplan::joins::FilterKind::NotEqualCast(..)
                        | secantus_pgplan::joins::FilterKind::ExprConst { .. }
                ) || priced_kind(f)
            })
            .collect();
        let comma_clause = on.is_none()
            && !left_join
            && j.where_spans_equality
            && j.where_filters.len() == equi.len() + comma_filters.len()
            && j.where_span_aliases.len() == j.where_filters.len()
            && comma_filters.iter().all(|f| f.aliases.len() == 2)
            && j.where_equalities.len() == equi.len()
            && j.where_equalities.iter().all(same_pair);
        // An ON join's WHERE conjuncts over both tables that are not
        // equalities are its join filter beside the ON's: one qual list,
        // as for a comma join (RP-423).
        let where_join_filters = on.is_some()
            && !left_join
            && !j.where_spans_equality
            && !j.where_filters.is_empty()
            && j.where_span_aliases.len() == j.where_filters.len()
            && j.where_filters.iter().all(priced_kind);
        let filters = if comma_clause && !comma_filters.is_empty() {
            comma_filters
        } else if where_join_filters {
            on_filters
                .into_iter()
                .chain(j.where_filters.iter())
                .collect()
        } else {
            on_filters
        };
        if !comma_clause
            && !where_join_filters
            && (on.is_none() || !j.where_filters.is_empty() || j.where_spans_equality)
        {
            return None;
        }
        // The executor re-checks a comma join's equalities above the join
        // as the select's residual; those are the join clauses, not a
        // filter.
        // A WHERE whose every conjunct was pushed to a scan is re-checked
        // above the join too; where those are the expression comparisons
        // the scans are priced with, that residual is theirs (RP-423).
        // An anti join's residual is that, [`Self::left_anti_key`] proved
        // (RP-1134); a LEFT join's Filter's, the comparisons
        // [`Self::left_null_exprs`] found over its nullable side (RP-1946).
        let pushed_exprs = !comma_clause
            && (anti || null_filter.is_some() || (j.where_modelled && join_exprs_modelled()));
        // A comma join's residual holds its key equalities and, beside
        // them, those same expression comparisons (`e.a = w.a and
        // length(e.b) > 2`).
        let comma_exprs = if comma_clause && j.where_modelled && join_exprs_modelled() {
            join_exprs_count()
        } else {
            0
        };
        if let Some(residual) = sel.residual.as_ref().filter(|_| !pushed_exprs) {
            // The WHERE's join filters are re-checked above the join.
            if where_join_filters {
                if !is_key_equality(residual, &[], j.where_filters.len()) {
                    return None;
                }
            } else if !comma_clause || !is_key_equality(residual, equi, filters.len() + comma_exprs)
            {
                return None;
            }
        }
        if !merged.is_empty() {
            return None;
        }
        let project = j.project.as_deref();
        // The WHERE conjuncts still above the join, each over one table's
        // joined keys: PostgreSQL pushes each down to that table's scan
        // (`distribute_qual_to_rels`), as it does a reduced LEFT join's
        // (RP-365). `None` for any other shape of filter.
        // An OR a side's scan already holds is in its filter (RP-1242).
        // An OR over both tables that is the join's filter (RP-1432) is
        // above the join, where the executor checks it.
        let join_ors = filters.iter().filter(|f| !f.or_arms.is_empty()).count();
        let (above_filter, scan_held) = if anti || null_filter.is_some() {
            (Vec::new(), false)
        } else {
            conjuncts_above_with(&sel.filter, &[left, right], join_ors)?
        };
        // A column only the Filter reads is evaluated at the join and
        // carried by the nullable side's scan alone (`build_joinrel_tlist`
        // leaves it out of the join's width): not modelled.
        if null_filter
            .iter()
            .flatten()
            .any(|k| !JoinRows::carries(project, k))
        {
            return None;
        }
        // A side's scan, whichever of its columns is the key: the scan's
        // filter, ANDed from its own WHERE and this side's share of the
        // conjuncts above the join, and the fields it carries above the
        // join. Built once per table, however many equalities join the two
        // (RP-388: built per equality, it made EXPLAIN quadratic in the
        // conjuncts a client writes).
        struct SideScan<'s> {
            leaf: &'s secantus_pgplan::Select,
            columns: &'s [(String, String)],
            exprs: std::rc::Rc<Vec<secantus_pgplan::ExprQual>>,
            filter: std::rc::Rc<Document>,
            above: Vec<String>,
            /// The scan's target list where no WHERE conjunct is above
            /// the join (`build_base_rel_tlists`).
            carried: Option<Vec<String>>,
            /// The fields the join filter reads, and a removed join's ON.
            for_filter: Vec<String>,
            /// The fields the join clauses read, clause by clause.
            keys: Vec<String>,
        }
        // The leaf's output names, as the stored fields they are (a
        // primary key is stored as `_id`).
        fn stored(leaf: &secantus_pgplan::Select, name: &str) -> Option<String> {
            leaf.columns
                .iter()
                .find(|(out, _)| out == name)
                .map(|(_, f)| f.clone())
        }
        let scan = |node: &'q JoinNode, is_left: bool| -> Option<SideScan<'q>> {
            let JoinNode::Leaf { plan, columns, .. } = node else {
                return None;
            };
            let Statement::Select(leaf) = plan.as_ref() else {
                return None;
            };
            // A residual is priced where it is the expression comparisons
            // the join's WHERE pushed to this scan (RP-423).
            let alias = columns
                .first()?
                .0
                .split(secantus_pgplan::joins::SEP)
                .next()?;
            let mut exprs = match &leaf.residual {
                Some(_) => join_exprs_of(alias)?,
                None => Vec::new(),
            };
            // An equivalence class's restrictions of this side (RP-1117).
            for (left, keys, ops) in &class_restricts {
                if *left != is_left {
                    continue;
                }
                let fields = keys
                    .iter()
                    .map(|k| stored(leaf, &columns.iter().find(|(ck, _)| ck == k)?.1))
                    .collect::<Option<Vec<_>>>()?;
                exprs.push(secantus_pgplan::ExprQual {
                    expr: String::new(),
                    op: secantus_pgplan::colstats::Op::Eq,
                    operators: *ops,
                    fields,
                    pattern: None,
                    no_constant: true,
                    clause: None,
                });
            }
            if leaf.sub.is_some()
                || leaf.series.is_some()
                || leaf.join.is_some()
                || !leaf.windows.is_empty()
                || !leaf.order.is_empty()
                || leaf.limit.is_some()
                || leaf.offset != 0
                || !matches!(leaf.distinct, secantus_pgplan::Distinct::None)
                || leaf.casts.iter().any(Option::is_some)
            {
                return None;
            }
            let mut clauses: Vec<bson::Bson> = Vec::new();
            if !leaf.filter.is_empty() {
                clauses.push(bson::Bson::Document(leaf.filter.clone()));
            }
            let pushed = PushedConjuncts::new(&leaf.filter);
            for (k, v) in &above_filter {
                let Some((_, f)) = columns.iter().find(|(ck, _)| ck == k) else {
                    continue;
                };
                let field = stored(leaf, f)?;
                // The planner pushes such a conjunct into the scan and
                // keeps it above as well; count it once.
                if pushed.holds(&field, v) {
                    continue;
                }
                let mut d = Document::new();
                d.insert(field, v.clone());
                clauses.push(bson::Bson::Document(d));
            }
            let filter = match clauses.len() {
                0 => Document::new(),
                1 => match clauses.pop() {
                    Some(bson::Bson::Document(d)) => d,
                    _ => return None,
                },
                _ => bson::doc! { "$and": clauses },
            };
            let above: Vec<String> = columns
                .iter()
                .filter(|(key, _)| j.needed.contains(key) || project.is_none())
                .map(|(_, f)| stored(leaf, f))
                .collect::<Option<_>>()?;
            // The scan's target list: what the join and the rows above it
            // read. A WHERE conjunct run in the scan adds nothing to it,
            // unlike one left above the join.
            // A column only the scan's expression comparisons read is not
            // carried either (`build_joinrel_tlist`): it is not in the
            // select list or a join clause (RP-423). Not judged beside a
            // join filter, whose reads are its own.
            let expr_only = |key: &str, field: &str| {
                exprs.iter().any(|q| q.fields.iter().any(|f| f == field))
                    && !j.needed.iter().any(|n| n == key)
                    && !equi.iter().any(|(l, r)| l == key || r == key)
                    && filters.is_empty()
            };
            // In the target list's order, which lays out the tuples a Hash
            // or a Sort above the scan stores: the columns the query reads
            // above the join, in the order its text first reads each
            // (`build_base_rel_tlists`), then the join's keys, clause by
            // clause (`distribute_qual_to_rels`), then the rest. A
            // timestamp's hidden companion stays beside its column
            // (RP-1173: in the table's order, `e, k where e.a = k.a`
            // stored `k`'s `(a, b)` for PostgreSQL's `(b, a)`, a byte
            // shorter, and its Hash printed 47kB for 48kB).
            let rank = |key: &str| -> usize {
                let base = key
                    .strip_prefix(secantus_pgplan::SUBMS_PREFIX)
                    .unwrap_or(key);
                j.needed
                    .iter()
                    .position(|n| n == base)
                    .or_else(|| {
                        equi.iter()
                            .flat_map(|(l, r)| [l, r])
                            .position(|k| k == base)
                            .map(|i| j.needed.len() + i)
                    })
                    .unwrap_or(usize::MAX)
            };
            let mut ordered: Vec<&(String, String)> = columns.iter().collect();
            ordered.sort_by_key(|(key, _)| rank(key));
            // The columns of this side the join filter reads, which its
            // scan carries to the join beside a WHERE too (RP-1171).
            let mut filter_keys = std::collections::HashSet::new();
            for f in &filters {
                if !secantus_pgplan::joins::expr_reads(&f.expr, &mut filter_keys) {
                    return None;
                }
            }
            // An anti join's `IS NULL` tests are gone (`reduce_outer_joins`),
            // so a column only they read is in no target list (RP-1237).
            let absorbed = |key: &str| {
                anti_tests
                    .as_ref()
                    .is_some_and(|(_, tested)| tested.iter().any(|t| t == key))
                    && !j.needed.iter().any(|n| n == key)
                    && !equi.iter().any(|(l, r)| l == key || r == key)
                    && !filter_keys.contains(key)
            };
            let carried = if above_filter.is_empty() && !scan_held {
                Some(
                    ordered
                        .into_iter()
                        .filter(|(key, _)| {
                            removed_read_key(key)
                                || JoinRows::carries(project, key) && !absorbed(key)
                        })
                        .map(|(key, f)| Some((key, stored(leaf, f)?)))
                        .collect::<Option<Vec<_>>>()?
                        .into_iter()
                        .filter(|(key, field)| removed_read_key(key) || !expr_only(key, field))
                        .map(|(_, field)| field)
                        .collect(),
                )
            } else {
                None
            };
            let for_filter: Vec<String> = columns
                .iter()
                .filter(|(key, _)| filter_keys.contains(key) || removed_read_key(key))
                .map(|(_, f)| stored(leaf, f))
                .collect::<Option<_>>()?;
            let keys: Vec<String> = equi
                .iter()
                .map(|(l, r)| if is_left { l } else { r })
                .map(|key| stored(leaf, &columns.iter().find(|(k, _)| k == key)?.1))
                .collect::<Option<_>>()?;
            Some(SideScan {
                leaf,
                columns,
                exprs: std::rc::Rc::new(exprs),
                filter: std::rc::Rc::new(filter),
                above,
                carried,
                for_filter,
                keys,
            })
        };
        // A side: its scan, its key's stored field and the fields the scan
        // reads.
        let side = |s: &SideScan<'_>, key: &str| -> Option<JoinedSide> {
            let field = stored(s.leaf, &s.columns.iter().find(|(k, _)| k == key)?.1)?;
            let read = match &s.carried {
                Some(carried) => carried.clone(),
                None => {
                    let mut r = s.above.clone();
                    // Every join clause's column is in the scan's target
                    // list, whichever clause this side is for (RP-1320).
                    for f in s.for_filter.iter().chain(&s.keys) {
                        if !r.contains(f) {
                            r.push(f.clone());
                        }
                    }
                    r
                }
            };
            Some(JoinedSide {
                key: key.to_string(),
                table: s.leaf.table.clone(),
                alias: key.split(secantus_pgplan::joins::SEP).next()?.to_string(),
                filter: std::rc::Rc::clone(&s.filter),
                field,
                read,
                above: s.above.clone(),
                exprs: std::rc::Rc::clone(&s.exprs),
                key_expr: None,
            })
        };
        let (left, right) = (scan(left, true)?, scan(right, false)?);
        let mark = |a: &mut JoinedSide, b: &mut JoinedSide, x: Option<&KeyExprs>| {
            if let Some([l, r]) = x {
                a.key_expr = l.clone();
                b.key_expr = r.clone();
            }
        };
        let mut a = side(&left, left_key)?;
        let mut b = side(&right, right_key)?;
        mark(&mut a, &mut b, clause_exprs[0]);
        let more: Vec<(JoinedSide, JoinedSide)> = rest
            .iter()
            .zip(&clause_exprs[1..])
            .map(|((l, r), x)| {
                let (mut l, mut r) = (side(&left, l)?, side(&right, r)?);
                mark(&mut l, &mut r, *x);
                Some((l, r))
            })
            .collect::<Option<_>>()?;
        // `clauselist_selectivity` over the join filter: the product of
        // its conjuncts'. An inequality is `DEFAULT_INEQ_SEL`; a `<>` is
        // `neqjoinsel`, one minus `eqjoinsel` over the two columns'
        // statistics (`eqjoinsel_inner` for an inner or a LEFT join), and
        // stays unpriced where either column was never analysed.
        let mut selectivity = 1.0_f64;
        // The same filters at JOIN_ANTI (RP-1237): `neqjoinsel` is then
        // the share of its left operand not NULL; a cast `<>` is not
        // modelled there.
        let mut anti_selectivity = Some(1.0_f64);
        // `neqjoinsel` of a `<>` between the joined keys `l` and `r`, and
        // the share of `l` not NULL.
        let neqjoinsel = |l: &str, r: &str| -> Option<(f64, f64)> {
            let stats = |k: &str| {
                let s = side(&left, k).or_else(|| side(&right, k))?;
                self.hash_side(
                    &s.table,
                    &Document::new(),
                    &s.field,
                    std::slice::from_ref(&s.field),
                    &[],
                )
            };
            let (x, y) = (stats(l)?, stats(r)?);
            if x.pg_type != y.pg_type {
                return None;
            }
            fn key(s: &HashSide) -> secantus_pgplan::joincost::KeyStats<'_> {
                secantus_pgplan::joincost::KeyStats {
                    ndistinct: s.stats.0,
                    default_ndistinct: false,
                    null_frac: s.stats.1,
                    mcv: &s.stats.2,
                }
            }
            let eq = secantus_pgplan::joincost::eqjoinsel_inner(&key(&x), &key(&y));
            Some((1.0 - eq.clamp(0.0, 1.0), 1.0 - x.stats.1))
        };
        for f in &filters {
            if !matches!(
                f.kind,
                secantus_pgplan::joins::FilterKind::NotEqual(..)
                    | secantus_pgplan::joins::FilterKind::Inequality
            ) {
                anti_selectivity = None;
            }
            selectivity *= match &f.kind {
                secantus_pgplan::joins::FilterKind::NotEqual(l, r) => {
                    let (s, not_null) = neqjoinsel(l, r)?;
                    anti_selectivity = anti_selectivity.map(|a| a * not_null);
                    s
                }
                secantus_pgplan::joins::FilterKind::NotEqualCast(l, r) => {
                    let column = |k: &str| {
                        let s = side(&left, k).or_else(|| side(&right, k))?;
                        Some((k.to_string(), s.table, s.field))
                    };
                    let key_columns = [column(&l.key)?, column(&r.key)?];
                    neqjoinsel_cast(self, &key_columns, l, r)?
                }
                // An expression of both sides against a constant (RP-1946).
                secantus_pgplan::joins::FilterKind::ExprConst { negate } => {
                    secantus_pgplan::joins::expr_const_selectivity(*negate)
                }
                // An OR whose arms each restrict one table or join the
                // two: `clauselist_selectivity_or`, each arm's
                // `clause_selectivity`, a restriction's from its table's
                // statistics (RP-1432), a join clause's as the join filter
                // it would be alone (RP-1374).
                secantus_pgplan::joins::FilterKind::Or(_) => {
                    use secantus_pgplan::joins::{FilterKind, OrArm};
                    let mut s1 = 0.0;
                    for arm in &f.or_arms {
                        let s2 = match arm {
                            OrArm::Restrict(alias, r) => {
                                let scan = [&left, &right].into_iter().find(|s| {
                                    s.columns.first().and_then(|(k, _)| {
                                        k.split(secantus_pgplan::joins::SEP).next()
                                    }) == Some(alias.as_str())
                                })?;
                                let table = &scan.leaf.table;
                                let mut s2 = 1.0;
                                if !r.filter.is_empty() {
                                    let _patterns = with_explain_patterns(&r.patterns);
                                    s2 *= self.restriction_selectivity(table, &r.filter)?;
                                }
                                if !r.exprs.is_empty() {
                                    s2 *= self.restriction_expr_selectivity(table, &r.exprs)?;
                                }
                                s2
                            }
                            OrArm::Join(FilterKind::Inequality) => {
                                secantus_pgplan::colstats::DEFAULT_INEQ_SEL
                            }
                            OrArm::Join(FilterKind::NotEqual(l, r)) => neqjoinsel(l, r)?.0,
                            OrArm::Join(_) => return None,
                        };
                        s1 = s1 + s2 - s1 * s2;
                    }
                    s1
                }
                _ => {
                    anti_selectivity =
                        anti_selectivity.map(|s| s * secantus_pgplan::colstats::DEFAULT_INEQ_SEL);
                    1.0 / 3.0
                }
            };
        }
        // A LEFT join's `IS NULL` tests of its nullable side are quals
        // delayed to the join (RP-1130): each checked on every pair the
        // join clauses match, free (`cost_qual_eval` charges a `NullTest`
        // nothing), and `nulltestsel` each, multiplied
        // (`clauselist_selectivity`).
        let mut pushed_selectivity = 1.0;
        for k in null_filter.iter().flatten() {
            let s = side(&right, k)?;
            pushed_selectivity *= self.null_test_sel(&s.table, &s.field);
        }
        // Its expression comparisons of the nullable side, after them
        // (RP-1946): their restriction selectivity, from that table's
        // statistics, and their operators on every pair.
        let null_exprs = match null_filter {
            Some(_) if sel.residual.is_some() => Self::left_null_exprs(sel)?,
            _ => Vec::new(),
        };
        // A column only they read is not modelled, as for the null tests.
        for field in null_exprs.iter().flat_map(|q| &q.fields) {
            let key = right.columns.iter().find(|(_, out)| {
                right
                    .leaf
                    .columns
                    .iter()
                    .any(|(o, f)| o == out && f == field)
            });
            if !key.is_some_and(|(k, _)| JoinRows::carries(project, k)) {
                return None;
            }
        }
        if !null_exprs.is_empty() {
            pushed_selectivity *=
                self.restriction_expr_selectivity(&right.leaf.table, &null_exprs)?;
        }
        let filter = JoinFilterCost {
            count: filters.len() + null_filter.as_ref().map_or(0, Vec::len) + null_exprs.len(),
            ops: filters.iter().map(|f| f.ops).sum::<f64>()
                + null_exprs.iter().map(|q| q.operators as f64).sum::<f64>(),
            selectivity,
            pushed_selectivity,
            anti_selectivity,
            costly: match filters.split_first() {
                None => Some(false),
                Some(_) if filters.iter().all(|f| f.ops <= 1.0) => Some(false),
                Some((f, rest)) if f.ops > 1.0 && rest.iter().all(|g| g.ops == f.ops) => Some(true),
                _ => None,
            },
            nullable_reads: filters
                .iter()
                .filter(|f| f.aliases.contains(&b.alias))
                .count(),
            nullable_ops: filters
                .iter()
                .filter(|f| f.aliases.contains(&b.alias))
                .map(|f| f.ops)
                .sum(),
            null_tests: null_filter.as_ref().map_or(0, Vec::len),
            probe_memo: {
                let leaf = |s: &SideScan<'_>| -> Option<SideLeaf> {
                    Some(SideLeaf {
                        table: s.leaf.table.clone(),
                        keys: s
                            .columns
                            .iter()
                            .map(|(k, c)| Some((k.clone(), stored(s.leaf, c)?, c.clone())))
                            .collect::<Option<_>>()?,
                        read: Vec::new(),
                        quals: Vec::new(),
                        index_sel: HashMap::new(),
                    })
                };
                match (leaf(&left), leaf(&right)) {
                    (Some(l), Some(r)) => {
                        let reading = |alias: &str| -> Vec<&secantus_pgplan::joins::JoinFilter> {
                            filters
                                .iter()
                                .copied()
                                .filter(|f| f.aliases.iter().any(|x| x == alias))
                                .collect()
                        };
                        [
                            self.memo_key_with(&l, &r, &reading(&b.alias), 0.0, &[a.key.clone()]),
                            self.memo_key_with(&r, &l, &reading(&a.alias), 0.0, &[b.key.clone()]),
                        ]
                    }
                    _ => [None, None],
                }
            },
        };
        Some((a, b, more, filter, left_join, target_width, full_join))
    }

    /// A plain Aggregate over a join's rows, as the select of those rows
    /// it aggregates (RP-1104): `grouping_planner` plans the join first,
    /// its cheapest path the same whatever sits above it, and AGG_PLAIN
    /// over that path. The aggregate's WHERE is the select's; what the
    /// aggregates read is the join's own `needed`. `None` for any grouping,
    /// HAVING, ORDER BY, LIMIT or DISTINCT, or a source that is not a join.
    /// Where the planner filters the join's rows in a select of its own
    /// ([`secantus_pgplan::Aggregate::filtered_join`]), the WHERE is that
    /// select's, the part evaluated per row included (RP-1302).
    pub(crate) fn aggregate_join_select(
        agg: &secantus_pgplan::Aggregate,
    ) -> Option<secantus_pgplan::Select> {
        Self::aggregate_join_select_with(agg, false)
    }

    /// [`Self::aggregate_join_select`], with `grouped` the select of the
    /// rows a GROUP BY of bare columns aggregates (RP-1151): the join is
    /// planned the same, its target list the keys and what the aggregates
    /// read (`make_group_input_target`), and each key at most once in the
    /// select list beside the aggregates.
    pub(crate) fn aggregate_join_select_with(
        agg: &secantus_pgplan::Aggregate,
        grouped: bool,
    ) -> Option<secantus_pgplan::Select> {
        let (sub, filter, residual) = match agg.filtered_join() {
            Some(sel) => (sel.sub.as_ref()?, &sel.filter, &sel.residual),
            None => (agg.sub.as_ref()?, &agg.filter, &None),
        };
        let select_ok = if grouped {
            !agg.group_by.is_empty()
                && agg.group_by.iter().all(|k| k.expr.is_none())
                && (1..agg.group_by.len()).all(|i| {
                    !agg.group_by[..i]
                        .iter()
                        .any(|k| same_group_key(k, &agg.group_by[i]))
                })
                && grouped_select_is_plain(agg)
        } else {
            agg.group_by.is_empty()
                && agg.items.len() == agg.select.len()
                && agg
                    .select
                    .iter()
                    .enumerate()
                    .all(|(i, (_, c))| *c == secantus_pgplan::OutputCol::Agg(i))
        };
        if !matches!(sub.plan.as_ref(), secantus_pgplan::Statement::JoinRows(_))
            || !select_ok
            || agg.grouping_sets.is_some()
            || !agg.groupings.is_empty()
            || agg.having.is_some()
            || !agg.exprs.is_empty()
            || !agg.order.is_empty()
            || agg.limit.is_some()
            || agg.offset != 0
            || agg.with_ties
            || agg.distinct
            || agg.series.is_some()
            || agg.join.is_some()
            || agg.items.is_empty()
        {
            return None;
        }
        Some(Self::join_rows_select(agg, sub, filter, residual))
    }

    /// The select of the rows an ungrouped Aggregate reads from a join,
    /// for that join's plan alone (RP-1598): AGG_PLAIN reads the join
    /// relation's cheapest total path, whatever the aggregates compute and
    /// whatever HAVING, ORDER BY or LIMIT sits over their one row, so only
    /// a grouping (whose sorted input a merge join may feed) is refused.
    pub(crate) fn ungrouped_join_select(
        agg: &secantus_pgplan::Aggregate,
    ) -> Option<secantus_pgplan::Select> {
        let (sub, filter, residual) = match agg.filtered_join() {
            Some(sel) => (sel.sub.as_ref()?, &sel.filter, &sel.residual),
            None => (agg.sub.as_ref()?, &agg.filter, &None),
        };
        if !matches!(sub.plan.as_ref(), secantus_pgplan::Statement::JoinRows(_))
            || !agg.group_by.is_empty()
            || agg.grouping_sets.is_some()
            || !agg.groupings.is_empty()
            || agg.series.is_some()
            || agg.join.is_some()
        {
            return None;
        }
        Some(Self::join_rows_select(agg, sub, filter, residual))
    }

    /// A plain select of `sub`'s joined rows under the WHERE `filter` and
    /// `residual`, for the plan of the join an Aggregate reads.
    fn join_rows_select(
        agg: &secantus_pgplan::Aggregate,
        sub: &secantus_pgplan::SubSource,
        filter: &Document,
        residual: &Option<secantus_pgplan::ColumnExpr>,
    ) -> secantus_pgplan::Select {
        secantus_pgplan::Select {
            table: agg.table.clone(),
            windows: Vec::new(),
            sub: Some(Box::new(sub.clone())),
            series: None,
            join: None,
            columns: Vec::new(),
            casts: Vec::new(),
            filter: filter.clone(),
            residual: residual.clone(),
            order: Vec::new(),
            limit: None,
            offset: 0,
            with_ties: false,
            distinct: secantus_pgplan::Distinct::None,
            lock: None,
            lock_clauses: Vec::new(),
            sort_input: Vec::new(),
            order_targets: Vec::new(),
            junk_keys: Vec::new(),
        }
    }

    /// A chain of three or more tables planned as joined rows, each join
    /// INNER on one column equality -- an ON's, or a comma join's WHERE
    /// conjunct (RP-1105) -- whose clauses put every table's key in
    /// one equivalence class and whose WHERE fixes a member to a constant
    /// (RP-1065): `generate_base_implied_equalities_const` filters every
    /// member's scan by the constant, which leaves no join clause, so each
    /// join is a Nested Loop. Each scan reads through an index where
    /// `set_cheapest` keeps that path ([`Self::cheapest_filtered_scan`]).
    /// The joins stay in their written order and unpriced (RP-1059).
    pub(crate) fn chain_class_constant(
        &self,
        sel: &secantus_pgplan::Select,
    ) -> Option<ChainConstant> {
        use secantus_pgplan::joins::{JoinKind, JoinNode};
        use secantus_pgplan::Statement;
        let sub = sel.sub.as_ref()?;
        let Statement::JoinRows(j) = sub.plan.as_ref() else {
            return None;
        };
        if sel.series.is_some()
            || sel.join.is_some()
            || !sel.windows.is_empty()
            || !sel.order.is_empty()
            || sel.limit.is_some()
            || sel.offset != 0
            || !matches!(sel.distinct, secantus_pgplan::Distinct::None)
            || sel.with_ties
            || sel.casts.iter().any(Option::is_some)
        {
            return None;
        }
        // The leaves, left to right, and the join equalities: an ON's, or
        // -- a comma join, `FROM e, k, k k2 WHERE e.a = k.a AND ...` --
        // the WHERE's, which PostgreSQL makes one qual list with the ON's
        // (`deconstruct_jointree`), so both join the class alike (RP-1105).
        fn walk<'n>(
            n: &'n JoinNode,
            leaves: &mut Vec<&'n JoinNode>,
            pairs: &mut Vec<(String, String)>,
            comma: &mut Vec<(String, String)>,
            left_deep: &mut bool,
        ) -> Option<()> {
            match n {
                JoinNode::Leaf { .. } => leaves.push(n),
                // A comma join holds every WHERE equality of its two
                // sides' columns, one of them the class's.
                JoinNode::Join {
                    kind: JoinKind::Inner,
                    left,
                    right,
                    on,
                    equi,
                    merged,
                    expr_keys,
                    on_other: false,
                    on_filters,
                    ..
                } if (equi.len() == 1 || (on.is_none() && !equi.is_empty()))
                    && merged.is_empty()
                    && expr_keys.is_empty()
                    && on_filters.is_empty() =>
                {
                    walk(left, leaves, pairs, comma, left_deep)?;
                    *left_deep &= matches!(right.as_ref(), JoinNode::Leaf { .. });
                    walk(right, leaves, pairs, comma, left_deep)?;
                    if on.is_none() {
                        comma.extend(equi.iter().cloned());
                    } else {
                        pairs.push(equi[0].clone());
                    }
                }
                _ => return None,
            }
            Some(())
        }
        let mut leaves = Vec::new();
        let mut pairs = Vec::new();
        let mut comma = Vec::new();
        let mut left_deep = true;
        walk(&j.tree, &mut leaves, &mut pairs, &mut comma, &mut left_deep)?;
        if leaves.len() < 3 {
            return None;
        }
        // The joins are a comma's or an ON's, in any mix
        // (`deconstruct_jointree` gives both quals to one class, RP-1154).
        // The WHERE's conjuncts over more than one table hold the comma
        // joins' equalities. The executor re-checks them all above the
        // join as the select's residual.
        let same_pair = |(l, r): &(String, String), (x, y): &(String, String)| {
            (l, r) == (x, y) || (l, r) == (y, x)
        };
        let equality = |f: &secantus_pgplan::joins::JoinFilter| {
            is_equality_operator(&f.expr)
                && !matches!(f.kind, secantus_pgplan::joins::FilterKind::ExprConst { .. })
        };
        if j.where_span_aliases.len() != j.where_filters.len()
            || j.where_spans_equality != j.where_filters.iter().any(equality)
            || !comma
                .iter()
                .all(|p| j.where_equalities.iter().any(|q| same_pair(p, q)))
        {
            return None;
        }
        let extra = j
            .where_filters
            .len()
            .checked_sub(j.where_equalities.len())?;
        match &sel.residual {
            None => {}
            Some(r)
                if !j.where_filters.is_empty()
                    && is_key_equality(r, &j.where_equalities, extra) => {}
            Some(_) => return None,
        }
        // The classes of the ONs' and the WHERE's column equalities: one
        // has a member of every table, and is every ON's.
        let mut classes: Vec<Vec<String>> = Vec::new();
        for (l, r) in pairs.iter().chain(&j.where_equalities) {
            let mut merged = vec![l.clone(), r.clone()];
            classes.retain(|c| {
                let joins = c.contains(l) || c.contains(r);
                if joins {
                    merged.extend(c.iter().cloned());
                }
                !joins
            });
            merged.sort();
            merged.dedup();
            classes.push(merged);
        }
        let mut spans = classes.iter().filter(|c| c.len() == leaves.len());
        let members = spans.next()?.clone();
        if spans.next().is_some() || !pairs.iter().all(|(l, _)| members.contains(l)) {
            return None;
        }
        let order: Vec<&str> = leaves
            .iter()
            .map(|l| leaf_alias(l))
            .collect::<Option<_>>()?;
        let spanning: Vec<ChainQual> = j
            .where_filters
            .iter()
            .map(|f| {
                Some(ChainQual {
                    rels: f.aliases.clone(),
                    ops: f.ops,
                    kind: chain_qual_kind(f, &members, &order)?,
                })
            })
            .collect::<Option<_>>()?;
        // A class's equality of two tables' members, which a hash or a
        // merge join can take (RP-1316).
        let joins_on_another = spanning.iter().any(|q| {
            matches!(
                q.kind,
                ChainQualKind::Equality {
                    constant: false,
                    ..
                }
            )
        });
        if joins_on_another && !left_deep {
            return None;
        }
        // The WHERE's conjuncts each ran in one table's scan.
        let above = joined_conjuncts(&sel.filter)?;
        struct Side {
            alias: String,
            column: String,
            table: String,
            field: String,
            filter: Document,
            read: Vec<String>,
        }
        let mut sides = Vec::new();
        let mut held = 0;
        for leaf in &leaves {
            let JoinNode::Leaf { plan, columns, .. } = leaf else {
                return None;
            };
            let Statement::Select(scan) = plan.as_ref() else {
                return None;
            };
            let (table, filter) = crate::plain_leaf_table(leaf)?;
            if !scan.windows.is_empty()
                || !scan.order.is_empty()
                || scan.limit.is_some()
                || scan.offset != 0
                || !matches!(scan.distinct, secantus_pgplan::Distinct::None)
                || scan.casts.iter().any(Option::is_some)
            {
                return None;
            }
            let key = members
                .iter()
                .find(|m| columns.iter().any(|(k, _)| k == *m))?;
            let stored = |out: &str| {
                scan.columns
                    .iter()
                    .find(|(o, _)| o == out)
                    .map(|(_, f)| f.clone())
            };
            let (_, out) = columns.iter().find(|(k, _)| k == key)?;
            let field = stored(out)?;
            let pushed = PushedConjuncts::new(&filter);
            for (k, v) in &above {
                if let Some((_, o)) = columns.iter().find(|(ck, _)| ck == k) {
                    if !pushed.holds(&stored(o)?, v) {
                        return None;
                    }
                    held += 1;
                }
            }
            // What the query reads above the join, and what a Join Filter
            // reads there (`build_joinrel_tlist` keeps a join clause's
            // columns too, RP-1153).
            let filtered = |k: &String| {
                j.where_filters.iter().any(|f| match &f.expr {
                    secantus_pgplan::ColumnExpr::Row { fields, .. } => {
                        fields.iter().any(|(fk, _, _)| fk == k)
                    }
                    _ => false,
                })
            };
            let mut read: Vec<String> = columns
                .iter()
                .filter(|(k, _)| {
                    j.needed.contains(k)
                        || j.project.is_none()
                        || filtered(k)
                        || removed_read_key(k)
                })
                .map(|(_, o)| stored(o))
                .collect::<Option<_>>()?;
            if !read.contains(&field) {
                read.push(field.clone());
            }
            sides.push(Side {
                alias: crate::join_search::alias_of(key).to_string(),
                column: crate::join_search::column_of(key)?.to_string(),
                table,
                field,
                filter,
                read,
            });
        }
        if held != above.len() {
            return None;
        }
        // The class's constant: one value, never NULL, the same everywhere
        // a scan fixes its member.
        let mut value: Option<Bson> = None;
        let mut from = None;
        for s in &sides {
            match key_constant(&s.filter, &s.field) {
                Some(Some(v)) => {
                    if let Some(x) = &value {
                        if secantus_pgplan::compare_values(x, &v) != Some(std::cmp::Ordering::Equal)
                        {
                            return None;
                        }
                    } else {
                        value = Some(v);
                        from = Some((s.alias.clone(), s.column.clone()));
                    }
                }
                Some(None) => return None,
                None => {}
            }
        }
        let (value, from) = (value?, from?);
        if value == Bson::Null {
            return None;
        }
        // A member of another class that the WHERE also equates to a
        // constant gives that class one, and each of its members a
        // restriction of its scan; one an index holds could be read by a
        // scan the outer row parameterizes. Neither is modelled (RP-1316).
        for (f, q) in j.where_filters.iter().zip(&spanning) {
            let ChainQualKind::Equality { constant, .. } = q.kind else {
                continue;
            };
            let relabels = relabelled_operands(&f.expr);
            for (o, relabelled) in f.operands.iter().flatten().zip(relabels) {
                for s in &sides {
                    let mine: Vec<String> = o
                        .keys
                        .iter()
                        .filter(|k| crate::join_search::alias_of(k) == s.alias)
                        .map(|k| stored_key(&leaves, k))
                        .collect::<Option<_>>()?;
                    if mine.is_empty() {
                        continue;
                    }
                    if o.bare && mine.iter().any(|m| key_constant(&s.filter, m).is_some()) {
                        return None;
                    }
                    let column = o.bare || relabelled;
                    if !constant && self.index_could_match(&s.table, &mine, column) {
                        return None;
                    }
                }
            }
        }
        // The keys are of one type.
        let ty = |s: &Side| {
            self.lookup(&s.table)?
                .columns
                .iter()
                .find(|c| c.field() == s.field)
                .map(|c| c.pg_type.clone())
        };
        let first = ty(&sides[0])?;
        for s in &sides[1..] {
            if ty(s)? != first {
                return None;
            }
        }
        let mut implied = Vec::new();
        let mut indexes = Vec::new();
        for s in &mut sides {
            if key_constant(&s.filter, &s.field).is_none() {
                implied.push((s.alias.clone(), s.column.clone()));
                let mut eq = Document::new();
                eq.insert(s.field.clone(), value.clone());
                let own = std::mem::take(&mut s.filter);
                s.filter = if own.is_empty() {
                    eq
                } else {
                    bson::doc! { "$and": [Bson::Document(own), eq] }
                };
            }
            let (est, index) = self.cheapest_filtered_scan(&s.table, &s.filter, &s.read)?;
            // The chain's drawing prints no bitmap scan.
            if index.as_ref().is_some_and(|ix| ix.bitmap.is_some()) {
                return None;
            }
            // Beside a class's equality the Nested Loop is a costed
            // choice. Over scans of one row each it is the cheapest join:
            // it pays its clauses once, where a hash or a merge join pays
            // its build or its sorts as well, before its first row. Every
            // order of the loops then costs the same, and `add_path` keeps
            // the first one tried, the written one. Over more rows the
            // join on the clause can win, which is not priced (RP-1316).
            if joins_on_another && est.2 > 1.0 {
                return None;
            }
            indexes.push((s.alias.clone(), index.map(|ix| (ix.name, ix.only))));
        }
        let scans = sides
            .into_iter()
            .map(|s| ClassScan {
                alias: s.alias,
                table: s.table,
                filter: s.filter,
                exprs: false,
                joined_on: Vec::new(),
                filtered: false,
            })
            .collect();
        Some(ChainConstant {
            implied,
            from,
            indexes,
            spanning,
            scans,
        })
    }

    /// Whether an index of `table` keyed on expressions could serve one
    /// of `exprs` (`match_clause_to_index`), which is not modelled: one
    /// whose keys are not each read from a field of their own (several
    /// held in one, as before RP-1797), or one keying the same expression
    /// as a clause `expr_where` did not read as its hidden field
    /// (`lower(t) || 'x'`, an expression over it), or an expression whose
    /// text is not known. One keying other expressions serves none, and
    /// is an index like any other to the paths `exprs` filter.
    fn expression_index_could_match(
        &self,
        table: &str,
        exprs: &[secantus_pgplan::ExprQual],
    ) -> bool {
        if self.jsonb_index_could_match(table, exprs) {
            return true;
        }
        let relations = self.planner_index_relations();
        let mut keyed = relations
            .iter()
            .filter(|r| r.table.name == table && r.keys.contains(&0));
        let Some(first) = keyed.next() else {
            return false;
        };
        if std::iter::once(first)
            .chain(keyed)
            .any(|r| r.keys.len() > 1 && r.key_fields().is_none())
        {
            return true;
        }
        let Some(def) = self.lookup(table) else {
            return true;
        };
        self.index_expression_columns(&def)
            .iter()
            .flat_map(|ix| &ix.columns)
            .any(|c| match secantus_pgplan::expression_text(&c.sql, &def) {
                Some(text) => exprs.iter().any(|q| q.mentions(&text)),
                None => true,
            })
    }

    /// Whether an index of `table` holds a `jsonb` column one of `exprs`
    /// compares as a column's clause (`ExprClause::Column`, which a `jsonb`
    /// comparison with a constant is): a B-tree's `jsonb_ops` or a GIN's
    /// could take it (`match_clause_to_indexcol`), which is not modelled.
    fn jsonb_index_could_match(&self, table: &str, exprs: &[secantus_pgplan::ExprQual]) -> bool {
        let compared: Vec<&String> = exprs
            .iter()
            .filter(|q| matches!(q.clause, Some(secantus_pgplan::ExprClause::Column(_))))
            .flat_map(|q| &q.fields)
            .collect();
        if compared.is_empty() {
            return false;
        }
        self.planner_index_relations()
            .iter()
            .filter(|r| r.table.name == table)
            .any(|r| {
                r.keys
                    .iter()
                    .filter_map(|k| usize::try_from(*k).ok()?.checked_sub(1))
                    .filter_map(|i| r.table.columns.get(i))
                    .any(|c| {
                        c.pg_type.trim_start_matches("pg_catalog.") == "jsonb"
                            && compared.contains(&&c.field())
                    })
            })
    }

    /// Whether an index of `table` has a key that could be an operand over
    /// its columns stored as `fields` (`match_index_to_operand`): one of
    /// them where the operand may be a `column`, else any expression.
    fn index_could_match(&self, table: &str, fields: &[String], column: bool) -> bool {
        self.planner_index_relations()
            .iter()
            .filter(|ix| ix.table.name == table)
            .any(|ix| {
                ix.keys.iter().any(|k| {
                    match usize::try_from(*k).ok().and_then(|k| k.checked_sub(1)) {
                        Some(i) => {
                            column
                                && ix
                                    .table
                                    .columns
                                    .get(i)
                                    .is_none_or(|c| fields.contains(&c.field()))
                        }
                        None => true,
                    }
                })
            })
    }

    /// The two sides of [`Self::class_join`]'s join, each filtered by its
    /// classes' constants: what it prices, and what EXPLAIN ANALYZE counts
    /// the scans under (RP-1303). `None` for any other join.
    ///
    /// Each ON equality is an equivalence class of its own. Every one a
    /// WHERE constant fixes, wherever the ON writes it, leaves no join
    /// clause but a filter on each side; the others are the join's clauses
    /// (RP-1320). Two equalities that share a member are one class, which
    /// is not modelled.
    fn joined_class_sides(&self, sel: &secantus_pgplan::Select) -> Option<ClassSides> {
        // An equivalence class over expressions that a WHERE constant
        // fixes (RP-1347): the join of its two columns, each expression
        // member a restriction of its side.
        if let Some((reduced, members)) = self.expr_class_constant(sel) {
            let mut sides = self.joined_class_sides(&reduced)?;
            if !sides.more.is_empty() || sides.filter.count != 0 {
                return None;
            }
            for (left, quals) in [(true, &mut sides.a), (false, &mut sides.b)] {
                // A comparison of an expression the WHERE wrote could be
                // one of the class's members, which would put a second
                // constant in it: not modelled.
                if quals
                    .exprs
                    .iter()
                    .any(|q| q.op == secantus_pgplan::colstats::Op::Eq)
                {
                    return None;
                }
                let mut exprs = (*quals.exprs).clone();
                for (_, q) in members.iter().filter(|(l, _)| *l == left) {
                    for f in &q.fields {
                        if !quals.read.contains(f) {
                            quals.read.push(f.clone());
                        }
                    }
                    exprs.push(q.clone());
                }
                quals.exprs = std::rc::Rc::new(exprs);
            }
            sides.expr_members = true;
            return Some(sides);
        }
        let (a, b, more, filter, left_join, target_width) = self.joined_sides(sel)?;
        // A self join's two sides are two relations (RP-1242).
        if a.alias == b.alias || left_join {
            return None;
        }
        let (left_alias, right_alias) = (a.alias.clone(), b.alias.clone());
        // An equality the ON repeats is one more source of its class
        // (`process_equivalence`), never a second clause: kept once.
        let mut seen = std::collections::HashSet::new();
        let mut pairs = vec![(a, b)];
        pairs.extend(more);
        pairs.retain(|(l, r)| seen.insert((l.field.clone(), r.field.clone())));
        if pairs.len() > MORE_HASH_CLAUSES + 1 {
            return None;
        }
        let (mut lefts, mut rights) = (
            std::collections::HashSet::new(),
            std::collections::HashSet::new(),
        );
        for (l, r) in &pairs {
            if l.alias != left_alias
                || r.alias != right_alias
                || l.key_expr.is_some()
                || r.key_expr.is_some()
                || !lefts.insert(l.field.clone())
                || !rights.insert(r.field.clone())
            {
                return None;
            }
        }
        let (constant, further): (Vec<_>, Vec<_>) = pairs.into_iter().partition(|(l, r)| {
            key_constant(&l.filter, &l.field).is_some()
                || key_constant(&r.filter, &r.field).is_some()
        });
        // The ON's and WHERE's other conjuncts over both tables are the
        // join's filter (RP-1573): with every equality's class fixed, no
        // hash or merge clause is left, so the plan is a Nested Loop that
        // checks them on each pair. Beside a further equality they join
        // its clauses in one Join Filter, ordered as `order_qual_clauses`
        // leaves them: not modelled.
        if filter.count != 0 && !further.is_empty() {
            return None;
        }
        // Another restriction of a further key must leave its clause.
        let leaves = |p: &JoinedSide| {
            !filter_names(&p.filter, &p.field) || keeps_join_clause(&p.filter, &p.field)
        };
        if !further.iter().all(|(l, r)| leaves(l) && leaves(r)) {
            return None;
        }
        let secantus_pgplan::Statement::JoinRows(j) = sel.sub.as_ref()?.plan.as_ref() else {
            return None;
        };
        let secantus_pgplan::joins::JoinNode::Join { left, right, .. } = &j.tree else {
            return None;
        };
        let (written, _) = conjuncts_above(&sel.filter, &[left, right])?;
        let column = |p: &JoinedSide| {
            let def = self.lookup(&p.table)?;
            def.columns.iter().find(|c| c.field() == p.field).cloned()
        };
        let mut fixed = Vec::new();
        let mut constants = Vec::new();
        for (l, r) in &constant {
            let (cl, cr) = (column(l)?, column(r)?);
            if cl.pg_type != cr.pg_type {
                return None;
            }
            // The constant: one equality to it on either key, every such
            // equality the same value, never NULL.
            let (vl, vr) = (
                key_constant(&l.filter, &l.field),
                key_constant(&r.filter, &r.field),
            );
            let value = match (&vl, &vr) {
                (Some(Some(x)), Some(Some(y))) => {
                    if secantus_pgplan::compare_values(x, y) != Some(std::cmp::Ordering::Equal) {
                        return None;
                    }
                    x.clone()
                }
                (Some(Some(x)), None) | (None, Some(Some(x))) => x.clone(),
                _ => return None,
            };
            // The side whose WHERE wrote the equality prints it; the class
            // adds it to the other (the scans' filters already hold it).
            let wrote = |p: &JoinedSide| {
                written.iter().any(|(k, v)| {
                    *k == p.key
                        && secantus_pgplan::compare_values(v, &value)
                            == Some(std::cmp::Ordering::Equal)
                })
            };
            let (wl, wr) = (wrote(l), wrote(r));
            let from = match (wl, wr) {
                (true, _) => (l.alias.clone(), cl.name.clone()),
                (false, true) => (r.alias.clone(), cr.name.clone()),
                (false, false) => return None,
            };
            let mut added = Vec::new();
            for (p, c, w) in [(l, &cl, wl), (r, &cr, wr)] {
                if !w {
                    added.push((p.alias.clone(), c.name.clone()));
                }
            }
            fixed.push(FixedClass {
                keys: [l.key.clone(), r.key.clone()],
                added,
                from,
            });
            constants.push((vl.is_none(), vr.is_none(), value));
        }
        // Every class's constant filters each side's one scan.
        let mut constant = constant.into_iter();
        let (mut a, mut b) = constant.next()?;
        let rest: Vec<_> = constant.collect();
        let own = (a.field.clone(), b.field.clone());
        let fields = std::iter::once(own.clone())
            .chain(rest.iter().map(|(l, r)| (l.field.clone(), r.field.clone())));
        for ((lf, rf), (add_l, add_r, value)) in fields.zip(constants) {
            for (p, field, add) in [(&mut a, lf, add_l), (&mut b, rf, add_r)] {
                if add {
                    p.field = field;
                    add_key_constant(p, value.clone());
                }
            }
        }
        (a.field, b.field) = own;
        let mut more = further;
        for (l, r) in &mut more {
            l.filter = std::rc::Rc::clone(&a.filter);
            r.filter = std::rc::Rc::clone(&b.filter);
        }
        Some(ClassSides {
            a,
            b,
            more,
            filter,
            target_width,
            fixed,
            expr_members: false,
        })
    }

    /// A two-table inner join whose ON is one equivalence class over
    /// expressions ([`join_classes`]) holding one bare column of each
    /// table, one of them fixed by a WHERE constant (RP-1347): `e.a = k.a
    /// - 1 and e.a = k.a where k.a = 3`. The constant joins the class
    /// (`process_equivalence`), and `generate_base_implied_equalities_const`
    /// restricts each member to it: the join of the two columns alone,
    /// which [`Self::joined_class_sides`] prices with no join clause left,
    /// and each expression member's equality to the constant a
    /// restriction of its side, `(left side, qual)`. `None` for any other
    /// join (and the classes then priced as [`classes_modelled`] says).
    #[allow(clippy::type_complexity)]
    fn expr_class_constant(
        &self,
        sel: &secantus_pgplan::Select,
    ) -> Option<(
        secantus_pgplan::Select,
        Vec<(bool, secantus_pgplan::ExprQual)>,
    )> {
        let (classes, _, exprs) = class_constant_members(sel)?;
        let mut reduced = sel.clone();
        let sub = reduced.sub.as_mut()?;
        let secantus_pgplan::Statement::JoinRows(j) = sub.plan.as_mut() else {
            return None;
        };
        let secantus_pgplan::joins::JoinNode::Join {
            left,
            right,
            equi,
            equi_reversed,
            expr_keys,
            ..
        } = &mut j.tree
        else {
            return None;
        };
        let column = |left: bool| {
            classes
                .members
                .iter()
                .find(|m| m.left == left && m.column.is_some())
                .and_then(|m| m.column)
        };
        let pair = (column(true)?.to_string(), column(false)?.to_string());
        // Each expression member's fields, as its scan stores them.
        let stored = |node: &secantus_pgplan::joins::JoinNode, key: &str| -> Option<String> {
            let secantus_pgplan::joins::JoinNode::Leaf { plan, columns, .. } = node else {
                return None;
            };
            let secantus_pgplan::Statement::Select(leaf) = plan.as_ref() else {
                return None;
            };
            let (_, name) = columns.iter().find(|(k, _)| k == key)?;
            leaf.columns
                .iter()
                .find(|(out, _)| out == name)
                .map(|(_, f)| f.clone())
        };
        let mut quals = Vec::new();
        for (n, &m) in exprs.iter().enumerate() {
            let member = &classes.members[m];
            let mut keys = std::collections::HashSet::new();
            if !secantus_pgplan::joins::expr_reads(member.expr?, &mut keys) || keys.is_empty() {
                return None;
            }
            let mut keys: Vec<String> = keys.into_iter().collect();
            keys.sort();
            let node = if member.left { &**left } else { &**right };
            let fields = keys
                .iter()
                .map(|k| stored(node, k))
                .collect::<Option<Vec<_>>>()?;
            // A table with an index on an expression could match one
            // (`match_clause_to_indexcol`): not modelled.
            let secantus_pgplan::joins::JoinNode::Leaf { def, .. } = node else {
                return None;
            };
            if self
                .planner_index_relations()
                .iter()
                .any(|r| r.table.name == def.name && r.keys.contains(&0))
            {
                return None;
            }
            quals.push((
                member.left,
                secantus_pgplan::ExprQual {
                    // No index's expression: a name of its own, so two
                    // members are two expressions (`clauselist_selectivity`).
                    expr: format!("\u{1f}class member {n}"),
                    op: secantus_pgplan::colstats::Op::Eq,
                    // The expression's operators, and the equality's.
                    operators: member.ops? + 1,
                    fields,
                    pattern: None,
                    no_constant: false,
                    clause: None,
                },
            ));
        }
        *equi = vec![pair];
        *equi_reversed = vec![false];
        expr_keys.clear();
        Some((reduced, quals))
    }

    /// For EXPLAIN ANALYZE (RP-1303): the scans of a join whose key a WHERE
    /// constant's class fixes, on the narrow path or over joined rows, each
    /// with the class's constant in its filter. `None` for any other join.
    pub(crate) fn class_join_scans(&self, sel: &secantus_pgplan::Select) -> Option<[ClassScan; 2]> {
        if let Some(j) = &sel.join {
            if j.left_join || j.left_sub.is_some() || j.right_sub.is_some() {
                return None;
            }
            let (implied, by) = self.narrow_with_implied(j)?;
            if !matches!(by, crate::NarrowImplied::NoJoinClause) {
                return None;
            }
            let side = |(table, alias): &(String, String)| {
                Some(ClassScan {
                    alias: alias.clone(),
                    filter: self.narrow_side_filter(&implied.filter, table, alias, true)?,
                    table: table.clone(),
                    exprs: false,
                    joined_on: Vec::new(),
                    filtered: false,
                })
            };
            return Some([side(&j.left)?, side(&j.right)?]);
        }
        let sides = self.joined_class_sides(sel)?;
        // The rows an expression member's restriction removes are not
        // counted (RP-1347).
        if sides.expr_members {
            return None;
        }
        let scan = |p: &JoinedSide, joined_on: Vec<String>| ClassScan {
            alias: p.alias.clone(),
            table: p.table.clone(),
            filter: (*p.filter).clone(),
            exprs: !p.exprs.is_empty(),
            joined_on,
            filtered: sides.filter.count != 0,
        };
        let (l, r) = sides
            .more
            .iter()
            .map(|(l, r)| (l.field.clone(), r.field.clone()))
            .unzip();
        Some([scan(&sides.a, l), scan(&sides.b, r)])
    }

    /// Whether the class-constant join of `sel`, its right side outer where
    /// `b_outer`, is `inner_unique` ([`Self::class_inner_unique`]).
    pub(crate) fn class_join_unique(&self, sel: &secantus_pgplan::Select, b_outer: bool) -> bool {
        self.class_join_scans(sel)
            .is_some_and(|[a, b]| self.class_inner_unique(if b_outer { &a } else { &b }))
    }

    /// A GROUP BY of bare columns over a class-constant join (RP-1151):
    /// `grouping_planner` plans the join as [`Self::class_join`] does,
    /// and `add_paths_to_grouping_rel` weighs a HashAggregate over its
    /// cheapest path against a GroupAggregate over a Sort of it
    /// (`grouping_choice`). The join's target list is the keys and what
    /// the aggregates read; the groups are `estimate_num_groups`', each
    /// table's keys' distinct count over its filtered rows, multiplied and
    /// clamped to the join's. Redraws `tree`, a HashAggregate over the
    /// join's Hash Join. A key the class's constant fixes is no pathkey:
    /// the Sort leaves it out, and with every key fixed the GroupAggregate
    /// is straight over the join. `None` where it does not model the
    /// grouping: a key the WHERE names otherwise, or a further join
    /// clause (the join's own order), a key an index reads (a path in its
    /// order), keys holding a unique index's columns beside others, a side
    /// with expression comparisons, or a hash table past `hash_mem`.
    pub(crate) fn class_join_grouping(
        &self,
        agg: &secantus_pgplan::Aggregate,
        tree: &mut explain::PlanNode,
    ) -> Option<()> {
        let shaped = tree.name == "HashAggregate"
            && tree.children.len() == 1
            && tree.children[0].name == "Hash Join"
            && tree.details.iter().all(|(k, _)| k == "Group Key");
        if !shaped {
            return None;
        }
        // A Sort is on the keys as the Group Key prints them.
        let by = tree
            .details
            .iter()
            .find(|(k, _)| k == "Group Key")
            .map(|(_, v)| v.clone())?;
        let sel = Self::aggregate_join_select_with(agg, true)?;
        let class = self.class_join(&sel, false)?;
        let scans = self.class_join_scans(&sel)?;
        if scans.iter().any(|s| s.exprs) {
            return None;
        }
        let clause = agg_clause_costs_of(&agg.items)?;
        let indexes = self.planner_index_relations();
        let mut side_keys: [Vec<String>; 2] = Default::default();
        let mut key_width = 0;
        // Each key, whether a WHERE constant's class fixes it: no pathkey
        // then (`pathkey_is_redundant`), so the Sort leaves it out, and
        // where every key is fixed the join's own path is in their order.
        let mut fixed = Vec::new();
        // The written keys: a functionally dependent column is no key of
        // the plan (RP-2147).
        for k in agg.written_group_keys() {
            let (alias, column) = k.field.split_once(secantus_pgplan::joins::SEP)?;
            let i = scans.iter().position(|s| s.alias == alias)?;
            let scan = &scans[i];
            let def = self.lookup(&scan.table)?;
            let col = def.columns.iter().find(|c| c.name == column)?;
            let field = col.field();
            let is_fixed = matches!(
                key_constant(&scan.filter, &field),
                Some(Some(v)) if constant_in_class(&col.pg_type, &v)
            );
            let mut named = Vec::new();
            filter_fields(&scan.filter, &mut named)?;
            let indexed = indexes.iter().any(|ix| {
                ix.table.name == scan.table
                    && ix.keys.iter().any(|k| {
                        usize::try_from(*k)
                            .ok()
                            .and_then(|k| k.checked_sub(1))
                            .and_then(|k| ix.table.columns.get(k))
                            .is_some_and(|c| c.field() == field)
                    })
            });
            if !is_fixed && (named.contains(&field) || indexed) || scan.joined_on.contains(&field) {
                return None;
            }
            match self.scan_estimate(&scan.table, &Document::new(), std::slice::from_ref(&field))? {
                (w, None) => key_width += w.3,
                _ => return None,
            }
            side_keys[i].push(field);
            fixed.push(is_fixed);
        }
        // A table's keys that hold a unique index's columns besides others
        // lose the others (`remove_useless_groupby_columns`): not modelled.
        for (scan, keys) in scans.iter().zip(&side_keys) {
            let def = self.lookup(&scan.table)?;
            let names: Vec<String> = def
                .columns
                .iter()
                .filter(|c| keys.contains(&c.field()))
                .map(|c| c.name.clone())
                .collect();
            if keys.len() > 1 && self.unique_index_fixed(&scan.table, &names) {
                return None;
            }
        }
        let parts: Vec<&str> = by.split(", ").collect();
        if parts.len() != agg.written_group_keys().len() {
            return None;
        }
        let sort_by: Vec<&str> = parts
            .iter()
            .zip(&fixed)
            .filter(|(_, f)| !**f)
            .map(|(p, _)| *p)
            .collect();
        let (sa, sb) = class.scans;
        let mut groups = 1.0;
        for (i, (scan, rows)) in scans.iter().zip([sa.2, sb.2]).enumerate() {
            if !side_keys[i].is_empty() {
                groups *= self.distinct_groups_over(
                    &scan.table,
                    &scan.filter,
                    &side_keys[i],
                    Some(rows),
                )?;
            }
        }
        let join = class.join;
        let rows = join.2;
        let groups = groups.min(costsize::clamp_row_est(rows)).max(1.0);
        if groups > 50_000.0 {
            return None;
        }
        let mut aggs = costsize::AggCosts::simple(clause.calls, clause.finals);
        aggs.trans_per_tuple += costsize::CPU_OPERATOR_COST * f64::from(clause.arg_ops);
        let nkeys = agg.written_group_keys().len();
        let hash = costsize::hashed_grouping_cost(join.1, rows, groups, nkeys, Some(aggs));
        let sort = sort_estimate(join, self.sort_gucs());
        let input = if sort_by.is_empty() { join } else { sort };
        let sorted = costsize::presorted_group(input.0, input.1, rows, groups, nkeys, Some(aggs));
        let choice = costsize::grouping_choice(hash, &[sorted], groups, false);
        let unique = self.class_join_unique(&sel, class.b_outer());
        let mut join_node = tree.children.remove(0);
        explain::draw_class_join(&mut join_node, &class, unique);
        let w = key_width + clause.width;
        let (startup, total) = match choice {
            None => {
                tree.children.push(join_node);
                hash
            }
            Some(_) => {
                if sort_by.is_empty() {
                    tree.children.push(join_node);
                } else {
                    let mut sort_node = explain::PlanNode::over("Sort", join_node);
                    sort_node
                        .details
                        .push(("Sort Key".into(), sort_by.join(", ")));
                    sort_node.estimate = Some(sort);
                    tree.children.push(sort_node);
                }
                tree.name = "GroupAggregate".into();
                sorted
            }
        };
        tree.estimate = Some((startup, total, groups, w));
        Some(())
    }

    /// Whether a class-constant join with `scan` inner is `inner_unique`:
    /// one of its unique indexes has every key fixed by a further equality
    /// of the join's or by a constant of the scan's own
    /// (`relation_has_unique_index_for`, which adds the relation's
    /// `baserestrictinfo` equalities). Never with no join clause left
    /// (`innerrel_is_unique`); a join filter is one, so beside it the
    /// scan's own constants decide (RP-1573).
    fn class_inner_unique(&self, scan: &ClassScan) -> bool {
        if scan.joined_on.is_empty() && !scan.filtered {
            return false;
        }
        let Some(def) = self.lookup(&scan.table) else {
            return false;
        };
        let fixed: Vec<String> = def
            .columns
            .iter()
            .filter(|c| {
                let field = c.field();
                scan.joined_on.contains(&field)
                    || matches!(key_constant(&scan.filter, &field), Some(Some(_)))
            })
            .map(|c| c.name.clone())
            .collect();
        self.unique_index_fixed(&scan.table, &fixed)
    }

    /// The join of an inner join planned as joined rows whose WHERE fixes a
    /// join key to a constant (RP-376; RP-363 on the narrow path): the
    /// constant joins the keys' equivalence class, so each side is
    /// filtered by it (`generate_base_implied_equalities_const`) and that
    /// clause is gone. Each side is read through an index where
    /// `set_cheapest` keeps that path, else by its sequential scan; with
    /// no other clause the plan is `cheapest_nest_loop`'s.
    ///
    /// An ON with further equalities beside the fixed ones keeps them as
    /// join clauses (RP-1138): their classes hold no constant, so a hash
    /// or merge join can use them. The Nested Loop -- each pair paying
    /// them as its join filter -- is the plan where it is cheaper beyond
    /// the fuzz factor than every hash and merge path `add_path` keeps
    /// over the same two filtered scans, else the cheapest of those
    /// (RP-1320). An index that reads one of their columns makes a path
    /// parameterized by the other side or presorted for a merge, which
    /// are not weighed: `None`.
    ///
    /// With `in_order`, the merge join on the one further equality, whose
    /// order an ORDER BY asks for ([`Self::class_join_order`]).
    pub(crate) fn class_join(
        &self,
        sel: &secantus_pgplan::Select,
        in_order: bool,
    ) -> Option<ClassJoin> {
        let (join, merges) = self.class_join_paths(sel)?;
        if !in_order {
            return Some(join);
        }
        let [_] = join.further.as_slice() else {
            return None;
        };
        let (first, second, indexes, pick, cost) = {
            let (b_outer, plan) = cheaper_merge(&merges?);
            let [ia, ib] = join.indexes.clone();
            let (sa, sb) = join.scans;
            let cost = (plan.startup, plan.total);
            let pick = JoinPick::Merge {
                b_outer,
                plan,
                index_only: (false, false),
            };
            if b_outer {
                (sb, sa, [ib, ia], pick, cost)
            } else {
                (sa, sb, [ia, ib], pick, cost)
            }
        };
        let (_, _, rows, width) = join.join;
        let est = (cost.0, cost.1, rows, width);
        Some(ClassJoin {
            path: ClassPath::Keyed(Box::new((first, second, est, pick, indexes))),
            join: est,
            ..join
        })
    }

    /// [`Self::class_join`]'s cheapest path, and the merge joins over its
    /// further equalities where they are priced: the left side outer, then
    /// the right.
    fn class_join_paths(
        &self,
        sel: &secantus_pgplan::Select,
    ) -> Option<(ClassJoin, Option<MergePair>)> {
        let ClassSides {
            a,
            b,
            more,
            filter,
            target_width,
            fixed,
            ..
        } = self.joined_class_sides(sel)?;
        if !more.is_empty() && !self.no_further_index(&a, &b, &more) {
            return None;
        }
        // A side its WHERE also filters by expression comparisons (RP-423)
        // runs them on each row its scan fetches, whichever path that is
        // (RP-1147, RP-1301).
        let scan = |p: &JoinedSide| self.cheapest_side_scan(&p.table, &p.filter, &p.exprs, &p.read);
        let (sa, ia) = scan(&a)?;
        let (sb, ib) = scan(&b)?;
        let width =
            |p: &JoinedSide| match self.scan_estimate(&p.table, &Document::new(), &p.above)? {
                (w, None) => Some(w.3),
                _ => None,
            };
        let width = width(&a)? + width(&b)? + target_width;
        // Each further equality one operator a pair (`cost_qual_eval`),
        // and the join filter its operators (RP-1573).
        let qual = costsize::CPU_OPERATOR_COST * (more.len() as f64 + filter.ops);
        let plan = secantus_pgplan::joincost::cheapest_nest_loop(sa, sb, qual);
        let name = |p: &JoinedSide| {
            let def = self.lookup(&p.table)?;
            let c = def.columns.iter().find(|c| c.field() == p.field)?;
            Some(format!("{}.{}", p.alias, c.name))
        };
        let further: Vec<(String, String)> = more
            .iter()
            .map(|(l, r)| Some((name(l)?, name(r)?)))
            .collect::<Option<_>>()?;
        let nest = |plan: secantus_pgplan::joincost::NestLoopPlan, rows: f64| {
            let join = (plan.startup, plan.total, rows, width);
            (ClassPath::Nest(plan), join)
        };
        let mut merges = None;
        let (path, join) = if more.is_empty() {
            // The join filter's selectivity over every pair
            // (`calc_joinrel_size_estimate`, RP-1573).
            nest(
                plan,
                costsize::clamp_row_est(sa.2 * sb.2 * filter.selectivity),
            )
        } else {
            // The hash and merge paths over the further equalities, each
            // side its scan under the classes' constants.
            let hashed = |p: &JoinedSide| {
                self.fixed_side(&p.table, &p.filter, &p.exprs, &p.field, &p.read, &p.above)
            };
            let mut sides = more
                .iter()
                .map(|(l, r)| Some((hashed(l)?, hashed(r)?)))
                .collect::<Option<Vec<_>>>()?
                .into_iter();
            let (ha, hb) = sides.next()?;
            let rest: Vec<_> = sides.collect();
            let mut paths = KeyedPaths::default();
            let no_filter = JoinFilterCost::default();
            let keyed = hash_join_of_with(ha, hb, &rest, false, false, no_filter, Some(&mut paths));
            // Not priced where those paths were not.
            if paths.kept.is_empty() {
                return None;
            }
            merges = paths.merges;
            if nest_loop_kept((plan.startup, plan.total), &paths.kept) {
                nest(plan, paths.rows)
            } else {
                let (first, second, mut est, pick, indexes) = keyed?;
                est.3 += target_width;
                match pick {
                    JoinPick::Nest { plan, .. } => nest(plan, est.2),
                    JoinPick::Hash { .. } | JoinPick::Merge { .. } => (
                        ClassPath::Keyed(Box::new((first, second, est, pick, indexes))),
                        est,
                    ),
                    JoinPick::NestParam { .. } => return None,
                }
            }
        };
        Some((
            ClassJoin {
                path,
                scans: (sa, sb),
                indexes: [ia, ib],
                join,
                fixed,
                further,
            },
            merges,
        ))
    }

    /// The ORDER BY of a class-constant join ([`Self::class_join`]) over
    /// its join keys (RP-1320), as `make_pathkeys_for_sortclauses` reads
    /// it: a column of a class a constant fixes is no pathkey
    /// (`pathkey_is_redundant`), nor one of a class an earlier column is
    /// in. Modelled where one column of a further equality's class is
    /// left: `create_ordered_paths` weighs a Sort over the join's cheapest
    /// path against the merge join, whose own order that is. `None` for
    /// any other ORDER BY, and where the merge paths are not priced.
    ///
    /// `limit` is the Limit above, its offset and count (0 for none): the
    /// Sort is bounded by them, and of two paths `add_path` keeps the one
    /// the Limit over it makes cheaper is the plan (`create_limit_path`).
    pub(crate) fn class_join_order(
        &self,
        sel: &secantus_pgplan::Select,
        limit: Option<(i64, i64)>,
    ) -> Option<ClassOrder> {
        let secantus_pgplan::Statement::JoinRows(j) = sel.sub.as_ref()?.plan.as_ref() else {
            return None;
        };
        if sel.order.is_empty()
            || sel.join.is_some()
            || sel
                .order
                .iter()
                .any(|k| k.expr.is_some() || k.jsonb || k.bpchar || !j.needed.contains(&k.field))
        {
            return None;
        }
        let mut cleared = sel.clone();
        cleared.order.clear();
        let sides = self.joined_class_sides(&cleared)?;
        let mut left: Option<(&secantus_pgplan::OrderKey, [&String; 2])> = None;
        for k in &sel.order {
            if sides.fixed.iter().any(|f| f.keys.contains(&k.field)) {
                continue;
            }
            let (l, r) = sides
                .more
                .iter()
                .find(|(l, r)| l.key == k.field || r.key == k.field)?;
            match left {
                None => left = Some((k, [&l.key, &r.key])),
                Some((_, class)) if class.contains(&&k.field) => {}
                Some(_) => return None,
            }
        }
        let (k, class) = left?;
        let suffix = match (k.ascending, k.nulls) {
            (true, secantus_pgplan::Nulls::Last) => "",
            (true, _) => " NULLS FIRST",
            (false, secantus_pgplan::Nulls::First) => " DESC",
            (false, _) => " DESC NULLS LAST",
        };
        // `prepare_sort_from_pathkeys` sorts on the first entry of the
        // join's target list that is a member of the pathkey's class: the
        // select list's, then the ORDER BY's own column.
        let member = cleared
            .columns
            .iter()
            .enumerate()
            .filter(|(i, _)| cleared.casts.get(*i).is_none_or(Option::is_none))
            .map(|(_, (_, f))| f)
            .find(|f| class.contains(f))
            .unwrap_or(&k.field);
        let sort_key = format!(
            "{}{suffix}",
            member.replace(secantus_pgplan::joins::SEP, ".")
        );
        let (join, merges) = self.class_join_paths(&cleared)?;
        let (_, merge) = cheaper_merge(&merges?);
        let cheapest_is_merge = matches!(
            &join.path,
            ClassPath::Keyed(k) if matches!(k.3, JoinPick::Merge { .. })
        );
        let merged = cheapest_is_merge || {
            let (_, total, rows, width) = join.join;
            let bound = limit
                .filter(|(_, count)| *count > 0)
                .map(|(offset, count)| (offset + count) as f64);
            let sorted = self.join_sort_cost(total, rows, width, bound);
            let merge = (merge.startup, merge.total);
            // Under a Limit a path that costs more in all is kept too
            // where it starts sooner (`consider_startup`).
            let apart = |x: (f64, f64), y: (f64, f64)| x.1 > y.1 * 1.01 && y.0 > x.0 * 1.01;
            match limit {
                Some((offset, count)) if apart(merge, sorted) || apart(sorted, merge) => {
                    let limited = |(startup, total): (f64, f64)| {
                        let l = limit_estimate((startup, total, rows, width), offset, count);
                        (l.0, l.1)
                    };
                    path_replaces(limited(merge), limited(sorted))
                }
                // The join's paths go by their total cost: the Sort over
                // the cheapest is `add_path`'s first.
                _ => path_replaces(merge, sorted),
            }
        };
        // Several clauses' merge is sorted on all their keys, the ORDER
        // BY's first: not drawn.
        if merged && join.further.len() != 1 {
            return None;
        }
        Some(ClassOrder {
            select: cleared,
            sort_key,
            merged: merged.then_some(suffix),
        })
    }

    /// A filtered scan of user table `table` reading `read`: the path
    /// `set_cheapest` keeps ([`Self::user_scan_path_reading`]), an Index
    /// Only Scan where the index holds every column the scan reads
    /// (`check_index_only`, RP-1065), a Bitmap Heap Scan where that is
    /// cheaper (RP-1149) -- declined over a BitmapOr, whose arms only a
    /// two-table join's hash side places (RP-1413). Where that model
    /// declines, through an index where `index_scan_estimate` prices it
    /// (RP-376), else its sequential scan -- only where no index leads
    /// with a filtered column, as a path the model does not price may win
    /// there. Returns the estimate and the index read, `None` for a Seq
    /// Scan.
    fn cheapest_filtered_scan(
        &self,
        table: &str,
        filter: &Document,
        read: &[String],
    ) -> Option<(Estimate, Option<ScanIndex>)> {
        if !filter.is_empty() {
            if let Some((est, index)) = self.user_scan_path_reading(table, filter, read, &[]) {
                if index.as_ref().is_some_and(|ix| !ix.or_arms.is_empty()) {
                    return None;
                }
                return Some((est, index));
            }
            for ix in self
                .planner_index_relations()
                .iter()
                .filter(|ix| ix.table.name == table)
            {
                let key: Vec<String> = ix
                    .keys
                    .iter()
                    .map(|k| {
                        let i = usize::try_from(*k).ok()?.checked_sub(1)?;
                        Some(ix.table.columns.get(i)?.field())
                    })
                    .collect::<Option<_>>()?;
                if let Some(est) = self.index_scan_estimate(table, filter, read, &key) {
                    return Some((est, Some(ScanIndex::plain(ix.name.clone()))));
                }
                if key.first().is_some_and(|lead| filter_names(filter, lead)) {
                    return None;
                }
            }
        }
        match self.scan_estimate(table, filter, read)? {
            (s, None) => Some((s, None)),
            _ => None,
        }
    }

    /// [`Self::cheapest_filtered_scan`] of a join's side its WHERE also
    /// filters by the expression comparisons `exprs`, where it has any
    /// ([`Self::residual_scan_path`], RP-1301); a BitmapOr is declined
    /// there too.
    fn cheapest_side_scan(
        &self,
        table: &str,
        filter: &Document,
        exprs: &[secantus_pgplan::ExprQual],
        read: &[String],
    ) -> Option<(Estimate, Option<ScanIndex>)> {
        if exprs.is_empty() {
            return self.cheapest_filtered_scan(table, filter, read);
        }
        self.residual_scan_path(table, filter, exprs, read, &[])
            .filter(|(_, index)| index.as_ref().is_none_or(|ix| ix.or_arms.is_empty()))
    }

    /// The narrow path's ORDER BY (RP-1056), one column: the join's own
    /// (`JoinSelect::order`), or the select's one key naming an output
    /// column (`order by x` for `e.b as x`). `Some(None)` with no ORDER
    /// BY; `Some(Some((alias, column)))` for a column no join clause names
    /// and no index of its table leads with, where PostgreSQL has no path
    /// already in its order and sorts the join's cheapest. A join key's
    /// order a merge join yields, and an index's an ordered scan does
    /// (`pathkeys`, which this model does not weigh): `None`, as is any
    /// other ORDER BY.
    pub(crate) fn narrow_sort_column<'s>(
        &self,
        sel: &'s secantus_pgplan::Select,
    ) -> Option<Option<(&'s str, &'s str)>> {
        let j = sel.join.as_ref()?;
        // `ascending`: the order is the default ascending, NULLS LAST one.
        let (alias, column, ascending) = match (&j.order, sel.order.as_slice()) {
            (None, []) => return Some(None),
            (Some((alias, column, asc)), []) => (alias, column, *asc),
            (None, [k]) => {
                let default_nulls = if k.ascending {
                    secantus_pgplan::Nulls::Last
                } else {
                    secantus_pgplan::Nulls::First
                };
                if k.expr.is_some() || k.jsonb || k.bpchar {
                    return None;
                }
                let mut named = j
                    .columns
                    .iter()
                    .enumerate()
                    .filter(|(_, (out, _, _))| *out == k.field);
                let (i, (_, alias, column)) = named.next()?;
                if named.next().is_some() || j.exprs.get(i).is_some_and(Option::is_some) {
                    return None;
                }
                // A key the WHERE fixes is redundant in any direction.
                if k.nulls != default_nulls && !self.narrow_order_fixed(j, alias, column) {
                    return None;
                }
                (alias, column, k.ascending && k.nulls == default_nulls)
            }
            _ => return None,
        };
        // A WHERE equality fixing the column -- or, in an inner join, the
        // ON key it is equal to -- puts a constant in its equivalence
        // class, which makes the pathkey redundant (`pathkey_is_redundant`):
        // PostgreSQL sorts nothing, and the column is only a resjunk entry
        // of the join's target list (RP-1172). The caller drops the Sort
        // ([`Self::narrow_order_redundant`]).
        if self.narrow_order_fixed(j, alias, column) {
            return Some(Some((alias.as_str(), column.as_str())));
        }
        if j.on
            .as_ref()
            .is_some_and(|(x, y)| [x, y].iter().any(|(a, c)| a == alias && c == column))
        {
            return (self.narrow_key_order(sel, (alias, column), ascending) != KeyOrder::Unpriced)
                .then_some(Some((alias.as_str(), column.as_str())));
        }
        // Any other equality on it (to NULL, say) stays unpriced.
        if j.filter
            .iter()
            .any(|p| p.alias == *alias && p.col == *column && p.op == secantus_pgplan::JoinOp::Eq)
        {
            return None;
        }
        let table = if j.left.1 == *alias {
            &j.left.0
        } else if j.right.1 == *alias {
            &j.right.0
        } else {
            return None;
        };
        let attnum = i32::from(self.lookup(table)?.attnum_of(column)?);
        if self
            .planner_index_relations()
            .iter()
            .any(|ix| ix.table.name == *table && ix.keys.first() == Some(&attnum))
        {
            return None;
        }
        Some(Some((alias.as_str(), column.as_str())))
    }

    /// How a narrow-path join ordered by its join key `key` is planned
    /// (RP-1119): [`key_order_of`] over its paths.
    fn narrow_key_order(
        &self,
        sel: &secantus_pgplan::Select,
        key: (&str, &str),
        ascending: bool,
    ) -> KeyOrder {
        let Some(j) = sel.join.as_ref() else {
            return KeyOrder::Unpriced;
        };
        let mut paths = KeyedPaths {
            ordered: true,
            ..KeyedPaths::default()
        };
        let Some(est) = self.join_select_hash_estimate_with(sel, Some(key), Some(&mut paths))
        else {
            return KeyOrder::Unpriced;
        };
        let nullable = j.left_join && j.right.1 == key.0;
        key_order_of(
            &est,
            &paths,
            j.left_join,
            nullable,
            ascending,
            self.sort_gucs().disable_cost(),
        )
    }

    /// An inner join ordered by a key of its one clause, as the Sort above
    /// it prints that key: `(ordered, member)`, the ORDER BY's column and
    /// the member of its equivalence class the Sort Key shows, each
    /// `alias.column`. `prepare_sort_from_pathkeys` finds a class that no
    /// sort clause created (the join clause did, first) by its first member
    /// in the input's target list -- the select list in order, a resjunk
    /// ORDER BY column last -- so `select * from e join f on e.a = f.a
    /// order by f.a` sorts on `e.a`. A LEFT join's clause makes no class.
    /// `None` where the ORDER BY is not such a key, or the member is the
    /// column itself.
    pub(crate) fn join_key_sort_member(
        &self,
        sel: &secantus_pgplan::Select,
    ) -> Option<(String, String)> {
        use secantus_pgplan::joins::{JoinKind, JoinNode};
        use secantus_pgplan::Statement;
        if let Some(j) = sel.join.as_ref() {
            if j.left_join {
                return None;
            }
            let (alias, column) = self.narrow_sort_column(sel)??;
            let (x, y) = j.on.as_ref()?;
            let members = [x, y];
            if !members.iter().any(|(a, c)| a == alias && c == column) {
                return None;
            }
            let (_, (_, a, c)) = j.columns.iter().enumerate().find(|(i, (_, a, c))| {
                j.exprs.get(*i).is_none_or(Option::is_none)
                    && members.iter().any(|(ma, mc)| ma == a && mc == c)
            })?;
            return (a != alias || c != column)
                .then(|| (format!("{alias}.{column}"), format!("{a}.{c}")));
        }
        let sub = sel.sub.as_ref()?;
        let Statement::JoinRows(j) = sub.plan.as_ref() else {
            return None;
        };
        let [k] = sel.order.as_slice() else {
            return None;
        };
        let JoinNode::Join {
            kind: JoinKind::Inner,
            equi,
            expr_keys,
            ..
        } = &j.tree
        else {
            return None;
        };
        let mut clauses: Vec<(&String, &String)> = equi
            .iter()
            .chain(&j.where_equalities)
            .map(|(l, r)| if l <= r { (l, r) } else { (r, l) })
            .collect();
        clauses.sort();
        clauses.dedup();
        let [(l, r)] = clauses.as_slice() else {
            return None;
        };
        if !expr_keys.is_empty() || (k.field != **l && k.field != **r) {
            return None;
        }
        let member = sel.columns.iter().enumerate().find_map(|(i, (_, f))| {
            (sel.casts.get(i).is_none_or(Option::is_none) && (f == *l || f == *r)).then_some(f)
        })?;
        let shown = |f: &str| f.replace(secantus_pgplan::joins::SEP, ".");
        (*member != k.field).then(|| (shown(&k.field), shown(member)))
    }

    /// Whether the narrow path's ORDER BY is its join key's, and the join's
    /// cheapest path a merge join already in that order (RP-1119): the
    /// plan is the merge alone, with no Sort above it.
    pub(crate) fn narrow_order_merged(&self, sel: &secantus_pgplan::Select) -> bool {
        let Some(j) = sel.join.as_ref() else {
            return false;
        };
        let Some(Some((alias, column))) = self.narrow_sort_column(sel) else {
            return false;
        };
        let on_key =
            j.on.as_ref()
                .is_some_and(|(x, y)| [x, y].iter().any(|(a, c)| a == alias && c == column));
        on_key
            && !self.narrow_order_fixed(j, alias, column)
            && self.narrow_key_order(sel, (alias, column), true) == KeyOrder::Merged
    }

    /// Whether a narrow-path join's WHERE fixes `alias.column` to a
    /// constant: an equality to a non-NULL value of its type's operator
    /// family on the column itself (on a LEFT join, only on its preserved
    /// side), or, in an inner join, on the ON key the ON equates it with --
    /// either way the constant is in the column's equivalence class
    /// (`generate_base_implied_equalities_const`, RP-1172).
    fn narrow_order_fixed(
        &self,
        j: &secantus_pgplan::JoinSelect,
        alias: &str,
        column: &str,
    ) -> bool {
        let fixes = |a: &str, c: &str| {
            let table = if j.left.1 == a {
                &j.left.0
            } else if j.right.1 == a {
                &j.right.0
            } else {
                return false;
            };
            let Some(def) = self.lookup(table) else {
                return false;
            };
            let Some(col) = def.columns.iter().find(|x| x.name == c) else {
                return false;
            };
            (!j.left_join || a == j.left.1)
                && j.filter.iter().any(|p| {
                    p.alias == a
                        && p.col == c
                        && p.op == secantus_pgplan::JoinOp::Eq
                        && constant_in_class(&col.pg_type, &p.value)
                })
        };
        if fixes(alias, column) {
            return true;
        }
        !j.left_join
            && j.on.as_ref().is_some_and(|(x, y)| {
                let other = if x.0 == alias && x.1 == column {
                    y
                } else if y.0 == alias && y.1 == column {
                    x
                } else {
                    return false;
                };
                fixes(&other.0, &other.1)
            })
    }

    /// Whether the narrow path's one ORDER BY column is one a WHERE
    /// constant fixes (RP-1172): its pathkey is redundant
    /// (`pathkey_is_redundant`), so PostgreSQL's plan is the join's
    /// cheapest path with no Sort above it.
    pub(crate) fn narrow_order_redundant(&self, sel: &secantus_pgplan::Select) -> bool {
        let Some(j) = sel.join.as_ref() else {
            return false;
        };
        matches!(
            self.narrow_sort_column(sel),
            Some(Some((alias, column))) if self.narrow_order_fixed(j, alias, column)
        )
    }

    /// Each expression an index of `table` keys in a hidden field of its
    /// own: the expression normalized, the field, and its type.
    pub(crate) fn indexed_expressions(&self, table: &str) -> Vec<(String, String, String)> {
        let Some(def) = self.lookup(table) else {
            return Vec::new();
        };
        if !self.has_expr_index(&def).unwrap_or(false) {
            return Vec::new();
        }
        self.index_expression_columns(&def)
            .into_iter()
            .filter(|ix| ix.predicate.is_none())
            .flat_map(|ix| ix.columns)
            .filter_map(|c| {
                Some((
                    secantus_pgplan::normalized_expression(&c.sql)?,
                    c.field?,
                    c.pg_type,
                ))
            })
            .collect()
    }

    /// The stored fields an index would give the ORDER BY keys `keys` in:
    /// a column's own, and a computed key's the hidden field of an index
    /// on its expression (`match_pathkeys_to_index` matching an index
    /// expression). `None` where a computed key is no index's.
    pub(crate) fn order_key_fields(
        &self,
        table: &str,
        keys: &[&secantus_pgplan::OrderKey],
    ) -> Option<Vec<String>> {
        let indexed = std::cell::OnceCell::new();
        keys.iter()
            .map(|k| match &k.expr {
                None => Some(k.field.clone()),
                Some(e) => {
                    let sql = secantus_pgplan::row_expression_sql(e)?;
                    let indexed = indexed.get_or_init(|| self.indexed_expressions(table));
                    indexed
                        .iter()
                        .find(|(s, _, _)| *s == sql)
                        .map(|(_, f, _)| f.clone())
                }
            })
            .collect()
    }

    /// Per ORDER BY key of a one-table select, whether a WHERE equality to
    /// a constant fixes it (RP-1348): a bare stored column the WHERE sets
    /// equal to a non-NULL value of its type's operator family puts the
    /// constant in the key's equivalence class, so the pathkey is redundant
    /// (`pathkey_is_redundant`) and PostgreSQL sorts by the other keys
    /// alone, or not at all. A computed key the WHERE sets equal to a
    /// constant is fixed so too, as a comparison of its own or, over an
    /// index on the expression, of the index's hidden field (RP-1797). A
    /// `jsonb` key and a column cast first (`a = 5.0` over an integer,
    /// `constant_in_class`) stay.
    /// A column the WHERE sets equal to an InitPlan's output is
    /// [`init_plan_fixed_keys`]'s (RP-2094).
    pub(crate) fn order_keys_fixed(&self, sel: &secantus_pgplan::Select) -> Vec<bool> {
        let def = self.lookup(&sel.table);
        let indexed = std::cell::OnceCell::new();
        sel.order
            .iter()
            .map(|k| {
                if k.jsonb {
                    return false;
                }
                if let Some(e) = &k.expr {
                    let Some(sql) = secantus_pgplan::row_expression_sql(e) else {
                        return false;
                    };
                    let ty = secantus_pgplan::column_expr_type(e);
                    if sel
                        .residual
                        .as_ref()
                        .is_some_and(|r| secantus_pgplan::residual_fixes_expression(r, &sql, ty))
                    {
                        return true;
                    }
                    let indexed = indexed.get_or_init(|| self.indexed_expressions(&sel.table));
                    return indexed.iter().any(|(s, f, ty)| {
                        *s == sql
                            && matches!(
                                key_constant(&sel.filter, f),
                                Some(Some(v)) if constant_in_class(ty, &v)
                            )
                    });
                }
                let Some(col) = def
                    .as_ref()
                    .and_then(|d| d.columns.iter().find(|c| c.field() == k.field))
                else {
                    return false;
                };
                matches!(
                    key_constant(&sel.filter, &k.field),
                    Some(Some(v)) if constant_in_class(&col.pg_type, &v)
                )
            })
            .collect()
    }

    /// Per GROUP BY key of a one-table aggregate, whether a WHERE equality
    /// to a constant fixes it (RP-1160), as [`Self::order_keys_fixed`]
    /// for an ORDER BY: the key's pathkey is redundant, so a
    /// GroupAggregate's Sort is by the other keys alone, and with every
    /// key fixed any path is in the keys' order.
    pub(crate) fn group_keys_fixed(
        &self,
        table: &str,
        filter: &Document,
        keys: &[secantus_pgplan::GroupKey],
    ) -> Vec<bool> {
        let def = self.lookup(table);
        keys.iter()
            .map(|k| {
                k.expr.is_none()
                    && def
                        .as_ref()
                        .and_then(|d| d.columns.iter().find(|c| c.field() == k.field))
                        .is_some_and(|col| {
                            matches!(
                                key_constant(filter, &k.field),
                                Some(Some(v)) if constant_in_class(&col.pg_type, &v)
                            )
                        })
            })
            .collect()
    }

    /// [`Self::narrow_order_redundant`] for a join planned as joined rows:
    /// the select with its ORDER BY cleared where every key of that ORDER
    /// BY is one a WHERE constant fixes ([`Self::joined_order_keys_fixed`]),
    /// so each pathkey is redundant. The columns stay among the keys the
    /// rows above the join read (`JoinRows::needed`), so the join's width
    /// counts them as PostgreSQL's resjunk entries. `None` for any other
    /// ORDER BY.
    pub(crate) fn joined_redundant_order_select(
        &self,
        sel: &secantus_pgplan::Select,
    ) -> Option<secantus_pgplan::Select> {
        let fixed = self.joined_order_keys_fixed(sel)?;
        if !fixed.iter().all(|f| *f) {
            return None;
        }
        let mut cleared = sel.clone();
        cleared.order.clear();
        Some(cleared)
    }

    /// The select with only the ORDER BY keys of a join planned as joined
    /// rows that no WHERE constant fixes (RP-1348): PostgreSQL's Sort is by
    /// those alone (`pathkey_is_redundant`), priced as an ORDER BY of them.
    /// With it, the positions of the keys kept. `None` where no key, or
    /// every key, is fixed.
    pub(crate) fn joined_reduced_order_select(
        &self,
        sel: &secantus_pgplan::Select,
    ) -> Option<(secantus_pgplan::Select, Vec<usize>)> {
        let fixed = self.joined_order_keys_fixed(sel)?;
        if !fixed.iter().any(|f| *f) || fixed.iter().all(|f| *f) {
            return None;
        }
        let at: Vec<usize> = (0..fixed.len()).filter(|i| !fixed[*i]).collect();
        let mut reduced = sel.clone();
        reduced.order = at.iter().map(|i| sel.order[*i].clone()).collect();
        Some((reduced, at))
    }

    /// Per ORDER BY key of a join planned as joined rows, whether it is a
    /// bare column a WHERE equality to a constant fixes -- written on it,
    /// or, in an inner join, on a column a join clause equates it with --
    /// so the constant is in its equivalence class and the pathkey is
    /// redundant (RP-1172, RP-1348). `None` for a select that is no such
    /// join, or has no ORDER BY.
    fn joined_order_keys_fixed(&self, sel: &secantus_pgplan::Select) -> Option<Vec<bool>> {
        use secantus_pgplan::joins::{JoinKind, JoinNode};
        use secantus_pgplan::Statement;
        let sub = sel.sub.as_ref()?;
        let Statement::JoinRows(j) = sub.plan.as_ref() else {
            return None;
        };
        if sel.join.is_some() || sel.order.is_empty() {
            return None;
        }
        let JoinNode::Join {
            kind,
            left,
            right,
            equi,
            ..
        } = &j.tree
        else {
            return None;
        };
        // The type of the stored table's column a joined key reads.
        let pg_type = |key: &str| {
            [left.as_ref(), right.as_ref()].into_iter().find_map(|n| {
                let JoinNode::Leaf { plan, columns, .. } = n else {
                    return None;
                };
                let (_, out) = columns.iter().find(|(k, _)| k == key)?;
                let Statement::Select(leaf) = plan.as_ref() else {
                    return None;
                };
                let (_, field) = leaf.columns.iter().find(|(o, _)| o == out)?;
                let def = self.lookup(&leaf.table)?;
                let column = def.columns.iter().find(|c| c.field() == *field)?;
                Some(column.pg_type.clone())
            })
        };
        let fixed = |key: &str| match key_constant(&sel.filter, key) {
            Some(Some(v)) => pg_type(key).is_some_and(|t| constant_in_class(&t, &v)),
            _ => false,
        };
        let through_class = |key: &str| {
            *kind == JoinKind::Inner
                && equi
                    .iter()
                    .chain(&j.where_equalities)
                    .any(|(l, r)| (*l == key && fixed(r)) || (*r == key && fixed(l)))
        };
        Some(
            sel.order
                .iter()
                .map(|k| {
                    k.expr.is_none()
                        && !k.jsonb
                        && !k.bpchar
                        && j.needed.contains(&k.field)
                        && (fixed(&k.field) || through_class(&k.field))
                })
                .collect(),
        )
    }

    /// [`Self::narrow_sort_column`] for a join planned as joined rows
    /// (RP-1119): an ORDER BY of one column of a two-table join kept above
    /// it (`order by x` for `e.b as x`, `order by 1`, a comma join), whose
    /// key is the joined-row key `alias<SEP>column`. `Some` for a column
    /// no join clause names and no index of its table leads with: the
    /// select with that ORDER BY cleared, which prices the join below the
    /// Sort -- the column is still among the keys the rows above the join
    /// read (`JoinRows::needed`), so the join's width counts it as
    /// PostgreSQL's resjunk entry. `None` for any other ORDER BY, and for a
    /// select with none.
    pub(crate) fn joined_sort_select(
        &self,
        sel: &secantus_pgplan::Select,
    ) -> Option<secantus_pgplan::Select> {
        use secantus_pgplan::joins::{JoinKind, JoinNode};
        use secantus_pgplan::Statement;
        let sub = sel.sub.as_ref()?;
        let Statement::JoinRows(j) = sub.plan.as_ref() else {
            return None;
        };
        let [k] = sel.order.as_slice() else {
            return None;
        };
        let default_nulls = if k.ascending {
            secantus_pgplan::Nulls::Last
        } else {
            secantus_pgplan::Nulls::First
        };
        if sel.join.is_some()
            || k.expr.is_some()
            || k.jsonb
            || k.bpchar
            || k.nulls != default_nulls
            || !j.needed.contains(&k.field)
        {
            return None;
        }
        let JoinNode::Join {
            kind,
            left,
            right,
            equi,
            expr_keys,
            merged,
            ..
        } = &j.tree
        else {
            return None;
        };
        // A join key -- an ON's, a comma join's WHERE equality's, or a bare
        // column beside an expression -- is the order a merge join yields:
        // a Sort where that is cheaper than every path in the key's order
        // (RP-1119), for a join on that one clause.
        let names = |(l, r): &(String, String)| *l == k.field || *r == k.field;
        if equi.iter().any(names)
            || j.where_equalities.iter().any(names)
            || expr_keys.iter().any(|e| {
                [&e.left_column, &e.right_column]
                    .iter()
                    .any(|c| c.as_deref() == Some(k.field.as_str()))
            })
        {
            let members: Vec<&String> = equi
                .iter()
                .chain(&j.where_equalities)
                .flat_map(|(l, r)| [l, r])
                .chain(
                    expr_keys
                        .iter()
                        .flat_map(|e| [&e.left_column, &e.right_column])
                        .flatten(),
                )
                .collect();
            // A comma join's WHERE equality is its tree's clause too.
            let mut clauses: Vec<(&String, &String)> = equi
                .iter()
                .chain(&j.where_equalities)
                .map(|(l, r)| if l <= r { (l, r) } else { (r, l) })
                .collect();
            clauses.sort();
            clauses.dedup();
            if clauses.len() + expr_keys.len() != 1
                || !merged.is_empty()
                || !matches!(kind, JoinKind::Inner | JoinKind::Left)
            {
                return None;
            }
            // A WHERE on a member may fix the class to a constant
            // (`joined_redundant_order_select`), or bound it.
            let leaf_names = |n: &JoinNode, key: &str| -> Option<bool> {
                let JoinNode::Leaf { plan, columns, .. } = n else {
                    return None;
                };
                let Statement::Select(leaf) = plan.as_ref() else {
                    return None;
                };
                let Some((_, out)) = columns.iter().find(|(c, _)| c == key) else {
                    return Some(false);
                };
                let (_, field) = leaf.columns.iter().find(|(o, _)| o == out)?;
                Some(filter_names(&leaf.filter, field))
            };
            for m in &members {
                if filter_names(&sel.filter, m) || leaf_names(left, m)? || leaf_names(right, m)? {
                    return None;
                }
            }
            let JoinNode::Leaf { columns, .. } = right.as_ref() else {
                return None;
            };
            let nullable =
                *kind == JoinKind::Left && columns.iter().any(|(key, _)| *key == k.field);
            let mut cleared = sel.clone();
            cleared.order.clear();
            let mut paths = KeyedPaths {
                ordered: true,
                ..KeyedPaths::default()
            };
            let est = self.hash_join_estimate_over_with(&cleared, None, Some(&mut paths))?;
            let left_join = *kind == JoinKind::Left;
            return (key_order_of(
                &est,
                &paths,
                left_join,
                nullable,
                k.ascending,
                self.sort_gucs().disable_cost(),
            ) == KeyOrder::Sorted)
                .then_some(cleared);
        }
        // The leaf of a stored table the key is a column of.
        let leaf = [left.as_ref(), right.as_ref()].into_iter().find_map(|n| {
            let JoinNode::Leaf { plan, columns, .. } = n else {
                return None;
            };
            let (_, out) = columns.iter().find(|(key, _)| *key == k.field)?;
            let Statement::Select(leaf) = plan.as_ref() else {
                return None;
            };
            let (_, field) = leaf.columns.iter().find(|(o, _)| o == out)?;
            Some((
                leaf.table.clone(),
                field.clone(),
                filter_names(&leaf.filter, field),
            ))
        });
        let (table, field, filtered) = leaf?;
        // A WHERE on the column may fix it to a constant, whose class
        // makes the pathkey redundant (`pathkey_is_redundant`) and leaves
        // PostgreSQL nothing to sort: not priced.
        if filtered || filter_names(&sel.filter, &k.field) {
            return None;
        }
        let def = self.lookup(&table)?;
        let column = def.columns.iter().find(|c| c.field() == field)?;
        let attnum = i32::from(def.attnum_of(&column.name)?);
        if self
            .planner_index_relations()
            .iter()
            .any(|ix| ix.table.name == table && ix.keys.first() == Some(&attnum))
        {
            return None;
        }
        let mut cleared = sel.clone();
        cleared.order.clear();
        Some(cleared)
    }

    /// The select with its ORDER BY cleared where the join's cheapest path
    /// is a merge join already in that order (RP-1131): `create_ordered_paths`
    /// keeps the cheapest total path unsorted when its pathkeys hold the
    /// query's (`pathkeys_contained_in`), and a merge join's are its outer
    /// input's, the merge clause's equivalence class. So `e join e e2 on
    /// e.b = e2.b || 'x' order by e.b` is the Merge Join alone. Modelled
    /// for one ORDER BY column that is a bare column of one of the join's
    /// clauses (the merge then leads with it, RP-1367) and that no WHERE
    /// names, with the suffix its direction adds to each merge input's
    /// lead Sort Key (`select_outer_pathkeys_for_merge`
    /// adopts the query's pathkeys: `e.b DESC`, `((e2.b || 'x'::text))
    /// DESC`); one past the default direction only over two Sorts, an
    /// input read presorted through its index being a forward scan's
    /// order. An inner join's
    /// class holds both sides' members, a LEFT join's merge only the
    /// preserved side's, outer (`build_join_pathkeys` gives a JOIN_RIGHT
    /// path none). `None` where the cheapest path is another; a Sort over
    /// it against the merge path is RP-1119's.
    pub(crate) fn joined_merge_order_select(
        &self,
        sel: &secantus_pgplan::Select,
    ) -> Option<(secantus_pgplan::Select, &'static str)> {
        use secantus_pgplan::joins::{JoinKind, JoinNode};
        use secantus_pgplan::Statement;
        let sub = sel.sub.as_ref()?;
        let Statement::JoinRows(j) = sub.plan.as_ref() else {
            return None;
        };
        let [k] = sel.order.as_slice() else {
            return None;
        };
        if sel.join.is_some()
            || k.expr.is_some()
            || k.jsonb
            || k.bpchar
            || !j.needed.contains(&k.field)
        {
            return None;
        }
        let suffix = match (k.ascending, k.nulls) {
            (true, secantus_pgplan::Nulls::Last) => "",
            (true, _) => " NULLS FIRST",
            (false, secantus_pgplan::Nulls::First) => " DESC",
            (false, _) => " DESC NULLS LAST",
        };
        let JoinNode::Join {
            kind,
            left,
            right,
            equi,
            expr_keys,
            merged,
            ..
        } = &j.tree
        else {
            return None;
        };
        if !merged.is_empty() {
            return None;
        }
        // Each clause's bare columns, `[left, right]`.
        let clauses: Vec<[Option<&String>; 2]> = equi
            .iter()
            .map(|(l, r)| [Some(l), Some(r)])
            .chain(
                expr_keys
                    .iter()
                    .map(|e| [e.left_column.as_ref(), e.right_column.as_ref()]),
            )
            .collect();
        // On several clauses (RP-1367) the ORDER BY's class leads the
        // merge's pathkeys (`select_outer_pathkeys_for_merge` adopts the
        // query's when it names one merge clause's class), the rest in the
        // ON's order: one of `sort_inner_and_outer`'s orderings, which
        // cost the same where every clause reads its inputs in the same
        // fractions ([`hash_join_of_with`] prices the merge only then).
        // Modelled where exactly one clause holds the column.
        let ordered = |m: &[Option<&String>; 2]| match kind {
            JoinKind::Inner => m.iter().flatten().any(|c| **c == k.field),
            JoinKind::Left => m[0] == Some(&k.field),
            _ => false,
        };
        if clauses.iter().filter(|m| ordered(m)).count() != 1 {
            return None;
        }
        let members: Vec<&String> = clauses.iter().flatten().flatten().copied().collect();
        // A WHERE on a member may fix the class to a constant, which
        // leaves no merge clause (RP-363) and the pathkey redundant.
        let leaf_names = |n: &JoinNode, key: &str| -> Option<bool> {
            let JoinNode::Leaf { plan, columns, .. } = n else {
                return None;
            };
            let Statement::Select(leaf) = plan.as_ref() else {
                return None;
            };
            let Some((_, out)) = columns.iter().find(|(c, _)| c == key) else {
                return Some(false);
            };
            let (_, field) = leaf.columns.iter().find(|(o, _)| o == out)?;
            Some(filter_names(&leaf.filter, field))
        };
        for m in members {
            if filter_names(&sel.filter, m) || leaf_names(left, m)? || leaf_names(right, m)? {
                return None;
            }
        }
        let mut cleared = sel.clone();
        cleared.order.clear();
        let (_, _, _, pick, _) = self.hash_join_estimate(&cleared)?;
        match pick {
            JoinPick::Merge { b_outer, plan, .. }
                if !(b_outer && *kind == JoinKind::Left)
                    && (suffix.is_empty() || !(plan.presorted.0 || plan.presorted.1)) =>
            {
                Some((cleared, suffix))
            }
            _ => None,
        }
    }

    /// [`Self::hash_join_estimate`] for a two-table inner join planned on
    /// the narrow path (`Select::join`, RP-361): each side's scan reads
    /// the columns the select list takes from it and its join key, and
    /// carries the select list's above the join.
    pub(crate) fn join_select_hash_estimate(
        &self,
        sel: &secantus_pgplan::Select,
    ) -> Option<JoinEstimate> {
        // An ORDER BY column (RP-1056), any other ORDER BY refused: a
        // resjunk entry of the join's target list where the select list
        // does not take it, its width the join's too.
        let order = self.narrow_sort_column(sel)?;
        self.join_select_hash_estimate_with(sel, order, None)
    }

    /// [`Self::join_select_hash_estimate`] with the ORDER BY column `order`
    /// read above the join, also writing to `paths` the paths
    /// [`hash_join_of_with`] weighed (RP-1119).
    fn join_select_hash_estimate_with(
        &self,
        sel: &secantus_pgplan::Select,
        order: Option<(&str, &str)>,
        paths: Option<&mut KeyedPaths>,
    ) -> Option<JoinEstimate> {
        let j = sel.join.as_ref()?;
        if sel.sub.is_some()
            || sel.series.is_some()
            || !sel.windows.is_empty()
            || sel.limit.is_some()
            || sel.offset != 0
            || !matches!(sel.distinct, secantus_pgplan::Distinct::None)
            || sel.with_ties
            || !sel.filter.is_empty()
            || sel.residual.is_some()
            || j.left_sub.is_some()
            || j.right_sub.is_some()
        {
            return None;
        }
        // A constant in the select list adds its type's width to the
        // join's and reads neither side (RP-435); any other computed entry
        // stays unpriced.
        let mut target_width = 0;
        for c in j.exprs.iter().flatten() {
            let secantus_pgplan::ColumnExpr::Const { result_type, .. } = c else {
                return None;
            };
            target_width += type_width(result_type, -1);
        }
        let is_const = |i: usize| j.exprs.get(i).is_some_and(Option::is_some);
        let (a, b) = j.on.as_ref()?;
        // Each side's WHERE as its scan's filter (RP-362). A predicate on a
        // join key puts a constant in the key's equivalence class: an
        // inner join is then left with no join clause (RP-363's Nested
        // Loop, not this plan); a LEFT join whose OUTER key it fixes
        // filters the nullable side by the constant too
        // (`reconsider_outer_join_clauses`, RP-364) and keeps the ON as a
        // redundant clause, whose selectivity is 1 (`norm_selec` above 1).
        let (implied, by) = self.narrow_with_implied(j)?;
        let (filters, redundant) = match by {
            crate::NarrowImplied::Nothing => (implied.filter.clone(), false),
            crate::NarrowImplied::InnerKey => (implied.filter.clone(), true),
            crate::NarrowImplied::NoJoinClause => return None,
        };
        // A WHERE on a LEFT join's nullable side never reaches this path:
        // the narrow planner refuses it, and the general one plans it.
        let left_join = j.left_join;
        let side_filter =
            |table: &str, alias: &str| self.narrow_side_filter(&filters, table, alias, true);
        let side = |(table, alias): &(String, String)| -> Option<HashSide> {
            let key = if a.0 == *alias {
                &a.1
            } else if b.0 == *alias {
                &b.1
            } else {
                return None;
            };
            let count = self
                .storage
                .count_matching(self.db(), table, &Document::new(), None)
                .ok()?;
            let def = self.planner_table(table, count)?.def;
            let mut above: Vec<String> = j
                .columns
                .iter()
                .enumerate()
                .filter(|(i, (_, side, _))| side == alias && !is_const(*i))
                .map(|(_, (_, _, c))| def.field_of(c))
                .collect::<Option<_>>()?;
            if let Some((_, c)) = order.filter(|(a, _)| a == alias) {
                let f = def.field_of(c)?;
                if !above.contains(&f) {
                    above.push(f);
                }
            }
            let field = def.field_of(key)?;
            let mut read = above.clone();
            if !read.contains(&field) {
                read.push(field.clone());
            }
            add_removed_reads(&mut read, alias, &def);
            let filter = side_filter(table, alias)?;
            // A key's bounds filter its own scan, as on the joined-rows
            // path ([`Self::hash_join_estimate`]); any other predicate on
            // it puts a constant in its equivalence class (RP-363).
            if !redundant
                && !filter.is_empty()
                && filter_names(&filter, &field)
                && !bounds_only(&filter, &field)
            {
                return None;
            }
            if redundant {
                return self.fixed_side(table, &filter, &[], &field, &read, &above);
            }
            let mut h = self.hash_side(table, &filter, &field, &read, &above)?;
            self.mark_key_only(&mut h, read.iter().all(|f| *f == field));
            barrier_stand_in(alias, &mut h);
            Some(h)
        };
        // A self-join's two sides share a table; their aliases differ.
        if j.left.1 == j.right.1 {
            return None;
        }
        let mut est = hash_join_of_with(
            side(&j.left)?,
            side(&j.right)?,
            &[],
            left_join,
            redundant,
            JoinFilterCost::default(),
            paths,
        )?;
        est.2 .3 += target_width;
        Some(est)
    }

    /// [`Self::nest_loop_estimate`] for a cross join planned on the narrow
    /// two-table path (`Select::join` with no ON, RP-362): each side's
    /// sequential scan of the columns the select list takes from it, over
    /// tables with no index, and the plan `cheapest_nest_loop` keeps.
    pub(crate) fn join_select_nest_loop_estimate(
        &self,
        sel: &secantus_pgplan::Select,
    ) -> Option<(
        secantus_pgplan::joincost::NestLoopPlan,
        Estimate,
        Estimate,
        Estimate,
    )> {
        let j = sel.join.as_ref()?;
        if j.on.is_some()
            || sel.sub.is_some()
            || sel.series.is_some()
            || !sel.windows.is_empty()
            || sel.limit.is_some()
            || sel.offset != 0
            || !matches!(sel.distinct, secantus_pgplan::Distinct::None)
            || sel.with_ties
            || !sel.filter.is_empty()
            || sel.residual.is_some()
            || j.left_join
            || j.left_sub.is_some()
            || j.right_sub.is_some()
            || !j.filter.is_empty()
            || j.exprs.iter().any(Option::is_some)
            || j.left.1 == j.right.1
        {
            return None;
        }
        // An ORDER BY column (RP-1056), any other ORDER BY refused: read
        // too where the select list does not take it, a resjunk entry the
        // Sort above keys on.
        let order = self.narrow_sort_column(sel)?;
        let indexes = self.planner_index_relations();
        let side = |(table, alias): &(String, String)| -> Option<(Estimate, i64)> {
            if indexes.iter().any(|ix| &ix.table.name == table) {
                return None;
            }
            let def = self.lookup(table)?;
            let mut read: Vec<String> = j
                .columns
                .iter()
                .filter(|(_, side, _)| side == alias)
                .map(|(_, _, c)| def.field_of(c))
                .collect::<Option<_>>()?;
            if let Some((_, c)) = order.filter(|(a, _)| a == alias) {
                let f = def.field_of(c)?;
                if !read.contains(&f) {
                    read.push(f);
                }
            }
            let (above, None) = self.scan_estimate(table, &Document::new(), &read)? else {
                return None;
            };
            add_removed_reads(&mut read, alias, &def);
            let (scan, None) = self.scan_estimate(table, &Document::new(), &read)? else {
                return None;
            };
            Some((scan, above.3))
        };
        let ((a, a_above), (b, b_above)) = (side(&j.left)?, side(&j.right)?);
        let plan = secantus_pgplan::joincost::cheapest_nest_loop(a, b, 0.0);
        let rows = costsize::clamp_row_est(a.2 * b.2);
        let width = a_above + b_above;
        Some((plan, a, b, (plan.startup, plan.total, rows, width)))
    }

    /// One side's WHERE predicates as its scan's filter (RP-362): the
    /// predicates naming `alias`, ANDed. `None`, unless `indexed` (the
    /// caller weighs the index paths, RP-369), for a filtered table with
    /// an index, which an index scan may serve.
    fn narrow_side_filter(
        &self,
        filter: &[secantus_pgplan::JoinPred],
        table: &str,
        alias: &str,
        indexed: bool,
    ) -> Option<Document> {
        let def = self.lookup(table)?;
        let mut clauses = Vec::new();
        // A WHERE over a table with an index may be an index scan's.
        if !indexed
            && filter.iter().any(|p| p.alias == alias)
            && self
                .planner_index_relations()
                .iter()
                .any(|ix| ix.table.name == table)
        {
            return None;
        }
        for pred in filter.iter().filter(|p| p.alias == alias) {
            clauses.push(narrow_pred_clause(pred, def.field_of(&pred.col)?));
        }
        Some(match clauses.len() {
            0 => Document::new(),
            1 => clauses.pop().expect("one clause"),
            _ => bson::doc! { "$and": clauses },
        })
    }

    /// The filters an equivalence class adds to a narrow-path LEFT join
    /// whose WHERE fixes its outer key (RP-364): `(alias, column)` of the
    /// nullable side's key, and the alias whose WHERE fixed it.
    pub(crate) fn join_select_left_implied(
        &self,
        sel: &secantus_pgplan::Select,
    ) -> Option<LeftImplied> {
        let j = sel.join.as_ref()?;
        if !j.left_join {
            return None;
        }
        let (implied, by) = self.narrow_with_implied(j)?;
        if !matches!(by, crate::NarrowImplied::InnerKey) {
            return None;
        }
        // The class's equalities on a key the WHERE did not fix (its
        // repeats are folded, RP-1150, so they are not a suffix of it).
        let added = implied
            .filter
            .iter()
            .filter(|p| !j.filter.contains(p))
            .map(|p| (p.alias.clone(), p.col.clone()))
            .collect();
        // The outer key the WHERE fixed.
        let (a, b) = j.on.as_ref()?;
        let from = if a.0 == j.left.1 {
            a.clone()
        } else {
            b.clone()
        };
        Some((added, from))
    }

    /// The Nested Loop of a narrow-path inner join whose WHERE fixes a join
    /// key to a constant (RP-363): the constant is in the keys' equivalence
    /// class, so each side is filtered by it
    /// (`generate_base_implied_equalities_const`) and no join clause is
    /// left. Each side's scan reads the columns the select list and the ON
    /// take from it, through an index where `set_cheapest` keeps that path
    /// (RP-1065, as [`Self::class_join`] does), else
    /// sequentially; the plan is `cheapest_nest_loop`'s. Also returns the
    /// filters the class adds, `(alias, column)`, and the index each side
    /// reads (left, right).
    #[allow(clippy::type_complexity)]
    pub(crate) fn join_select_implied_estimate(
        &self,
        sel: &secantus_pgplan::Select,
    ) -> Option<(
        secantus_pgplan::joincost::NestLoopPlan,
        Estimate,
        Estimate,
        Estimate,
        Vec<(String, String)>,
        [Option<ScanIndex>; 2],
    )> {
        let j = sel.join.as_ref()?;
        if sel.sub.is_some()
            || sel.series.is_some()
            || !sel.windows.is_empty()
            || sel.limit.is_some()
            || sel.offset != 0
            || !matches!(sel.distinct, secantus_pgplan::Distinct::None)
            || sel.with_ties
            || !sel.filter.is_empty()
            || sel.residual.is_some()
            || j.left_join
            || j.left_sub.is_some()
            || j.right_sub.is_some()
            || j.exprs.iter().any(Option::is_some)
            || j.left.1 == j.right.1
        {
            return None;
        }
        // An ORDER BY column no path yields in order (RP-1119): a Sort
        // over the Nested Loop, the column a resjunk entry of its side's
        // where the select list does not take it. Any other ORDER BY --
        // a join key, which the constant's class makes redundant
        // (`pathkey_is_redundant`), included -- stays unpriced.
        let order = self.narrow_sort_column(sel)?;
        let (a, b) = j.on.as_ref()?;
        let (implied, by) = self.narrow_with_implied(j)?;
        if !matches!(by, crate::NarrowImplied::NoJoinClause) {
            return None;
        }
        let side =
            |(table, alias): &(String, String)| -> Option<(Estimate, i64, Option<ScanIndex>)> {
                let key = if a.0 == *alias {
                    &a.1
                } else if b.0 == *alias {
                    &b.1
                } else {
                    return None;
                };
                let def = self.lookup(table)?;
                let mut above: Vec<String> = j
                    .columns
                    .iter()
                    .filter(|(_, side, _)| side == alias)
                    .map(|(_, _, c)| def.field_of(c))
                    .collect::<Option<_>>()?;
                if let Some((_, c)) = order.filter(|(a, _)| a == alias) {
                    let f = def.field_of(c)?;
                    if !above.contains(&f) {
                        above.push(f);
                    }
                }
                let mut read = above.clone();
                let field = def.field_of(key)?;
                if !read.contains(&field) {
                    read.push(field);
                }
                add_removed_reads(&mut read, alias, &def);
                // The side's index paths are weighed here, so a WHERE over an
                // indexed table is priced too.
                let filter = self.narrow_side_filter(&implied.filter, table, alias, true)?;
                let (scan, index) = self.cheapest_filtered_scan(table, &filter, &read)?;
                let (width, None) = self.scan_estimate(table, &Document::new(), &above)? else {
                    return None;
                };
                Some((scan, width.3, index))
            };
        let (sa, a_above, ia) = side(&j.left)?;
        let (sb, b_above, ib) = side(&j.right)?;
        let plan = secantus_pgplan::joincost::cheapest_nest_loop(sa, sb, 0.0);
        let rows = costsize::clamp_row_est(sa.2 * sb.2);
        // The class's equalities on a key the WHERE did not fix (its
        // repeats are folded, RP-1150, so they are not a suffix of it).
        let added = implied
            .filter
            .iter()
            .filter(|p| !j.filter.contains(p))
            .map(|p| (p.alias.clone(), p.col.clone()))
            .collect();
        Some((
            plan,
            sa,
            sb,
            (plan.startup, plan.total, rows, a_above + b_above),
            added,
            [ia, ib],
        ))
    }

    /// One table of a hash join priced by `cost_hashjoin` (RP-330): its
    /// scan's estimate reading `read`, the width of `above` (the columns
    /// it carries above the join), and its key `field`'s statistics.
    /// `None` where the key column is not analysed.
    /// One analysed column's statistics as `eqjoinsel` reads them
    /// (`get_variable_numdistinct`, its null fraction and MCV list).
    /// `None` where the column was never measured or its distinct count is
    /// the 200 default, which the estimates here do not model.
    /// `nulltestsel` for `field IS NULL` over user table `table`
    /// (RP-1130): the column's measured null fraction, `DEFAULT_UNK_SEL`
    /// where no statistics row holds it.
    fn null_test_sel(&self, table: &str, field: &str) -> f64 {
        let stats = self
            .storage
            .count_matching(self.db(), table, &Document::new(), None)
            .ok()
            .and_then(|count| self.planner_table(table, count))
            .and_then(|pt| Some(pt.analyzed.as_ref()?.get(field)?.as_ref()?.stats));
        // `DEFAULT_UNK_SEL`.
        stats.map_or(0.005, |s| f64::from(s.null_frac))
    }

    /// The widths of `fields` of user table `table` as a scan of it reads
    /// them once ANALYZE measured it (`stawidth`; a column it did not
    /// measure, its type's): `None` for a table never analysed (RP-1099).
    pub(crate) fn analysed_field_widths(&self, table: &str, fields: &[String]) -> Option<Vec<i64>> {
        let count = self
            .storage
            .count_matching(self.db(), table, &Document::new(), None)
            .ok()?;
        let pt = self.planner_table(table, count)?;
        let stats = pt.analyzed.as_ref()?;
        fields
            .iter()
            .map(|f| output_width(&pt.def, Some(stats), std::slice::from_ref(f)))
            .collect()
    }

    /// `get_variable_numdistinct` of column `field` of analysed user table
    /// `table` ([`Self::analysed_key`]): `None` where it was not measured.
    pub(crate) fn analysed_ndistinct(&self, table: &str, field: &str) -> Option<f64> {
        Some(self.analysed_key(table, field)?.ndistinct)
    }

    fn analysed_key(&self, table: &str, field: &str) -> Option<AnalysedKey> {
        let count = self
            .storage
            .count_matching(self.db(), table, &Document::new(), None)
            .ok()?;
        let pt = self.planner_table(table, count)?;
        let column = pt.def.columns.iter().find(|c| c.field() == field)?.clone();
        let analysed = pt.analyzed.as_ref()?.get(field)?.as_ref()?;
        let (stats, slots) = (analysed.stats, analysed.slots.clone());
        let unique = pt.unique.iter().any(|u| u == field);
        // `get_variable_numdistinct`: a unique column's distinct count
        // is its non-null rows; a negative `stadistinct` is a fraction
        // of the rows; none measured is the 200 default.
        let null_frac = f64::from(stats.null_frac);
        let stadistinct = if unique {
            -(1.0 - null_frac)
        } else {
            f64::from(stats.distinct)
        };
        let nd = if stadistinct > 0.0 {
            stadistinct
        } else if stadistinct < 0.0 {
            -stadistinct * pt.tuples
        } else {
            return None;
        };
        let ndistinct = costsize::clamp_row_est(nd.min(pt.tuples.max(1.0)));
        let mcv = slots.as_ref().map(|s| s.mcv.clone()).unwrap_or_default();
        Some(AnalysedKey {
            tuples: pt.tuples,
            column,
            stats,
            slots,
            unique,
            ndistinct,
            null_frac,
            mcv,
        })
    }

    /// One side of the three-table join search (`join_search`) over
    /// an analysed user table (RP-1059): the join on `key` of `table`,
    /// read through `filter`, the side's scan, rows and key statistics
    /// those of a two-table hash join's side ([`Self::hash_side`]), its
    /// path in the key's order the whole scan of the one B-tree leading
    /// with the key, as `cost_index` sizes it over the analysed table.
    /// `read` are the table's fields the query reads (its index-only
    /// scans), the key's beside them. `None` where the table was never analysed (the search's
    /// own defaults price it), the key is not measured, or the side is
    /// not one this models: a WHERE fixing a unique index (an
    /// `inner_unique` side the search does not weigh), an index leading
    /// with the key that is not one plain B-tree.
    pub(crate) fn analysed_join_side(
        &self,
        table: &str,
        key: &str,
        filter: &Document,
        read: &[String],
    ) -> Option<AnalysedSide> {
        let count = self
            .storage
            .count_matching(self.db(), table, &Document::new(), None)
            .ok()?;
        let pt = self.planner_table(table, count)?;
        pt.analyzed.as_ref()?;
        let field = pt.def.field_of(key)?;
        let mut read = read.to_vec();
        if !read.contains(&field) {
            read.push(field.clone());
        }
        let mut h = self.hash_side(table, filter, &field, &read, &read)?;
        if h.no_stats || h.default_nd || h.one_row {
            return None;
        }
        // The side read through its key's index is already in the key's
        // order (RP-978); otherwise that index's whole scan is its
        // ordered path, index-only where the index holds every column the
        // side reads, its WHERE's included (`check_index_only`), its heap
        // fetches cut by the visibility map's all-visible fraction.
        let by_key = h.reads_key_index();
        if !by_key {
            let quals = costsize::conjuncts(filter);
            let covered = h.key_index.as_ref().is_some_and(|k| {
                read.iter().all(|f| index_returns(&k.index.columns, f))
                    && quals
                        .as_ref()
                        .is_some_and(|q| q.iter().all(|(f, _)| k.index.columns.contains(f)))
            });
            self.mark_key_only(&mut h, covered);
        }
        let ordered = if h.key_indexed {
            let k = h.key_index.as_ref()?;
            Some(if by_key {
                (h.scan.0, h.scan.1)
            } else {
                costsize::ordered_index_scan_with(
                    &k.rel,
                    &k.index,
                    &k.quals,
                    costsize::ColSel::Ndistinct(k.ndistinct),
                )
            })
        } else {
            None
        };
        let side = secantus_pgplan::joincost::JoinSide {
            rows: h.scan.2,
            rel_rows: h.rel_rows,
            tuples: h.tuples,
            scan: (h.scan.0, h.scan.1),
            startup_scan: (h.scan.0, h.scan.1),
            scan_ordered: by_key,
            ordered,
            unique: h.unique,
            ndistinct: h.stats.0,
            default_ndistinct: false,
            key_ops: 0.0,
            width: None,
            extra: secantus_pgplan::joincost::ExtraKeys::default(),
            null_frac: h.stats.1,
            mcv_freq: h.stats.2.first().map_or(0.0, |m| f64::from(m.1)),
            markable: true,
        };
        Some(AnalysedSide { side, hash: h })
    }

    /// The index the ordered path of a side of the three-table join search
    /// reads over a table never analysed ([`PgHandler::join_side`]), and
    /// whether that scan is index-only, as [`AnalysedSide::ordered_index`]
    /// is over an analysed one: the one index leading with `key`, where it
    /// holds `read`, the table's fields the query and its joins read, and
    /// its WHERE's (`check_index_only`). `None` for no such index, or more
    /// than one.
    pub(crate) fn unanalysed_ordered_index(
        &self,
        table: &str,
        key: &str,
        filter: &Document,
        read: &[String],
    ) -> Option<(String, bool)> {
        let def = self.lookup(table)?;
        let field = def.field_of(key)?;
        let column = |k: &i32| -> Option<String> {
            let i = usize::try_from(*k).ok()?.checked_sub(1)?;
            Some(def.columns.get(i)?.field())
        };
        let indexes = self.planner_index_relations();
        let mut leading = indexes.iter().filter(|ix| {
            ix.table.name == table && ix.keys.first().and_then(column).as_ref() == Some(&field)
        });
        let (Some(ix), None) = (leading.next(), leading.next()) else {
            return None;
        };
        let held: Vec<String> = ix.keys.iter().filter_map(column).collect();
        let mut quals = Vec::new();
        crate::filter_fields(filter, &mut quals)?;
        let only =
            self.index_only_scans() && read.iter().chain(&quals).all(|f| index_returns(&held, f));
        Some((ix.name.clone(), only))
    }

    fn hash_side(
        &self,
        table: &str,
        filter: &Document,
        field: &str,
        read: &[String],
        above: &[String],
    ) -> Option<HashSide> {
        self.hash_side_with(table, filter, &[], field, read, above)
    }

    /// [`Self::hash_side`] of a scan that also runs `exprs`, comparisons
    /// of expressions with constants, per row (RP-423): its sequential
    /// scan priced as a lone scan's residual is.
    fn hash_side_with(
        &self,
        table: &str,
        filter: &Document,
        exprs: &[secantus_pgplan::ExprQual],
        field: &str,
        read: &[String],
        above: &[String],
    ) -> Option<HashSide> {
        self.hash_side_or(table, filter, exprs, field, read, above, false)
    }

    /// [`Self::hash_side_with`], with `bitmap_or` also taking a Bitmap
    /// Heap Scan over a BitmapOr where that is the side's cheapest path
    /// (`generate_bitmap_or_paths`, RP-1413). Only a two-table join's
    /// drawing places its arms (`index_path_node`, `attach_join_where`):
    /// a semi join's, a chain's and the other consumers of a side name its
    /// index alone, and decline it.
    #[allow(clippy::too_many_arguments)]
    fn hash_side_or(
        &self,
        table: &str,
        filter: &Document,
        exprs: &[secantus_pgplan::ExprQual],
        field: &str,
        read: &[String],
        above: &[String],
        bitmap_or: bool,
    ) -> Option<HashSide> {
        // A partial index whose predicate reads the join key may be one the
        // join clause, strict, implies (`check_index_predicates` takes the
        // join clauses movable to the relation too): not modelled (RP-1412).
        let key_predicate = self.btree_shapes(table).iter().any(|s| {
            s.is_partial()
                && s.plain_predicate().is_none_or(|p| {
                    let mut read = Vec::new();
                    crate::filter_fields(p, &mut read).is_none() || read.iter().any(|f| f == field)
                })
        });
        if key_predicate {
            return None;
        }
        let indexes = self.planner_index_relations();
        let indexed = indexes.iter().any(|ix| ix.table.name == table);
        // A filtered side over a table with an index is read through the
        // index where `set_cheapest` keeps that path (RP-369): `cost_index`
        // as a lone scan of the table prices it. Where the comparison is
        // not modelled -- or a sequential scan may win, which
        // `index_scan_estimate` does not tell apart -- the side is not
        // priced.
        // A WHERE no index of the table reads leaves the sequential scan
        // its side's cheapest unparameterized path: an index's whole scan
        // costs more, and is kept only for its order, which the merge
        // paths weigh from `key_index` (RP-381).
        // An OR is read by an index only where one of its columns is
        // (`generate_bitmap_or_paths`, RP-1242), or where it implies a
        // partial index's predicate (`predicate_implied_by`), which is not
        // modelled.
        let partial = indexed
            && costsize::conjuncts(filter).is_none()
            && self.partial_may_serve(table, filter)?;
        if partial && top_conjuncts(filter)?.iter().any(|c| c.contains_key("$or")) {
            return None;
        }
        let index_reads_filter = || {
            let mut read_by_filter = Vec::new();
            if partial || crate::filter_fields(filter, &mut read_by_filter).is_none() {
                return true;
            }
            indexes.iter().any(|ix| {
                ix.table.name == table
                    && ix.keys.iter().any(|k| {
                        // An expression key may read any column.
                        *k == 0
                            || usize::try_from(*k)
                                .ok()
                                .and_then(|k| k.checked_sub(1))
                                .and_then(|i| ix.table.columns.get(i))
                                .is_some_and(|c| read_by_filter.contains(&c.field()))
                    })
            })
        };
        let (scan, index) = if !exprs.is_empty() {
            // An index leading with the join key is the side's ordered and
            // parameterized paths, which the join's path search weighs
            // from `key_index` beside this scan, its quals and all
            // (RP-1117).
            (
                self.residual_scan_beside(table, filter, exprs, read, &[], Some(field))?,
                None,
            )
        } else if !filter.is_empty() && indexed && index_reads_filter() {
            let mut found = None;
            for ix in indexes.iter().filter(|ix| ix.table.name == table) {
                let key: Option<Vec<String>> = ix
                    .keys
                    .iter()
                    .map(|k| {
                        let i = usize::try_from(*k).ok()?.checked_sub(1)?;
                        Some(ix.table.columns.get(i)?.field())
                    })
                    .collect();
                if let Some(est) = self.index_scan_estimate(table, filter, read, &key?) {
                    found = Some((est, Some(ScanIndex::plain(ix.name.clone()))));
                    break;
                }
            }
            // No index path won: the sequential scan, where it is the
            // cheaper path (`set_cheapest`, RP-926) -- a bound on the key
            // that keeps most rows (RP-978) -- or an Index Only Scan of
            // one index, where that index holds every column the side
            // reads (`check_index_only`, RP-1356), or with `bitmap_or` a
            // BitmapOr (RP-1413).
            match found {
                Some(f) => f,
                None => match self.user_scan_path_reading(table, filter, read, &[])? {
                    (scan, None) => (scan, None),
                    (scan, Some(ix))
                        if (ix.only || !ix.predicate.is_empty())
                            && ix.bitmap.is_none()
                            && ix.or_arms.is_empty() =>
                    {
                        (scan, Some(ix))
                    }
                    (scan, Some(ix)) if bitmap_or && ix.bitmap.is_some() => (scan, Some(ix)),
                    _ => return None,
                },
            }
        } else {
            // A partial index the side's WHERE implies, read whole for its
            // predicate (RP-1412), is the one index path a WHERE no index
            // key reads opens.
            match self.scan_estimate(table, filter, read)? {
                (scan, None) => (scan, None),
                (scan, Some(ix))
                    if !ix.predicate.is_empty() && ix.bitmap.is_none() && ix.or_arms.is_empty() =>
                {
                    (scan, Some(ix))
                }
                _ => return None,
            }
        };
        self.hash_side_over((scan, index), table, filter, exprs, field, above)
    }

    /// [`Self::hash_side_with`] of a side the join key's constant filters,
    /// its key's equality in `filter` (RP-1149): no path of it is ordered
    /// or parameterized by the join clause, so its scan is its cheapest
    /// one, of whatever kind ([`Self::cheapest_side_scan`]).
    fn fixed_side(
        &self,
        table: &str,
        filter: &Document,
        exprs: &[secantus_pgplan::ExprQual],
        field: &str,
        read: &[String],
        above: &[String],
    ) -> Option<HashSide> {
        let scan = self.cheapest_side_scan(table, filter, exprs, read)?;
        self.hash_side_over(scan, table, filter, exprs, field, above)
    }

    /// A join side over its chosen scan, `(scan, index)`.
    fn hash_side_over(
        &self,
        (scan, index): (Estimate, Option<ScanIndex>),
        table: &str,
        filter: &Document,
        exprs: &[secantus_pgplan::ExprQual],
        field: &str,
        above: &[String],
    ) -> Option<HashSide> {
        let indexes = self.planner_index_relations();
        let (width, None) = self.scan_estimate(table, &Document::new(), above)? else {
            return None;
        };
        // A table never analysed has no statistics for the key
        // (RP-1019): `get_variable_numdistinct`'s fallback -- a unique
        // column's rows, a table under `DEFAULT_NUM_DISTINCT` rows its
        // rows, else that default -- no NULLs and no MCVs.
        let (key, unanalysed) = match self.analysed_key(table, field) {
            Some(k) => (Some(k), None),
            None => (None, Some(self.unanalysed_key(table, field)?)),
        };
        let (col, nd, null_frac, mcv, unique, tuples, default_nd) = match (&key, &unanalysed) {
            (Some(k), _) => (
                k.column.clone(),
                k.ndistinct,
                k.null_frac,
                k.mcv.clone(),
                k.unique,
                k.tuples,
                false,
            ),
            (None, Some(u)) => (
                u.column.clone(),
                u.ndistinct,
                0.0,
                Vec::new(),
                u.unique,
                u.tuples,
                u.default_nd,
            ),
            (None, None) => return None,
        };
        let col = &col;
        let (numeric, ordered) = self.column_key_order(col);
        // `innerrel_is_unique` from the side's own restriction: its WHERE
        // fixes every key column of a unique index to a constant, so the
        // scan returns at most one row and the join is `inner_unique`
        // with this side inner (RP-369).
        let mut fixed = Vec::new();
        crate::explain::constant_equalities(filter, &mut fixed);
        let one_row = indexes.iter().any(|ix| {
            ix.table.name == table
                && ix.unique
                && !ix.exclusion
                && !ix.keys.is_empty()
                && ix.keys.iter().all(|k| {
                    usize::try_from(*k)
                        .ok()
                        .and_then(|k| k.checked_sub(1))
                        .and_then(|i| ix.table.columns.get(i))
                        .is_some_and(|c| fixed.contains(&c.field()))
                })
        });
        // A partial index the side's WHERE does not imply is no path of it
        // (RP-1412).
        let unserving: Vec<String> = if self.partial_may_serve(table, filter) == Some(false) {
            self.btree_shapes(table)
                .iter()
                .filter(|s| s.is_partial())
                .map(|s| s.name.clone())
                .collect()
        } else {
            Vec::new()
        };
        let leading: Vec<_> = indexes
            .iter()
            .filter(|ix| {
                !unserving.contains(&ix.name)
                    && ix.table.name == table
                    && ix
                        .keys
                        .first()
                        .and_then(|k| usize::try_from(*k).ok()?.checked_sub(1))
                        .and_then(|i| ix.table.columns.get(i))
                        .is_some_and(|c| c.field() == field)
            })
            .collect();
        let key_indexed = !leading.is_empty();
        // The side read through the one index leading with its key: that
        // scan is the side's ordered path, and the index probed by the
        // other side's key carries the WHERE's quals beside the join's
        // (`Index Cond: ((a = e.a) AND (a < 10))`, RP-978).
        let reads_key_index =
            matches!(leading.as_slice(), [ix] if index.as_ref().is_some_and(|r| r.name == ix.name));
        let mut key_index = if key_indexed && (index.is_none() || reads_key_index) {
            self.key_index_by(table, filter, nd, scan.2, true, |ix| {
                (
                    ix.field == field,
                    ix.columns[1..].iter().any(|c| c == field),
                )
            })
        } else {
            None
        };
        // The expression comparisons the scan runs are quals of its index
        // paths too, checked on each row they fetch (RP-1117); `where_sel`
        // already counts their selectivity.
        if let Some(k) = key_index.as_mut() {
            for q in exprs {
                k.quals.extend(q.cost_quals(&explain_pattern));
            }
        }
        // The name a merge reading `key_index` presorted prints (RP-401).
        let key_index_name = match leading.as_slice() {
            [ix] => Some(ix.name.clone()),
            _ => None,
        };
        Some(HashSide {
            scan,
            index,
            one_row,
            above: width.3,
            pg_type: col.pg_type.clone(),
            collation: Self::column_collation(col),
            stats: (nd, null_frac, mcv),
            unique,
            tuples,
            column: key
                .as_ref()
                .and_then(|key| key.slots.clone().map(|sl| (key.stats, sl))),
            numeric,
            ordered,
            key_indexed,
            key_index,
            key_index_name,
            key_ops: 0.0,
            key_expr: false,
            default_nd,
            group_nd: (nd, default_nd),
            no_stats: key.is_none(),
            key_only_read: false,
            rel_rows: scan.2,
            partial: self.partial_rel(table),
        })
    }

    /// The join key `field` of user table `table` where the table holds no
    /// statistics (RP-1019): `get_variable_numdistinct` with none -- a
    /// unique column's distinct count is the relation's rows, a relation of
    /// fewer than `DEFAULT_NUM_DISTINCT` rows its rows, else that default
    /// (`isdefault`). `None` where the table was analysed: its missing
    /// column statistics are not this case.
    fn unanalysed_key(&self, table: &str, field: &str) -> Option<UnanalysedKey> {
        let count = self
            .storage
            .count_matching(self.db(), table, &Document::new(), None)
            .ok()?;
        let pt = self.planner_table(table, count)?;
        if pt.analyzed.is_some() {
            return None;
        }
        let column = pt.def.columns.iter().find(|c| c.field() == field)?.clone();
        let unique = pt.unique.iter().any(|u| u == field);
        let (ndistinct, default_nd) = if unique || pt.tuples < 200.0 {
            (costsize::clamp_row_est(pt.tuples), false)
        } else {
            (200.0, true)
        };
        Some(UnanalysedKey {
            tuples: pt.tuples,
            column,
            unique,
            ndistinct,
            default_nd,
        })
    }

    /// The plain B-tree of `table` whose key columns are `columns`, sized
    /// and correlated as [`Self::key_index_by`] does (RP-354): one of the
    /// indexes a parameterized scan may read.
    fn key_index_of(
        &self,
        table: &str,
        columns: &[String],
        key: &AnalysedKey,
        rows: f64,
    ) -> Option<KeyIndex> {
        self.key_index_by(table, &Document::new(), key.ndistinct, rows, false, |ix| {
            (ix.columns == columns, false)
        })
    }

    /// Does user table `table` have a partial index? `None` where its
    /// indexes cannot be read.
    fn has_partial_index(&self, table: &str) -> Option<bool> {
        let indexes = self.storage.list_indexes(self.db(), table).ok()?;
        Some(
            indexes
                .iter()
                .any(|ix| secantus_storage::index_ready(ix) && crate::has_sql_predicate(ix)),
        )
    }

    /// `check_index_predicates` over user table `table`'s partial B-trees
    /// for a scan restricted by `filter`: each one whose predicate the
    /// WHERE implies (`predOK`), sized as `plancat` sizes it, and skipping
    /// each one it does not, which PostgreSQL builds no path through
    /// (RP-1412). Implied is proven as `predicate_implied_by` proves it
    /// where each of the predicate's conjuncts is one of the WHERE's or a
    /// single clause on its column implies it through its operator
    /// (`operator_predicate_proof`, `a > 600` implying `a > 500`, RP-1949);
    /// an `IS NOT NULL` is implied by a strict clause on its column too.
    /// Not implied where no clause names a column the predicate reads, an
    /// equality refutes one of its equalities, or every condition is one
    /// the proof reads and it proves nothing. A clause the predicate
    /// implies (`b <> 'v2'` under `b = 'v1'`) is no qual of the scan.
    /// `None` where it cannot tell (a predicate or clause the storage
    /// filter does not express, or the proof does not read), and where a
    /// column has one clause the predicate implies and another it does
    /// not.
    fn implied_partials(
        &self,
        table: &str,
        filter: &Document,
        pt: &crate::PlannerTable,
    ) -> Option<Vec<ImpliedPartial>> {
        let shapes: Vec<_> = self
            .btree_shapes(table)
            .into_iter()
            .filter(|s| s.is_partial())
            .collect();
        if shapes.is_empty() {
            return Some(Vec::new());
        }
        let mut named = Vec::new();
        crate::filter_fields(filter, &mut named)?;
        // The WHERE's clauses, each one comparison of a field: an `OR`
        // that is the storage's form of one comparison (a float's NaN arm,
        // a timestamp's companion) is that comparison; any other is an
        // `OR` of the query's own, proved from its arms.
        let tops = top_conjuncts(filter)?;
        let (conds, ors) = storage_conditions(filter)?;
        // A plain value an equality compares with.
        let eq_value = |v: &Bson| -> Option<Bson> {
            match v {
                Bson::Document(d) if d.len() == 1 => match d.get("$eq")? {
                    Bson::Document(_) => None,
                    e => Some(e.clone()),
                },
                Bson::Document(_) | Bson::RegularExpression(_) => None,
                v => Some(v.clone()),
            }
        };
        // The column of a field, and the operator family its comparisons
        // are proved under.
        let column = |f: &str| pt.def.columns.iter().find(|c| c.field() == f);
        let family = |f: &str| {
            column(f).map_or(crate::predtest::Family::Other, |c| {
                crate::predtest::Family::of(
                    &c.pg_type,
                    secantus_pgplan::collation::column_collation(c),
                )
            })
        };
        // `operator_predicate_proof`: does condition `c` on field `f` imply
        // condition `p` on it (RP-1949)? `None` where it cannot tell.
        let implies =
            |f: &str, c: &Bson, p: &Bson| crate::predtest::condition_implies(c, p, &family(f));
        let mut out = Vec::new();
        let mut defs: Option<Vec<secantus_pgplan::IndexDefText>> = None;
        for shape in shapes {
            // A predicate on no column the WHERE names is not implied,
            // whatever it says.
            let read = shape.predicate_reads()?;
            if !named.iter().any(|f| read.contains(f)) {
                continue;
            }
            let plain = shape.plain_predicate()?;
            let pred = match storage_conditions(plain)? {
                (pred, ors) if ors.is_empty() => pred,
                _ => return None,
            };
            let mut pred_fields: Vec<String> = pred.iter().map(|(f, _)| f.clone()).collect();
            pred_fields.dedup();
            if pred.is_empty() {
                continue;
            }
            // An `OR` reading a column of the predicate: proved only from
            // each of its arms (`predicate_implied_by`), which is not
            // modelled, but one whose arm is an equality of the column
            // with another value than the predicate's, and no other
            // conjunct reading the column, refutes it.
            let reads = |c: &Document, f: &str| {
                let mut read = Vec::new();
                crate::filter_fields(c, &mut read).is_none() || read.iter().any(|r| r == f)
            };
            if ors.iter().any(|c| pred_fields.iter().any(|f| reads(c, f))) {
                let refuted = pred.iter().any(|(f, pv)| {
                    let Some(pv) = eq_value(pv) else {
                        return false;
                    };
                    let arm_refutes = |arm: &Bson| {
                        arm.as_document().is_some_and(|a| {
                            a.len() == 1
                                && a.get(f).and_then(eq_value).is_some_and(|v| {
                                    std::mem::discriminant(&v) == std::mem::discriminant(&pv)
                                        && v != pv
                                })
                        })
                    };
                    let or_refutes = |c: &Document| {
                        c.len() == 1
                            && c.get_array("$or")
                                .is_ok_and(|arms| arms.iter().any(arm_refutes))
                    };
                    tops.iter().any(or_refutes)
                        && tops.iter().all(|c| or_refutes(c) || !reads(c, f))
                });
                if refuted {
                    continue;
                }
                return None;
            }
            // A conjunct the WHERE holds, one a single clause on its column
            // implies through its operator, or an `IS NOT NULL` a strict
            // clause on its column proves (`predicate_implied_by`'s
            // strictness proof).
            let proved = |p: &(String, Bson)| {
                conds.contains(p)
                    || (is_not_null(&p.1) && conds.iter().any(|(f, v)| *f == p.0 && strict(v)))
                    || conds
                        .iter()
                        .any(|(f, v)| *f == p.0 && implies(f, v, &p.1) == Some(true))
            };
            if !pred.iter().all(proved) {
                let refuted = pred.iter().any(|(f, pv)| {
                    let Some(pv) = eq_value(pv) else {
                        return false;
                    };
                    conds.iter().any(|(cf, cv)| {
                        cf == f
                            && eq_value(cv).is_some_and(|cv| {
                                std::mem::discriminant(&cv) == std::mem::discriminant(&pv)
                                    && cv != pv
                            })
                    })
                });
                // Every condition on the predicate's columns read, and
                // each one's comparison with a conjunct on its column
                // decided, the proof is PostgreSQL's: what it does not
                // prove, `predicate_implied_by` does not either, and the
                // index is no path (`predOK` false).
                let read = |v: &Bson| crate::predtest::conjunction(v).is_some() || is_not_null(v);
                let decided = pred.iter().all(|(f, p)| {
                    read(p)
                        && conds.iter().filter(|(cf, _)| cf == f).all(|(_, c)| {
                            read(c)
                                && (is_not_null(p) || is_not_null(c) || implies(f, c, p).is_some())
                        })
                });
                if refuted || decided {
                    continue;
                }
                return None;
            }
            // `indrestrictinfo`: a clause the predicate implies -- equal to
            // one of its conjuncts, or implied by one through its operator
            // -- is no qual of the index's scan. A clause's `IS NOT NULL`
            // (or the guard a `<>` lowers with) is implied by a strict
            // conjunct on its column (`predicate_implied_by_simple_clause`).
            let dropped = |c: &(String, Bson)| {
                pred.contains(c)
                    || pred
                        .iter()
                        .any(|(f, v)| *f == c.0 && implies(f, v, &c.1) == Some(true))
                    || (is_not_null(&c.1) && pred.iter().any(|(f, v)| *f == c.0 && strict(v)))
            };
            // The fields each of whose clauses is dropped, and on another
            // field the kinds of qual each of whose clauses is: a kind with
            // a clause dropped and another kept is not modelled.
            let mut exact: Vec<String> = Vec::new();
            let mut kinds: Vec<(String, QualKind)> = Vec::new();
            for f in &pred_fields {
                let on: Vec<&(String, Bson)> = conds.iter().filter(|c| c.0 == *f).collect();
                if on.is_empty() {
                    continue;
                }
                if on.iter().all(|c| dropped(c)) {
                    exact.push(f.clone());
                    continue;
                }
                let mut seen: Vec<QualKind> = Vec::new();
                for c in &on {
                    match QualKind::of_condition(&c.1) {
                        Some(k) if !seen.contains(&k) => seen.push(k),
                        Some(_) => {}
                        None if dropped(c) => return None,
                        None => {}
                    }
                }
                for k in seen {
                    let of: Vec<&&(String, Bson)> = on
                        .iter()
                        .filter(|c| QualKind::of_condition(&c.1) == Some(k))
                        .collect();
                    match (of.iter().all(|c| dropped(c)), of.iter().any(|c| dropped(c))) {
                        (true, _) => kinds.push((f.clone(), k)),
                        (false, true) => return None,
                        (false, false) => {}
                    }
                }
            }
            // What EXPLAIN leaves out of the scan's quals beside the
            // predicate's own conjuncts: each `column operator` a dropped
            // clause on the column prints as.
            let mut implied: Vec<String> = Vec::new();
            for (f, ks) in exact
                .iter()
                .map(|f| (f, QualKind::ALL.to_vec()))
                .chain(kinds.iter().map(|(f, k)| (f, vec![*k])))
            {
                if let Some(c) = column(f) {
                    for k in ks {
                        implied.extend(k.symbols().iter().map(|op| format!("{} {op}", c.name)));
                    }
                }
            }
            let (pages, height, tuples) = self.partial_index_size(table, pt, &shape)?;
            // `add_predicate_to_index_quals`: the predicate's conjuncts no
            // index qual implies -- all but one of a key column a clause
            // on it that stays an index qual bounds -- are its
            // selectivity.
            let keys = shape.key_fields();
            let selective: Vec<Bson> = pred
                .iter()
                .filter(|p| exact.contains(&p.0) || !keys.contains(&p.0))
                .map(|(f, v)| {
                    let mut d = Document::new();
                    d.insert(f.clone(), v.clone());
                    Bson::Document(d)
                })
                .collect();
            let selectivity = if selective.is_empty() {
                1.0
            } else {
                self.restriction_selectivity(table, &bson::doc! { "$and": selective })?
            };
            let def = defs
                .get_or_insert_with(|| self.index_defs())
                .iter()
                .find(|(oid, _, _)| *oid == shape.oid)?
                .1
                .clone();
            let (_, text) = def.split_once(" WHERE ")?;
            let columns = shape.key_fields().to_vec();
            out.push(ImpliedPartial {
                name: shape.name.clone(),
                index: costsize::Index {
                    field: columns.first()?.clone(),
                    unique: shape.is_unique() && columns.len() == 1,
                    pages,
                    height,
                    columns,
                    correlation: Some(0.0),
                    visible: 0.0,
                    tuples: Some(tuples),
                    predicate: Some(selectivity),
                    hash: false,
                    later: Vec::new(),
                },
                fields: exact,
                kinds,
                predicate: crate::explain::split_conjuncts(text),
                implied,
            });
        }
        Some(out)
    }

    /// Whether a partial index of user table `table` may be a path of its
    /// scan through `filter`: one the WHERE implies, or one it may
    /// ([`Self::implied_partials`] cannot tell). `None` where the table
    /// cannot be read.
    fn partial_may_serve(&self, table: &str, filter: &Document) -> Option<bool> {
        if !self.has_partial_index(table)? {
            return Some(false);
        }
        let count = self
            .storage
            .count_matching(self.db(), table, &Document::new(), None)
            .ok()?;
        let pt = self.planner_table(table, count)?;
        Some(
            self.implied_partials(table, filter, &pt)
                .is_none_or(|p| !p.is_empty()),
        )
    }

    /// The one plain B-tree `pick` says `(is the one, rules the estimate
    /// out)` of, scanned with `filter`.
    fn key_index_by(
        &self,
        table: &str,
        filter: &Document,
        ndistinct: f64,
        rows: f64,
        key_quals: bool,
        pick: impl Fn(&costsize::Index) -> (bool, bool),
    ) -> Option<KeyIndex> {
        let planned = self.planner_filter(table, filter);
        let filter: &Document = &planned;
        let count = self
            .storage
            .count_matching(self.db(), table, &Document::new(), None)
            .ok()?;
        let pt = self.planner_table(table, count)?;
        let mut indexes = self.cost_indexes(table, &pt.def, count as u64);
        // An OR, a null test or a pattern match none of whose columns an
        // index holds is checked on each row an index path fetches
        // (RP-1242).
        let mut quals = Vec::new();
        for c in top_conjuncts(filter)? {
            if let Some(plain) = costsize::conjuncts(&c) {
                quals.extend(plain);
                continue;
            }
            let mut read = Vec::new();
            crate::filter_fields(&c, &mut read)?;
            let clauses = crate::where_clauses(&c, &explain_pattern)?;
            if indexes
                .iter()
                .any(|ix| ix.columns.iter().any(|f| read.contains(f)))
                || self.has_partial_index(table)?
            {
                return None;
            }
            quals.push((
                String::new(),
                costsize::Qual::Filter(crate::clause_operators(&clauses)?),
            ));
        }
        // A table never analysed has no correlation to read: `btcostestimate`
        // leaves it 0 (RP-1019).
        let correlations = pt
            .analyzed
            .as_ref()
            .map(|stats| self.stats_correlations(&pt.def, stats));
        let mut found: Option<costsize::Index> = None;
        for ix in &mut indexes {
            // An index holding it at the other position is a path not
            // priced here.
            let (here, there) = pick(ix);
            // With `key_quals`, the WHERE's quals on a one-column index's
            // key are its index quals, beside the join's equality.
            let key_qual =
                |f: &String| key_quals && here && ix.columns.len() == 1 && *f == ix.field;
            if quals
                .iter()
                .any(|(f, _)| ix.columns.contains(f) && !key_qual(f))
                || there
            {
                return None;
            }
            if !here {
                continue;
            }
            if ix.hash || ix.predicate.is_some() || ix.tuples.is_some() {
                return None;
            }
            // The primary key is listed both as the SQL key and as the
            // storage's own `_id` index: one relation in PostgreSQL.
            if let Some(f) = &found {
                if f.columns == ix.columns {
                    continue;
                }
                return None;
            }
            let c = match &correlations {
                Some(cs) => cs.get(&ix.field).copied().flatten()?,
                None => 0.0,
            };
            ix.correlation = Some(if ix.columns.len() > 1 { c * 0.75 } else { c });
            if let Some(Some((pages, height))) = self.dedup_index_size(table, ix) {
                ix.pages = pages;
                ix.height = height;
            }
            found = Some(ix.clone());
        }
        Some(KeyIndex {
            rel: costsize::Rel {
                pages: pt.pages,
                tuples: pt.tuples,
            },
            index: found?,
            quals,
            ndistinct,
            where_sel: rows / pt.tuples.max(1.0),
            allvisfrac: pt.allvisfrac,
        })
    }

    /// The Seq Scan's and the Limit's estimates of a LIMIT straight over
    /// one relation's sequential scan (RP-319): the scan's estimate, then
    /// `adjust_limit_rows_costs`. Only where the Seq Scan is the path
    /// PostgreSQL keeps under a LIMIT too: no clause an index could serve
    /// (`get_cheapest_fractional_path` may prefer a cheaper-to-start index
    /// scan) and no ORDER BY, DISTINCT or other node between them. A
    /// WHERE whose residual is `exprs`, comparisons of expressions with
    /// constants, filters every path by them (RP-1551).
    pub(crate) fn limit_scan_estimate(
        &self,
        sel: &secantus_pgplan::Select,
        exprs: Option<&[secantus_pgplan::ExprQual]>,
    ) -> Option<(Estimate, Option<ScanIndex>, Estimate)> {
        let exprs = match (&sel.residual, exprs) {
            (None, _) => &[][..],
            (Some(_), Some(exprs)) => exprs,
            (Some(_), None) => return None,
        };
        if sel.sub.is_some()
            || sel.series.is_some()
            || sel.join.is_some()
            || !sel.windows.is_empty()
            || !sel.order.is_empty()
            || !matches!(sel.distinct, secantus_pgplan::Distinct::None)
            || sel.with_ties
        {
            return None;
        }
        // A computed entry that reads no column -- a constant, an
        // InitPlan's output, an operator over them -- is computed per row
        // the scan returns, at its type's width (RP-1751).
        if sel.casts.iter().flatten().any(|c| {
            !matches!(c, secantus_pgplan::ColumnExpr::Const { .. })
                && !matches!(c, secantus_pgplan::ColumnExpr::Row { fields, .. } if fields.is_empty())
        }) {
            return None;
        }
        let (cost, consts, fields) = target_cost(sel)?;
        // `preprocess_limit`: a constant LIMIT of 0 or less is estimated
        // as one row.
        let count = sel.limit.map_or(0, |n| n.max(1));
        // The scan is `get_cheapest_fractional_path`'s for the rows the
        // LIMIT and OFFSET read (RP-382).
        let want = PathWant {
            limit: Some((count + sel.offset.max(0)) as f64),
            order: Vec::new(),
            floor: false,
            any_nulls: false,
        };
        let (estimate, index, _) =
            self.upper_scan_beside(&sel.table, &sel.filter, exprs, &fields, &want)?;
        let (startup, total, rows, width) = estimate;
        let estimate = (startup, total + cost * rows, rows, width + consts);
        Some((estimate, index, limit_estimate(estimate, sel.offset, count)))
    }

    /// A SELECT DISTINCT of constants alone over one user table's scan
    /// (RP-1751). Every DISTINCT pathkey is redundant
    /// (`pathkey_is_redundant`: an equivalence class with a constant), so
    /// `create_distinct_paths` puts a Unique of no columns over every
    /// path, the cheapest kept, and `estimate_num_groups` of expressions
    /// reading no column is one row. A Unique of no columns costs nothing
    /// more than its input (`create_upper_unique_path`), so the
    /// HashAggregate also offered never wins. Prices `tree` (a Unique over
    /// the scan) and leaves it alone where the shape is any other.
    pub(crate) fn price_constant_distinct(
        &self,
        sel: &secantus_pgplan::Select,
        tree: &mut crate::explain::PlanNode,
    ) {
        if sel.columns.is_empty()
            || sel.residual.is_some()
            || sel.sub.is_some()
            || sel.series.is_some()
            || sel.join.is_some()
            || !sel.windows.is_empty()
            || sel.limit.is_some()
            || sel.offset != 0
            || !sel.order.is_empty()
            || !matches!(sel.distinct, secantus_pgplan::Distinct::All)
            || sel.with_ties
        {
            return;
        }
        let Some((width, fields)) = const_target(sel) else {
            return;
        };
        if !fields.is_empty() {
            return;
        }
        let Some((scan, index, _)) =
            self.upper_scan(&sel.table, &sel.filter, &[], &PathWant::default())
        else {
            return;
        };
        let scan = (scan.0, scan.1, scan.2, scan.3 + width);
        crate::explain::scan_path_node(&mut tree.children[0], index, &sel.table);
        tree.children[0].estimate = Some(scan);
        tree.estimate = Some(unique_estimate(scan, 0, 1.0));
    }

    /// One table's scan under a Sort, a Limit or an Aggregate (RP-382):
    /// a table with no index, or none a WHERE reaches, its sequential scan
    /// ([`Self::scan_estimate`]); an indexed one with a WHERE, the path
    /// PostgreSQL keeps for `want` ([`Self::user_upper_path`]), and the
    /// index scans already in an ORDER BY's order, with or without a WHERE
    /// (a whole-index scan gives its order, RP-1066). `None` where that is
    /// not modelled.
    pub(crate) fn upper_scan(
        &self,
        table: &str,
        filter: &Document,
        fields: &[String],
        want: &PathWant,
    ) -> Option<UpperScan> {
        let indexed = self
            .planner_index_relations()
            .iter()
            .any(|ix| ix.table.name == table);
        if !indexed || (filter.is_empty() && want.order.is_empty()) {
            let (estimate, None) = self.scan_estimate(table, filter, fields)? else {
                return None;
            };
            return Some((estimate, None, Vec::new()));
        }
        let path = self.user_upper_path(table, filter, fields, want)?;
        let (estimate, index) = path.chosen?;
        Some((estimate, index, path.ordered))
    }

    /// The Seq Scan's, the Limit's and the Subquery Scan's estimates of a
    /// WHERE over a FROM-subquery that is such a LIMIT of one user table's
    /// stored columns (RP-328). The qual keeps the Subquery Scan
    /// (`trivial_subqueryscan` needs none), priced by `cost_subqueryscan`:
    /// the Limit's costs, plus `cpu_tuple_cost` and the qual's per-tuple
    /// cost for each row the Limit returns.
    ///
    /// The subquery's rows are its relation's `tuples`
    /// (`set_subquery_size_estimates`), and a clause on one of its columns
    /// reads the base column's statistics through it
    /// (`examine_simple_variable`), so a distinct count stored as a
    /// fraction of the table scales to the subquery's rows. A subquery's
    /// column is never `isunique` and has no index to read a range from.
    pub(crate) fn subquery_scan_estimate(
        &self,
        sel: &secantus_pgplan::Select,
    ) -> Option<(Estimate, Estimate, Estimate)> {
        use secantus_pgplan::Statement;
        let sub = sel.sub.as_ref()?;
        let Statement::Select(isel) = sub.plan.as_ref() else {
            return None;
        };
        if sel.filter.is_empty()
            || sel.residual.is_some()
            || sel.series.is_some()
            || sel.join.is_some()
            || !sel.windows.is_empty()
            || !sel.order.is_empty()
            || sel.limit.is_some()
            || sel.offset != 0
            || !matches!(sel.distinct, secantus_pgplan::Distinct::None)
            || sel.with_ties
            || sel.casts.iter().any(Option::is_some)
            || isel.limit.is_none()
            || isel.casts.iter().any(Option::is_some)
        {
            return None;
        }
        // Priced over the sequential scan only.
        let (scan, None, limit) = self.limit_scan_estimate(isel, None)? else {
            return None;
        };
        if !self
            .all_table_defs()
            .ok()?
            .iter()
            .any(|d| d.name == isel.table)
        {
            return None;
        }
        // The subquery's output columns are stored fields of its relation.
        let field_of = |f: &str| {
            isel.columns
                .iter()
                .find(|(out, _)| out == f)
                .map(|(_, field)| field.clone())
        };
        let fields = sel
            .columns
            .iter()
            .map(|(_, f)| field_of(f))
            .collect::<Option<Vec<_>>>()?;
        let filter = rename_fields(&sel.filter, &field_of)?;
        let counted: std::cell::OnceCell<Option<usize>> = std::cell::OnceCell::new();
        let count = || {
            *counted.get_or_init(|| {
                self.storage
                    .count_matching(self.db(), &isel.table, &Document::new(), None)
                    .ok()
            })
        };
        let pt = self.planner_table_lazy(&isel.table, &count)?;
        let tuples = limit.2;
        let (sel_frac, quals) = if let Some(stats) = &pt.analyzed {
            let w = self.analyzed_where(&isel.table, &pt.def, &[], stats, tuples, &filter, &[])?;
            (w.selectivity, w.quals)
        } else {
            let nd = |f: &str| {
                if pt
                    .def
                    .columns
                    .iter()
                    .any(|c| c.field() == f && c.pg_type == "bool")
                {
                    2.0
                } else {
                    tuples.min(200.0)
                }
            };
            (
                secantus_pgplan::hashagg::filter_selectivity(&filter, &nd)?,
                costsize::conjuncts(&filter)?,
            )
        };
        let width = output_width(&pt.def, pt.analyzed.as_ref(), &fields)?;
        let (startup, total) = costsize::subquery_scan_path((limit.0, limit.1), tuples, &quals);
        Some((
            scan,
            limit,
            (
                startup,
                total,
                costsize::clamp_row_est(tuples * sel_frac),
                width,
            ),
        ))
    }

    /// The child's and the node's estimates of an `INSERT`, `UPDATE` or
    /// `DELETE` with no RETURNING (RP-331). `create_modifytable_path` takes
    /// its subpath's startup and total costs and, with no RETURNING list,
    /// zero rows and zero width. The subpath is:
    ///
    /// - for a one-row `VALUES` insert, a `Result` (`cost_resultscan`:
    ///   `cpu_tuple_cost`) whose target list is every column of the table
    ///   (`expand_insert_targetlist` fills an unnamed one with its default
    ///   or NULL), each its type's `get_typavgwidth`;
    /// - for an `UPDATE`, the relation's scan, emitting the new values of
    ///   the assigned columns (each a non-Var, so its type's width) and the
    ///   `ctid` (6 bytes);
    /// - for a `DELETE`, the relation's scan emitting the `ctid` alone.
    ///
    /// Not priced (`None`, zeros): RETURNING, ON CONFLICT, `INSERT ...
    /// SELECT` and multi-row VALUES, a write through a view, a SET that
    /// reads the row (its expression's `cost_qual_eval` is not modelled),
    /// a WHERE that does not lower to a filter, and a WHERE on a table
    /// with an index, where PostgreSQL may choose an index path.
    pub(crate) fn modify_table_estimate(&self, stmt: &Statement) -> Option<(Estimate, Estimate)> {
        const CTID_WIDTH: i64 = 6;
        let defs = self.shared_table_defs().ok()?;
        let def_of = |table: &str| defs.iter().find(|d| d.name == table);
        let scan = |table: &str, filter: &Document, width: i64| -> Option<Estimate> {
            if !filter.is_empty()
                && self
                    .planner_index_relations()
                    .iter()
                    .any(|ix| ix.table.name == table)
            {
                return None;
            }
            let ((startup, total, rows, _), index) = self.scan_estimate(table, filter, &[])?;
            index.is_none().then_some((startup, total, rows, width))
        };
        let child = match stmt {
            Statement::Insert(ins) => {
                if ins.rows.len() != 1
                    || ins.source.is_some()
                    || ins.returning.is_some()
                    || ins.on_conflict.is_some()
                    || !ins.view_checks.is_empty()
                {
                    return None;
                }
                let def = def_of(&ins.table)?;
                let width = def
                    .columns
                    .iter()
                    .map(|c| type_width(&c.pg_type, c.typmod))
                    .sum();
                (0.0, costsize::CPU_TUPLE_COST, 1.0, width)
            }
            Statement::Update(u) => {
                if u.returning.is_some()
                    || u.residual.is_some()
                    || !u.view_checks.is_empty()
                    || !u.set_exprs.is_empty()
                    || !u.set_subscripts.is_empty()
                    || u.set.is_empty()
                {
                    return None;
                }
                let def = def_of(&u.table)?;
                let mut width = CTID_WIDTH;
                for (field, _) in &u.set {
                    let c = def.columns.iter().find(|c| &c.field() == field)?;
                    width += type_width(&c.pg_type, c.typmod);
                }
                scan(&u.table, &u.filter, width)?
            }
            Statement::Delete(d) => {
                if d.returning.is_some() || d.residual.is_some() {
                    return None;
                }
                def_of(&d.table)?;
                scan(&d.table, &d.filter, CTID_WIDTH)?
            }
            _ => return None,
        };
        Some((child, (child.0, child.1, 0.0, 0)))
    }

    /// The estimate of the cheapest scan of `table` through `filter` that
    /// outputs `fields` (stored fields), or `None` where it is not priced.
    /// A user table's scan is the sequential one the storage planner
    /// chose; a catalog's is the cheapest of its paths (RP-334).
    pub(crate) fn scan_estimate(
        &self,
        table: &str,
        filter: &Document,
        fields: &[String],
    ) -> Option<ScanEstimate> {
        self.scan_estimate_reading(table, filter, fields, &[])
    }

    /// [`Self::scan_estimate`] of a statement that also reads `reads`
    /// (the columns a computed select list reads), which an index-only
    /// scan's index must hold too (RP-378).
    pub(crate) fn scan_estimate_reading(
        &self,
        table: &str,
        filter: &Document,
        fields: &[String],
        reads: &[String],
    ) -> Option<ScanEstimate> {
        if self
            .shared_table_defs()
            .ok()?
            .iter()
            .any(|d| d.name == table)
        {
            if let Some(chosen) = self.user_index_path(table, filter, fields, reads) {
                return Some(chosen);
            }
            Some((self.user_seq_scan(table, filter, fields)?, None))
        } else {
            self.catalog_scan(table, filter, fields)
        }
    }

    /// Under ANALYZE, the `Heap Fetches` of an index-only scan of catalog
    /// `table` through its index `index` for `filter`, which returned
    /// `rows` rows (RP-360): the index walked for the equalities on its
    /// leading columns, each tuple on a block the visibility map leaves
    /// uncovered fetched ([`catalog_btree::index_only_heap_fetches`]).
    /// `None` where the scan's key is not those equalities.
    pub(crate) fn catalog_heap_fetches(
        &self,
        table: &str,
        index: &str,
        filter: &Document,
        rows: usize,
    ) -> Option<usize> {
        let name = table.strip_prefix("pg_catalog.").unwrap_or(table);
        let oid = catalog_meta::system_class_lines().find_map(|line| {
            let c: Vec<&str> = line.split('\t').collect();
            (c.get(1) == Some(&name) && c.get(2) == Some(&"pg_catalog") && c.get(3) == Some(&"r"))
                .then(|| c.first()?.parse::<i64>().ok())
                .flatten()
        })?;
        let def = Self::virtual_table(name)?;
        let ix = catalog_indexes(oid, &def)?
            .into_iter()
            .find(|ix| ix.name == index)?;
        let mut key = Vec::new();
        for column in &ix.columns {
            let Some(value) = filter.get(column) else {
                break;
            };
            let value = match value {
                Bson::Document(d) if d.len() == 1 => d.get("$eq")?,
                Bson::Document(_) => return None,
                v => v,
            };
            key.push(match value {
                Bson::Int32(v) => catcache::K::O(i64::from(*v)),
                Bson::Int64(v) => catcache::K::O(*v),
                Bson::String(v) => catcache::K::N(v.clone()),
                _ => return None,
            });
        }
        if key.is_empty() {
            return None;
        }
        catalog_btree::index_only_heap_fetches(
            std::sync::Arc::as_ptr(&self.storage) as usize,
            self.stats().db,
            ix.oid,
            &key,
            rows,
        )
    }

    /// The estimate of a plain index scan of user table `table` through the
    /// index whose key columns are `key` (stored fields), when that is the
    /// path `set_cheapest` keeps over an analysed table (RP-317):
    /// `cost_index` over `btcostestimate`, the index sized as the planner's
    /// cost model sizes it and read in its leading column's correlation.
    /// `None` -- the node prints zeros -- where another path is cheaper or
    /// the scan is one the model does not price: a table never analysed, a
    /// clause on a later key column, an index
    /// holding every column read (an index-only scan), an `OR`, or more
    /// than one index a clause serves (`choose_bitmap_and`).
    pub(crate) fn index_scan_estimate(
        &self,
        table: &str,
        filter: &Document,
        fields: &[String],
        key: &[String],
    ) -> Option<Estimate> {
        let planned = self.planner_filter(table, filter);
        let filter: &Document = &planned;
        if filter.is_empty()
            || !self
                .shared_table_defs()
                .ok()?
                .iter()
                .any(|d| d.name == table)
        {
            return None;
        }
        let counted: std::cell::OnceCell<Option<usize>> = std::cell::OnceCell::new();
        let count = || {
            *counted.get_or_init(|| {
                self.storage
                    .count_matching(self.db(), table, &Document::new(), None)
                    .ok()
            })
        };
        let pt = self.planner_table_lazy(table, &count)?;
        let stats = pt.analyzed.as_ref()?;
        // A partial index the WHERE implies is a path not weighed here
        // (RP-1412).
        if !self.implied_partials(table, filter, &pt)?.is_empty() {
            return None;
        }
        let mut indexes = self.cost_indexes(table, &pt.def, count()? as u64);
        let w = self.analyzed_where(
            table, &pt.def, &pt.unique, stats, pt.tuples, filter, &indexes,
        )?;
        if !w.bitmap_ors.is_empty() {
            return None;
        }
        let mut named = Vec::new();
        filter_fields(filter, &mut named)?;
        let correlations = self.stats_correlations(&pt.def, stats);
        let mut serving = Vec::new();
        for ix in &mut indexes {
            if !named.iter().any(|f| ix.columns.contains(f)) {
                continue;
            }
            let lead = ix.columns.first()?.clone();
            if !named.contains(&lead) || named.iter().any(|f| ix.columns[1..].contains(f)) {
                return None;
            }
            // A range on the leading column is priced too (RP-371): its
            // selectivity reads the column's current ends from the index
            // (`get_actual_variable_range`, in `analyzed_where`).
            let covering = fields
                .iter()
                .chain(named.iter())
                .all(|f| index_returns(&ix.columns, f));
            if covering {
                return None;
            }
            let c = correlations.get(&lead).copied().flatten()?;
            ix.correlation = Some(if ix.columns.len() > 1 { c * 0.75 } else { c });
            if let Some(Some((pages, height))) = self.dedup_index_size(table, ix) {
                ix.pages = pages;
                ix.height = height;
            }
            // The primary key is listed both as the SQL key and as the
            // storage's own `_id` index: one relation in PostgreSQL.
            if !serving
                .iter()
                .any(|s: &costsize::Index| s.columns == ix.columns)
            {
                serving.push(ix.clone());
            }
        }
        if serving.len() != 1 || serving[0].columns != key {
            return None;
        }
        let rows = costsize::clamp_row_est(pt.tuples * w.selectivity);
        let rel = costsize::Rel {
            pages: pt.pages,
            tuples: pt.tuples,
        };
        let colsel =
            |f: &str| costsize::ColSel::Given(w.index_selectivity.get(f).copied().unwrap_or(1.0));
        // `set_cheapest` over every path, `disable_cost` added to a kind an
        // `enable_*` setting turns off.
        const DISABLE_COST: f64 = 1.0e10;
        let off = |name: &str| self.setting_is(name, "off");
        let mut best: Option<(costsize::ScanKind, (f64, f64))> = None;
        for (kind, (mut startup, mut total)) in
            costsize::scan_paths(&rel, &serving, &w.quals, &colsel, rows)
        {
            let disabled = match kind {
                costsize::ScanKind::Seq => off("enable_seqscan"),
                costsize::ScanKind::Bitmap(_) => off("enable_bitmapscan"),
                costsize::ScanKind::Index(_) => off("enable_indexscan"),
            };
            if disabled {
                startup += DISABLE_COST;
                total += DISABLE_COST;
            }
            if best.is_none_or(|(_, (bs, bt))| total < bt || (total == bt && startup < bs)) {
                best = Some((kind, (startup, total)));
            }
        }
        let (costsize::ScanKind::Index(_), (startup, total)) = best? else {
            return None;
        };
        let width = output_width(&pt.def, Some(stats), fields)?;
        Some((startup, total, rows, width))
    }

    /// The path `set_cheapest` keeps for one user table's scan, when it is
    /// an index path (RP-339, RP-378): each index a clause reaches opens a
    /// plain Index Scan (`cost_index` over `btcostestimate`, its quals on
    /// later key columns index quals too), an Index Only Scan instead where
    /// the index holds every column the statement reads (`check_index_only`;
    /// `reads` adds the columns a computed select list reads), and one
    /// Bitmap Heap Scan over `choose_bitmap_and`'s pick of every bitmap
    /// path: each index's Bitmap Index Scan and each `OR` whose arms an
    /// index serves (`generate_bitmap_or_paths`, a BitmapOr)
    /// (`create_index_paths`). `None` -- the caller prices the sequential
    /// scan -- where the sequential scan wins, or where the choice is one
    /// this model does not print or price: a chosen BitmapAnd, a BitmapOr
    /// arm that is not one index's scan of the whole arm, a partial index
    /// beside other bitmap paths, or an index the clauses reach only
    /// past its leading column with no index that leads with them
    /// (PostgreSQL prices a full-index path for it, not modelled).
    /// [`Self::user_index_path`] for a user table, the sequential scan
    /// priced where it wins (`Some((_, None))`), `None` for a catalog or a
    /// choice not modelled (RP-926).
    pub(crate) fn user_scan_path_reading(
        &self,
        table: &str,
        filter: &Document,
        fields: &[String],
        reads: &[String],
    ) -> Option<ScanEstimate> {
        if !self
            .shared_table_defs()
            .ok()?
            .iter()
            .any(|d| d.name == table)
        {
            return None;
        }
        match self
            .user_paths(table, filter, &[], &[], fields, reads, &PathWant::default())?
            .chosen
        {
            Some(chosen) => Some(chosen),
            None => Some((self.user_seq_scan(table, filter, fields)?, None)),
        }
    }

    /// The scan the executor reads `filter` over user table `table` with,
    /// as EXPLAIN prints it (RP-1120; a table never analysed too, RP-1553):
    /// `Some(None)` for the sequential scan, `Some(Some(index))` for an
    /// index or bitmap path, `None` where the choice is not modelled (the caller falls back to the unanalysed estimate,
    /// [`Self::priced_scan`]). The select list is not known where the rows
    /// are read, so the scan is priced as reading every column: an index
    /// path that would be index-only for a narrower list is priced as the
    /// plain index scan it otherwise is.
    pub(crate) fn executor_scan_path(
        &self,
        table: &str,
        filter: &Document,
    ) -> Option<Option<ScanIndex>> {
        let defs = self.shared_table_defs().ok()?;
        let def = defs.iter().find(|d| d.name == table)?;
        let fields: Vec<String> = def.columns.iter().map(|c| c.field()).collect();
        Some(
            self.user_paths(table, filter, &[], &[], &fields, &[], &PathWant::default())?
                .chosen
                .and_then(|(_, index)| index),
        )
    }

    fn user_index_path(
        &self,
        table: &str,
        filter: &Document,
        fields: &[String],
        reads: &[String],
    ) -> Option<ScanEstimate> {
        self.user_paths(table, filter, &[], &[], fields, reads, &PathWant::default())?
            .chosen
    }

    /// The scan of a user table, indexed and filtered, under a Sort, a
    /// Limit or an Aggregate (RP-382): `want` says which. `None` where
    /// the choice is not modelled (as [`Self::user_index_path`] lists, or
    /// an order an index gives only past an equality on its earlier
    /// columns, or only in part -- an Incremental Sort).
    pub(crate) fn user_upper_path(
        &self,
        table: &str,
        filter: &Document,
        fields: &[String],
        want: &PathWant,
    ) -> Option<UserPath> {
        if !self
            .shared_table_defs()
            .ok()?
            .iter()
            .any(|d| d.name == table)
        {
            return None;
        }
        let mut path = self.user_paths(table, filter, &[], &[], fields, &[], want)?;
        if path.chosen.is_none() {
            path.chosen = Some((self.user_seq_scan(table, filter, fields)?, None));
        }
        Some(path)
    }

    /// The paths of one user table's scan through `filter` and its
    /// comparisons with the outputs of `inits` (RP-440), as
    /// [`Self::user_index_path`] describes them. A table never analysed
    /// is priced from PostgreSQL's defaults and an index correlation of 0,
    /// as the planner weighs its index paths too (RP-1553). The expression
    /// comparisons `exprs` are no index's quals, so every path filters the
    /// rows it fetches by them (RP-1301): the caller has declined a table
    /// with an index that could match one.
    #[allow(clippy::too_many_arguments)]
    fn user_paths(
        &self,
        table: &str,
        filter: &Document,
        inits: &[secantus_pgplan::InitPlan],
        exprs: &[secantus_pgplan::ExprQual],
        fields: &[String],
        reads: &[String],
        want: &PathWant,
    ) -> Option<UserPath> {
        let planned = self.planner_filter(table, filter);
        let filter: &Document = &planned;
        // With no WHERE only an ORDER BY makes an index worth a path
        // (`build_index_paths`' useful pathkeys, RP-1066).
        if filter.is_empty() && inits.is_empty() && want.order.is_empty() {
            return None;
        }
        let counted: std::cell::OnceCell<Option<usize>> = std::cell::OnceCell::new();
        let count = || {
            *counted.get_or_init(|| {
                self.storage
                    .count_matching(self.db(), table, &Document::new(), None)
                    .ok()
            })
        };
        let pt = self.planner_table_lazy(table, &count)?;
        let never = HashMap::new();
        let stats = pt.analyzed.as_ref().unwrap_or(&never);
        let mut indexes = self.cost_indexes(table, &pt.def, count()? as u64);
        let w = self.analyzed_where_with(
            table, &pt.def, &pt.unique, stats, pt.tuples, filter, inits, &indexes,
        )?;
        // The columns a qual an index could take names. A coerced
        // column's clause is never one, but the scan reads its column.
        let mut named = Vec::new();
        filter_fields(filter, &mut named)?;
        let mut coerced = Vec::new();
        for ip in inits {
            let on_index = ip.coercion != secantus_pgplan::Coercion::Column
                && ip.op != secantus_pgplan::colstats::Op::Ne;
            if on_index && !named.contains(&ip.field) {
                named.push(ip.field.clone());
            } else if !on_index {
                coerced.push(ip.field.clone());
            }
        }
        // Each index's name, by its key fields.
        let relations = self.planner_index_relations();
        let name_of = |columns: &[String]| -> Option<String> {
            relations
                .iter()
                .filter(|r| r.table.name == table)
                .find(|r| r.key_fields().as_deref() == Some(columns))
                .map(|r| r.name.clone())
        };
        let index_sel = |f: &str| w.index_selectivity.get(f).copied();
        let correlations = self.stats_correlations(&pt.def, stats);
        let correlation_of = |f: &str| -> Option<Option<f64>> {
            // No `pg_statistic` row (an index expression ANALYZE has not
            // measured): `btcostestimate` takes no correlation, 0.
            if pt.analyzed.is_none() || !stats.contains_key(f) {
                return Some(Some(0.0));
            }
            correlations.get(f).copied()
        };
        let leads: Vec<String> = indexes.iter().map(|ix| ix.field.clone()).collect();
        // The columns the scan reads: its output, its WHERE, and what a
        // computed select list or a removed join's ON reads.
        let removed = single_removed_reads(table, &pt.def);
        let read: Vec<&String> = fields
            .iter()
            .chain(named.iter())
            .chain(reads)
            .chain(coerced.iter())
            .chain(removed.iter())
            .chain(exprs.iter().flat_map(|q| &q.fields))
            .collect();
        let mut serving: Vec<(String, costsize::Index)> = Vec::new();
        let mut index_only: Vec<bool> = Vec::new();
        // The indexes whose order is the ORDER BY's (`pathkeys_useful`):
        // each scanned whole or through its quals, for that order.
        let mut presorted: Vec<(costsize::Index, ScanIndex)> = Vec::new();
        // A column a WHERE equality to a constant of its operator family
        // fixes: its pathkey holds the constant, so an index's order is
        // the ORDER BY's past it (`build_index_pathkeys` dropping a
        // redundant pathkey, RP-1797).
        let fixed = |c: &String| {
            matches!(
                key_constant(filter, c),
                Some(Some(v)) if pt
                    .def
                    .columns
                    .iter()
                    .find(|x| x.field() == *c)
                    .is_some_and(|x| constant_in_class(&x.pg_type, &v))
            )
        };
        let shapes = self.btree_shapes(table);
        for ix in &mut indexes {
            if let Some(first) = want.order.first() {
                let at = ix.columns.iter().position(|c| c == first);
                let after_fixed = at.is_some_and(|at| ix.columns[..at].iter().all(fixed));
                match at {
                    // Its leading column, or the first past those the WHERE
                    // fixes, then the rest of the keys in turn, each kept
                    // one way (the scan reads it forwards or backwards);
                    // leading with the first key alone would be an
                    // Incremental Sort, not modelled.
                    Some(at) if after_fixed => {
                        if ix.hash || ix.predicate.is_some() || ix.tuples.is_some() {
                            return None;
                        }
                        let rest = &ix.columns[at..];
                        if want.order.len() > rest.len()
                            || want.order.iter().zip(rest).any(|(o, c)| o != c)
                        {
                            return None;
                        }
                        let shape = shapes
                            .iter()
                            .find(|s| s.key_fields() == ix.columns.as_slice());
                        let one_way = shape.is_some_and(|s| {
                            let d = s.descending(at);
                            (at..at + want.order.len()).all(|i| {
                                s.descending(i) == d && (want.any_nulls || s.nulls_first(i) == d)
                            })
                        });
                        if !one_way {
                            return None;
                        }
                        let mut ordered = ix.clone();
                        ordered.later = ordered.columns[1..]
                            .iter()
                            .filter(|f| named.contains(f))
                            .map(|f| (f.clone(), index_sel(f).unwrap_or(1.0)))
                            .collect();
                        let only = self.index_only_scans()
                            && read.iter().all(|f| index_returns(&ordered.columns, f));
                        if only {
                            ordered.visible = pt.allvisfrac;
                        }
                        let lead = ordered.columns.first()?.clone();
                        let c = match correlation_of(&lead)? {
                            None if want.floor => 1.0,
                            c => c?,
                        };
                        ordered.correlation = Some(if ordered.columns.len() > 1 && !want.floor {
                            c * 0.75
                        } else {
                            c
                        });
                        if let Some(Some((pages, height))) = self.dedup_index_size(table, &ordered)
                        {
                            ordered.pages = pages;
                            ordered.height = height;
                        }
                        // The primary key is listed both as the SQL key and
                        // as the storage's own `_id` index: one relation.
                        if !presorted.iter().any(|(p, _)| p.columns == ordered.columns) {
                            let path = ScanIndex {
                                name: name_of(&ordered.columns)?,
                                only,
                                bitmap: None,
                                or_arms: Vec::new(),
                                predicate: Vec::new(),
                                implied: Vec::new(),
                            };
                            presorted.push((ordered, path));
                        }
                    }
                    // Past earlier columns a clause other than an
                    // equality to a constant names: not modelled.
                    Some(at) if ix.columns[..at].iter().all(|c| named.contains(c)) => {
                        return None;
                    }
                    _ => {}
                }
            }
            if !named.iter().any(|f| ix.columns.contains(f)) {
                continue;
            }
            if ix.predicate.is_some() || ix.tuples.is_some() {
                return None;
            }
            let lead = ix.columns.first()?.clone();
            if !named.contains(&lead) {
                // Named only past its leading column: PostgreSQL's path
                // through it reads the whole index (no bound qual in
                // `btcostestimate`: its leading column's selectivity is 1)
                // for the rows an index that leads with those columns finds
                // directly, so it never wins over that one. With no such
                // index it is priced as that whole scan, its later
                // columns' quals its index quals, as a partial index's
                // unbounded path is (RP-1797).
                let later: Vec<&String> = named
                    .iter()
                    .filter(|f| ix.columns[1..].contains(f))
                    .collect();
                if later.iter().all(|f| leads.contains(f)) {
                    continue;
                }
            }
            // The quals on its later key columns are index quals too.
            ix.later = ix.columns[1..]
                .iter()
                .filter(|f| named.contains(f))
                .map(|f| (f.clone(), index_sel(f).unwrap_or(1.0)))
                .collect();
            // An index holding every column read is scanned index-only,
            // skipping the heap pages the visibility map marks.
            // `check_index_only`, which `enable_indexonlyscan = off` stops:
            // the path is then a plain index scan.
            let only =
                self.index_only_scans() && read.iter().all(|f| index_returns(&ix.columns, f));
            if only {
                ix.visible = pt.allvisfrac;
            }
            // A correlation measured in an order not the column's is
            // unknown: the scan is priced only where it does not matter
            // (`costsize::Index::correlation`, RP-1070).
            let c = correlation_of(&lead)?;
            ix.correlation = c.map(|c| if ix.columns.len() > 1 { c * 0.75 } else { c });
            if let Some(Some((pages, height))) = self.dedup_index_size(table, ix) {
                ix.pages = pages;
                ix.height = height;
            }
            // The primary key is listed both as the SQL key and as the
            // storage's own `_id` index: one relation in PostgreSQL.
            if !serving.iter().any(|(_, s)| s.columns == ix.columns) {
                serving.push((name_of(&ix.columns)?, ix.clone()));
                index_only.push(only);
            }
        }
        let mut selectivity = w.selectivity;
        let mut quals = with_in_lengths(w.quals.clone());
        if !exprs.is_empty() {
            let lowered = |d: &Document| Some(self.where_selectivity(table, &pt, d, &count)?.0);
            selectivity *= expr_selectivity(exprs, pt.tuples, &lowered)?;
            quals.extend(exprs.iter().flat_map(|q| q.cost_quals(&explain_pattern)));
        }
        let rows = costsize::clamp_row_est(pt.tuples * selectivity);
        let rel = costsize::Rel {
            pages: pt.pages,
            tuples: pt.tuples,
        };
        let colsel = |f: &str| costsize::ColSel::Given(index_sel(f).unwrap_or(1.0));
        // Each partial B-tree the WHERE implies (RP-1412): a path with no
        // index qual at all where its key is not bounded, reading the
        // predicate's share of the rows; the clauses the predicate implies
        // are not its quals (`indrestrictinfo`). Its plain index path and
        // its bitmap path, and its scan in an ORDER BY's order where its
        // keys are that order. One beside the other indexes' bitmap paths
        // (`choose_bitmap_and`), or beside an InitPlan's comparison, is not
        // modelled.
        let partials = self.implied_partials(table, filter, &pt)?;
        #[allow(clippy::type_complexity)]
        let mut partial_paths: Vec<(
            ScanIndex,
            Option<(f64, f64)>,
            Option<(costsize::BitmapPath, Estimate)>,
        )> = Vec::new();
        let mut partial_ordered: Vec<((f64, f64), ScanIndex)> = Vec::new();
        if !partials.is_empty() && !inits.is_empty() {
            return None;
        }
        for p in &partials {
            let quals_p: Vec<(String, costsize::Qual)> = quals
                .iter()
                .filter(|(f, q)| !p.drops(f, q))
                .cloned()
                .collect();
            let mut ix = p.index.clone();
            ix.later = ix.columns[1..]
                .iter()
                .filter(|f| named.contains(f) && !p.fields.contains(f))
                .map(|f| (f.clone(), index_sel(f).unwrap_or(1.0)))
                .collect();
            let only = self.index_only_scans()
                && fields
                    .iter()
                    .chain(reads)
                    .chain(coerced.iter())
                    .chain(removed.iter())
                    .chain(exprs.iter().flat_map(|q| &q.fields))
                    .chain(named.iter().filter(|f| !p.fields.contains(f)))
                    .all(|f| index_returns(&ix.columns, f));
            if only {
                ix.visible = pt.allvisfrac;
            }
            let lead = ix.field.clone();
            ix.correlation =
                correlation_of(&lead)?.map(|c| if ix.columns.len() > 1 { c * 0.75 } else { c });
            let cs = if p.fields.contains(&lead) {
                costsize::ColSel::Given(1.0)
            } else {
                colsel(&lead)
            };
            let paths =
                costsize::scan_paths(&rel, std::slice::from_ref(&ix), &quals_p, &|_| cs, rows);
            let of = |kind: fn(&costsize::ScanKind) -> bool| {
                paths.iter().find(|(k, _)| kind(k)).map(|(_, c)| *c)
            };
            let index = of(|k| matches!(k, costsize::ScanKind::Index(_)));
            if index.is_none() && ix.correlation.is_none() {
                return None;
            }
            // Its bitmap heap scan checks every clause of the WHERE on each
            // row (`cost_bitmap_heap_scan` charges `baserestrictcost`), the
            // predicate's rechecked: none of them is its index's qual.
            let quals_b: Vec<(String, costsize::Qual)> = quals
                .iter()
                .map(|(f, q)| {
                    let f = if p.drops(f, q) {
                        String::new()
                    } else {
                        f.clone()
                    };
                    (f, q.clone())
                })
                .collect();
            let plain_ix = costsize::Index {
                visible: 0.0,
                ..ix.clone()
            };
            // Its clauses for `choose_bitmap_and`: its index quals, and
            // the WHERE's clauses its predicate implies (`indpred`).
            let clauses: Vec<usize> = quals_b
                .iter()
                .enumerate()
                .filter(|(i, (f, q))| {
                    plain_ix.index_qual(f, q) || p.drops(&quals[*i].0, &quals[*i].1)
                })
                .map(|(i, _)| i)
                .collect();
            let bitmap = costsize::bitmap_index_path(&rel, &plain_ix, &quals_b, cs, rows, clauses)
                .and_then(|path| {
                    let (itotal, isel) =
                        costsize::bitmap_index_scan(&rel, &plain_ix, &quals_b, cs)?;
                    Some((
                        path,
                        (0.0, itotal, costsize::clamp_row_est(isel * pt.tuples), 0),
                    ))
                });
            let path = ScanIndex {
                name: p.name.clone(),
                only,
                bitmap: None,
                or_arms: Vec::new(),
                predicate: p.predicate.clone(),
                implied: p.implied.clone(),
            };
            if let Some(first) = want.order.first() {
                match ix.columns.iter().position(|c| c == first) {
                    Some(0) => {
                        if want.order.len() > ix.columns.len()
                            || want.order.iter().zip(&ix.columns).any(|(o, c)| o != c)
                        {
                            return None;
                        }
                        let mut ordered = ix.clone();
                        let c = match correlation_of(&lead)? {
                            None if want.floor => 1.0,
                            c => c?,
                        };
                        ordered.correlation = Some(if ordered.columns.len() > 1 && !want.floor {
                            c * 0.75
                        } else {
                            c
                        });
                        let cost = costsize::ordered_index_scan_with(&rel, &ordered, &quals_p, cs);
                        partial_ordered.push((cost, path.clone()));
                    }
                    Some(at) if ix.columns[..at].iter().all(|c| named.contains(c)) => {
                        return None;
                    }
                    _ => {}
                }
            }
            partial_paths.push((path, index, bitmap));
        }
        // An index-only scan reads `visible` of the heap's pages less; a
        // bitmap scan never is one.
        let plain = |ix: &costsize::Index| costsize::Index {
            visible: 0.0,
            ..ix.clone()
        };
        let scan_cost = |ix: &costsize::Index| {
            costsize::scan_paths(&rel, std::slice::from_ref(ix), &quals, &colsel, rows)
                .into_iter()
                .find_map(|(k, c)| matches!(k, costsize::ScanKind::Index(_)).then_some(c))
        };
        // Each index's bitmap path over its index quals (the clauses they
        // are, by position, for `choose_bitmap_and`).
        let clauses_of = |ix: &costsize::Index| -> Vec<usize> {
            quals
                .iter()
                .enumerate()
                .filter(|(_, (f, q))| ix.index_qual(f, q))
                .map(|(i, _)| i)
                .collect()
        };
        let bitmap_path = |ix: &costsize::Index| {
            costsize::bitmap_index_path(
                &rel,
                &plain(ix),
                &quals,
                colsel(&ix.field),
                rows,
                clauses_of(ix),
            )
        };
        let singles: Vec<Option<costsize::BitmapPath>> =
            serving.iter().map(|(_, ix)| bitmap_path(ix)).collect();
        let mut bitmaps: Vec<costsize::BitmapPath> = singles.iter().flatten().cloned().collect();
        bitmaps.extend(
            partial_paths
                .iter()
                .filter_map(|(_, _, b)| b.as_ref().map(|(path, _)| path.clone())),
        );
        // Each index's scan of one `OR` arm: its quals on the index's key
        // columns, the leading column's selectivity, and the later
        // columns' (`build_paths_for_OR` over the arm's clauses).
        let arm_scan = |ix: &costsize::Index, arm: &[crate::IndexQuals]| -> Option<ArmScan> {
            let lead = arm.iter().find(|s| s.field == ix.field)?;
            let mut quals = lead.quals.clone();
            let mut clauses = lead.clauses.clone();
            let mut later = Vec::new();
            for s in arm {
                if s.field != ix.field && ix.columns[1..].contains(&s.field) {
                    quals.extend(s.quals.iter().cloned());
                    clauses.extend(s.clauses.iter().copied());
                    later.push((s.field.clone(), s.selectivity));
                }
            }
            clauses.sort_unstable();
            clauses.dedup();
            let ix = costsize::Index { later, ..plain(ix) };
            Some((ix, quals, lead.selectivity, clauses))
        };
        // Each BitmapOr, and per arm the index whose scan it is (`None`
        // where the arm's pick is not one index's scan).
        let mut ors: Vec<(costsize::BitmapPath, Vec<Option<usize>>)> = Vec::new();
        for (_, arms) in &w.bitmap_ors {
            let mut chosen = Vec::with_capacity(arms.len());
            let mut arm_index = Vec::with_capacity(arms.len());
            for arm in arms {
                let mut paths = Vec::new();
                let mut owners = Vec::new();
                for (i, (_, ix)) in serving.iter().enumerate() {
                    let Some((aix, aquals, asel, clauses)) = arm_scan(ix, arm) else {
                        continue;
                    };
                    paths.push(costsize::bitmap_index_path(
                        &rel,
                        &aix,
                        &aquals,
                        costsize::ColSel::Given(asel),
                        rows,
                        clauses,
                    )?);
                    owners.push(i);
                }
                let pick = costsize::choose_bitmap_and(&rel, &paths, &quals)?;
                arm_index.push(
                    pick.index
                        .then(|| paths.iter().position(|p| *p == pick).map(|j| owners[j]))
                        .flatten(),
                );
                chosen.push(pick);
            }
            let pos = ors.len();
            let or = costsize::bitmap_or_path(&chosen, w.bitmap_ors[pos].0);
            bitmaps.push(or.clone());
            ors.push((or, arm_index));
        }
        let bitmap = if bitmaps.is_empty() {
            None
        } else {
            Some(costsize::choose_bitmap_and(&rel, &bitmaps, &quals)?)
        };
        // `set_cheapest` over every path, `disable_cost` added to a kind an
        // `enable_*` setting turns off.
        const DISABLE_COST: f64 = 1.0e10;
        let off = |name: &str| self.setting_is(name, "off");
        let disable = |(s, t): (f64, f64), on: bool| {
            if on {
                (s, t)
            } else {
                (s + DISABLE_COST, t + DISABLE_COST)
            }
        };
        enum Pick {
            Seq,
            Bitmap,
            Index(usize),
            Partial(usize),
        }
        let mut best = (
            Pick::Seq,
            disable(
                costsize::seq_scan_path(&rel, &quals),
                !off("enable_seqscan"),
            ),
        );
        // Under a LIMIT, `get_cheapest_fractional_path`: the fraction of
        // the rows it reads, each path's startup plus that share of the
        // rest (`compare_fractional_path_costs`); a fraction outside
        // (0, 1) is the cheapest total.
        let fraction = want
            .limit
            .map(|n| n / rows)
            .filter(|f| *f > 0.0 && *f < 1.0);
        let mut consider = |pick: Pick, (s, t): (f64, f64)| {
            let (bs, bt) = best.1;
            let better = match fraction {
                Some(f) => {
                    let (c, bc) = (s + f * (t - s), bs + f * (bt - bs));
                    c < bc || (c == bc && (t < bt || (t == bt && s < bs)))
                }
                // A path in a wanted order is kept beside one `add_path`
                // finds fuzzily cheaper, and `set_cheapest` compares them
                // exactly.
                None if matches!(pick, Pick::Index(i)
                    if presorted.iter().any(|(p, _)| p.columns == serving[i].1.columns))
                    || matches!(pick, Pick::Partial(j)
                    if partial_ordered.iter().any(|(_, p)| *p == partial_paths[j].0)) =>
                {
                    t < bt || (t == bt && s < bs)
                }
                None => costsize::fuzzily_cheaper((s, t), (bs, bt)),
            };
            if better {
                best = (pick, (s, t));
            }
        };
        // `create_index_paths` adds each plain index path, then the one
        // bitmap heap path.
        for (i, (_, ix)) in serving.iter().enumerate() {
            match scan_cost(ix) {
                Some(c) => consider(Pick::Index(i), disable(c, !off("enable_indexscan"))),
                // A path whose cost turns on a correlation not modelled
                // is a choice this model cannot make (RP-1070).
                None if ix.correlation.is_none()
                    && scan_cost(&costsize::Index {
                        correlation: Some(0.0),
                        ..ix.clone()
                    })
                    .is_some() =>
                {
                    return None
                }
                None => {}
            }
        }
        for (j, (_, index, _)) in partial_paths.iter().enumerate() {
            if let Some(c) = index {
                consider(Pick::Partial(j), disable(*c, !off("enable_indexscan")));
            }
        }
        if let Some(b) = &bitmap {
            consider(
                Pick::Bitmap,
                disable(
                    costsize::bitmap_heap(&rel, b, &quals),
                    !off("enable_bitmapscan"),
                ),
            );
        }
        let (pick, (startup, total)) = best;
        let ordered: Vec<((f64, f64), ScanIndex)> = presorted
            .into_iter()
            .map(|(ix, path)| {
                let cost = costsize::ordered_index_scan_with(&rel, &ix, &quals, colsel(&ix.field));
                (disable(cost, !off("enable_indexscan")), path)
            })
            .chain(
                partial_ordered
                    .into_iter()
                    .map(|(cost, path)| (disable(cost, !off("enable_indexscan")), path)),
            )
            .collect();
        let index = match pick {
            Pick::Seq => {
                return Some(UserPath {
                    chosen: None,
                    ordered,
                })
            }
            Pick::Partial(j) => partial_paths.get(j)?.0.clone(),
            Pick::Index(i) => ScanIndex {
                name: serving.get(i)?.0.clone(),
                only: index_only[i],
                bitmap: None,
                or_arms: Vec::new(),
                predicate: Vec::new(),
                implied: Vec::new(),
            },
            Pick::Bitmap => {
                let b = bitmap?;
                let partial = partial_paths
                    .iter()
                    .find(|(_, _, p)| p.as_ref().is_some_and(|(p, _)| *p == b));
                if let Some((path, _, Some((_, estimate)))) = partial {
                    ScanIndex {
                        only: false,
                        bitmap: Some(*estimate),
                        ..path.clone()
                    }
                } else if let Some(i) = singles.iter().position(|p| p.as_ref() == Some(&b)) {
                    let (name, ix) = serving.get(i)?;
                    let (itotal, isel) =
                        costsize::bitmap_index_scan(&rel, &plain(ix), &quals, colsel(&ix.field))?;
                    ScanIndex {
                        name: name.clone(),
                        only: false,
                        bitmap: Some((0.0, itotal, costsize::clamp_row_est(isel * pt.tuples), 0)),
                        or_arms: Vec::new(),
                        predicate: Vec::new(),
                        implied: Vec::new(),
                    }
                } else {
                    // A BitmapOr of one index scan per arm; anything else
                    // (a BitmapAnd) is not printed here.
                    let (k, (or, owners)) = ors.iter().enumerate().find(|(_, (or, _))| *or == b)?;
                    let mut arms = Vec::with_capacity(owners.len());
                    for (owner, arm) in owners.iter().zip(&w.bitmap_ors.get(k)?.1) {
                        let (name, ix) = serving.get((*owner)?)?;
                        let (aix, aquals, asel, _) = arm_scan(ix, arm)?;
                        let (itotal, isel) = costsize::bitmap_index_scan(
                            &rel,
                            &aix,
                            &aquals,
                            costsize::ColSel::Given(asel),
                        )?;
                        arms.push((
                            name.clone(),
                            (0.0, itotal, costsize::clamp_row_est(isel * pt.tuples), 0),
                        ));
                    }
                    ScanIndex {
                        name: String::new(),
                        only: false,
                        bitmap: Some((
                            or.cost,
                            or.cost,
                            costsize::clamp_row_est(or.selectivity * pt.tuples),
                            0,
                        )),
                        or_arms: arms,
                        predicate: Vec::new(),
                        implied: Vec::new(),
                    }
                }
            }
        };
        let width = output_width(&pt.def, pt.analyzed.as_ref(), fields)?;
        Some(UserPath {
            chosen: Some(((startup, total, rows, width), Some(index))),
            ordered,
        })
    }

    /// The width of a dummy relation's `Result` (RP-420). A join made
    /// dummy keeps its target as `set_rel_width` sized it: each joined
    /// table's columns the join carries. One table is excluded before its
    /// width is set, so 0. `None` where the target is not modelled (a
    /// LATERAL item, a computed select list, a leaf that is not a plain
    /// table's select).
    pub(crate) fn dummy_width(&self, stmt: &Statement) -> Option<i64> {
        use secantus_pgplan::joins::JoinNode;
        let width = |table: &str, fields: &[String]| -> Option<i64> {
            Some(self.scan_estimate(table, &Document::new(), fields)?.0 .3)
        };
        let join_width = |j: &secantus_pgplan::joins::JoinRows| -> Option<i64> {
            fn leaves<'a>(n: &'a JoinNode, out: &mut Vec<&'a JoinNode>) -> Option<()> {
                match n {
                    JoinNode::Leaf { .. } => out.push(n),
                    JoinNode::Join { left, right, .. } => {
                        leaves(left, out)?;
                        leaves(right, out)?;
                    }
                    _ => return None,
                }
                Some(())
            }
            let mut found = Vec::new();
            leaves(&j.tree, &mut found)?;
            let mut total = 0;
            for leaf in found {
                let JoinNode::Leaf { plan, def, columns } = leaf else {
                    return None;
                };
                let Statement::Select(scan) = plan.as_ref() else {
                    return None;
                };
                let table = self.lookup(&scan.table)?;
                let above: Vec<String> = columns
                    .iter()
                    .filter(|(key, _)| j.project.is_none() || j.needed.contains(key))
                    .map(|(_, f)| {
                        let c = def.columns.iter().find(|c| c.field() == *f)?;
                        table.field_of(&c.name)
                    })
                    .collect::<Option<_>>()?;
                total += width(&scan.table, &above)?;
            }
            Some(total)
        };
        match stmt {
            // The narrow path's join: each side's columns in the select
            // list, where every entry of it is one (RP-1600).
            Statement::Select(sel) if sel.join.is_some() => {
                let j = sel.join.as_ref()?;
                if j.left_sub.is_some()
                    || j.right_sub.is_some()
                    || j.exprs.iter().any(Option::is_some)
                {
                    return None;
                }
                let mut total = 0;
                for (table, alias) in [&j.left, &j.right] {
                    let def = self.lookup(table)?;
                    let mut fields: Vec<String> = Vec::new();
                    for (_, _, c) in j.columns.iter().filter(|(_, side, _)| side == alias) {
                        let f = def.field_of(c)?;
                        if !fields.contains(&f) {
                            fields.push(f);
                        }
                    }
                    total += width(table, &fields)?;
                }
                Some(total)
            }
            Statement::Select(sel) => match sel.sub.as_ref().map(|s| s.plan.as_ref()) {
                Some(Statement::JoinRows(j)) => join_width(j),
                Some(_) => None,
                // One table excluded before its width is set
                // (`relation_excluded_by_constraints` ahead of
                // `set_rel_width`): nothing, unless a computed select list
                // projects it, which is not modelled.
                None if sel.casts.iter().all(Option::is_none) => Some(0),
                None => None,
            },
            Statement::Aggregate(agg) if agg.sub.is_none() && agg.join.is_none() => Some(0),
            // A join made dummy under an aggregate keeps the columns the
            // aggregate reads, as one under a select does.
            Statement::Aggregate(agg) if agg.join.is_none() => {
                let sub = match agg.filtered_join() {
                    Some(sel) => &sel.sub,
                    None => &agg.sub,
                };
                match sub.as_ref().map(|s| s.plan.as_ref()) {
                    Some(Statement::JoinRows(j)) => join_width(j),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// The width of one relation's scan beneath the gating `Result` of a
    /// contradictory WHERE (RP-1597). `create_gating_plan` puts the
    /// query's target on the Result, so the scan returns its relation's
    /// own target list: the columns read above it, and what a removed
    /// join's ON read of it (`remove_rel_from_query` leaves those in the
    /// list). `None` where that list is not modelled: an ORDER BY key
    /// that is not a plain column of the select list, a grouped or
    /// non-count aggregate, a computed entry other than a row expression
    /// or a constant.
    pub(crate) fn gated_scan_width(&self, stmt: &Statement) -> Option<i64> {
        use secantus_pgplan::{AggFunc, ColumnExpr};
        let mut fields: Vec<String> = Vec::new();
        let table = match stmt {
            Statement::Select(sel)
                if sel.sub.is_none()
                    && sel.join.is_none()
                    && sel.series.is_none()
                    && sel.windows.is_empty() =>
            {
                for (i, (_, field)) in sel.columns.iter().enumerate() {
                    match sel.casts.get(i).and_then(Option::as_ref) {
                        None => fields.push(field.clone()),
                        Some(ColumnExpr::Const { .. } | ColumnExpr::Row { .. }) => {}
                        Some(_) => return None,
                    }
                }
                // A Sort above the Result orders by what the list
                // carries already.
                if sel
                    .order
                    .iter()
                    .any(|k| k.expr.is_some() || !fields.contains(&k.field))
                {
                    return None;
                }
                fields.extend(computed_reads(sel));
                &sel.table
            }
            Statement::Aggregate(agg)
                if agg.sub.is_none()
                    && agg.join.is_none()
                    && agg.series.is_none()
                    && agg.group_by.is_empty()
                    && agg.grouping_sets.is_none()
                    && agg.groupings.is_empty()
                    && agg.having.is_none()
                    && agg.exprs.is_empty() =>
            {
                for it in &agg.items {
                    let plain = it.expr.is_none()
                        && it.expr2.is_none()
                        && it.field2.is_none()
                        && !it.distinct
                        && it.filter.is_none()
                        && it.order.is_empty();
                    match it.func {
                        AggFunc::CountStar if plain => {}
                        AggFunc::Count if plain => fields.extend(it.field.clone()),
                        _ => return None,
                    }
                }
                &agg.table
            }
            _ => return None,
        };
        let def = self.lookup(table)?;
        fields.extend(single_removed_reads(table, &def));
        let mut unique: Vec<String> = Vec::new();
        for f in fields {
            if !unique.contains(&f) {
                unique.push(f);
            }
        }
        Some(self.scan_estimate(table, &Document::new(), &unique)?.0 .3)
    }

    /// The width of a target computed over one dummy table (RP-420):
    /// `set_pathtarget_cost_width` finds no `attr_widths` on a relation
    /// excluded before `set_rel_width`, so each column is its type's
    /// `get_typavgwidth`. A Sort over `select` of stored columns prices that
    /// target; an UPDATE's Result carries each assigned column, at its
    /// type, and the row's identity (`ctid`, 6). `None` where the target is
    /// not modelled.
    pub(crate) fn dummy_target_width(&self, stmt: &Statement) -> Option<i64> {
        let def_of = |table: &str| {
            self.shared_table_defs()
                .ok()?
                .iter()
                .find(|d| d.name == table)
                .cloned()
        };
        match stmt {
            Statement::Select(sel)
                if sel.sub.is_none()
                    && sel.join.is_none()
                    && sel.series.is_none()
                    && sel.windows.is_empty()
                    && sel.casts.iter().all(Option::is_none) =>
            {
                let def = def_of(&sel.table)?;
                let fields: Vec<String> = sel.columns.iter().map(|(_, f)| f.clone()).collect();
                output_width(&def, None, &fields)
            }
            Statement::Update(up) if up.set_subscripts.is_empty() => {
                let def = def_of(&up.table)?;
                let mut fields: Vec<String> = up.set.keys().cloned().collect();
                fields.extend(up.set_exprs.iter().map(|(f, ..)| f.clone()));
                if fields.is_empty() {
                    return None;
                }
                Some(output_width(&def, None, &fields)? + 6)
            }
            _ => None,
        }
    }

    pub(crate) fn user_seq_scan(
        &self,
        table: &str,
        filter: &Document,
        fields: &[String],
    ) -> Option<Estimate> {
        self.user_seq_scan_with(table, filter, fields, &[], &[], &[])
    }

    /// A user table's sequential scan whose WHERE runs per row, in part or
    /// whole, as comparisons of expressions with constants (RP-404): each
    /// such conjunct a `Filter` of its operators, selecting what
    /// `clauselist_selectivity` estimates for an expression with no
    /// statistics -- `DEFAULT_INEQ_SEL` a bound, a pair of bounds on one
    /// expression `DEFAULT_RANGE_INEQ_SEL`, an equality the reciprocal of
    /// `get_variable_numdistinct`'s guess (the table's rows under 200, else
    /// 200) -- times the lowered filter's selectivity. `None` where an
    /// index path competes, which [`Self::residual_scan_path`] weighs: an
    /// index on an expression (whose statistics ANALYZE keeps), a lowered
    /// filter over a table with any index, or an index holding every column
    /// the scan reads (an index-only scan).
    pub(crate) fn residual_scan_estimate(
        &self,
        table: &str,
        filter: &Document,
        exprs: &[secantus_pgplan::ExprQual],
        fields: &[String],
        reads: &[String],
    ) -> Option<Estimate> {
        self.residual_scan_beside(table, filter, exprs, fields, reads, None)
    }

    /// [`Self::residual_scan_estimate`], or, where an index path competes
    /// with that sequential scan, the path `set_cheapest` keeps
    /// ([`Self::user_paths`], RP-1301): every path filters the rows it
    /// fetches by `exprs`. `None` over a table with an index on an
    /// expression or a partial one, either of which a comparison of an
    /// expression could match (`match_clause_to_index`,
    /// `predicate_implied_by`), and where the choice is not modelled.
    pub(crate) fn residual_scan_path(
        &self,
        table: &str,
        filter: &Document,
        exprs: &[secantus_pgplan::ExprQual],
        fields: &[String],
        reads: &[String],
    ) -> Option<ScanEstimate> {
        if let Some(est) = self.residual_scan_estimate(table, filter, exprs, fields, reads) {
            return Some((est, None));
        }
        if exprs.is_empty()
            || self.has_partial_index(table)?
            || !self
                .shared_table_defs()
                .ok()?
                .iter()
                .any(|d| d.name == table)
            || self.expression_index_could_match(table, exprs)
        {
            return None;
        }
        match self
            .user_paths(
                table,
                filter,
                &[],
                exprs,
                fields,
                reads,
                &PathWant::default(),
            )?
            .chosen
        {
            Some(chosen) => Some(chosen),
            None => Some((
                self.user_seq_scan_with(table, filter, fields, &[], exprs, &[])?,
                None,
            )),
        }
    }

    /// [`Self::upper_scan`] of a scan whose WHERE also compares
    /// expressions with constants (`exprs`, RP-1551): under a Sort, a
    /// Limit or an Aggregate, the path kept for `want` with every path
    /// filtering the rows it fetches by `exprs` ([`Self::user_paths`]), or
    /// the sequential scan where no index path competes
    /// ([`Self::residual_scan_estimate`]). Declined as
    /// [`Self::residual_scan_path`] declines: over a table with a partial
    /// index or an index on an expression one of `exprs` could match.
    pub(crate) fn upper_scan_beside(
        &self,
        table: &str,
        filter: &Document,
        exprs: &[secantus_pgplan::ExprQual],
        fields: &[String],
        want: &PathWant,
    ) -> Option<UpperScan> {
        if exprs.is_empty() {
            return self.upper_scan(table, filter, fields, want);
        }
        // An ORDER BY an index gives is a path beside an empty filter too
        // (`build_index_paths`' useful pathkeys, RP-1066).
        let indexed = || {
            self.planner_index_relations()
                .iter()
                .any(|ix| ix.table.name == table)
        };
        if want.order.is_empty() || !indexed() {
            if let Some(est) = self.residual_scan_estimate(table, filter, exprs, fields, &[]) {
                return Some((est, None, Vec::new()));
            }
        }
        if self.has_partial_index(table)?
            || !self
                .shared_table_defs()
                .ok()?
                .iter()
                .any(|d| d.name == table)
            || self.expression_index_could_match(table, exprs)
        {
            return None;
        }
        let path = self.user_paths(table, filter, &[], exprs, fields, &[], want)?;
        let (estimate, index) = match path.chosen {
            Some(chosen) => chosen,
            None => (
                self.user_seq_scan_with(table, filter, fields, &[], exprs, &[])?,
                None,
            ),
        };
        Some((estimate, index, path.ordered))
    }

    /// [`Self::residual_scan_estimate`] of a join's side keyed on the
    /// stored field `key`: an index leading with it competes as the
    /// side's index paths in the join's search, not here.
    fn residual_scan_beside(
        &self,
        table: &str,
        filter: &Document,
        exprs: &[secantus_pgplan::ExprQual],
        fields: &[String],
        reads: &[String],
        key: Option<&str>,
    ) -> Option<Estimate> {
        if exprs.is_empty()
            || !self
                .shared_table_defs()
                .ok()?
                .iter()
                .any(|d| d.name == table)
        {
            return None;
        }
        let relations = self.planner_index_relations();
        let mut read: Vec<String> = fields.iter().chain(reads).cloned().collect();
        for q in exprs {
            read.extend(q.fields.iter().cloned());
        }
        read.extend(single_removed_reads(table, &self.lookup(table)?));
        if self.jsonb_index_could_match(table, exprs) {
            return None;
        }
        let partial = std::cell::OnceCell::new();
        for r in relations.iter().filter(|r| r.table.name == table) {
            // An index keyed on one expression alone, with no predicate,
            // serves a comparison of it as its hidden field (`expr_where`),
            // never as one of `exprs`: an index like any other here. One
            // whose keys mix expressions, or a partial one, could match
            // one of `exprs` (`match_clause_to_index`), which is not
            // modelled.
            if r.keys.contains(&0)
                && (*partial.get_or_init(|| self.has_partial_index(table).unwrap_or(true))
                    || self.expression_index_could_match(table, exprs))
            {
                return None;
            }
            let leads_with_key = r
                .keys
                .first()
                .and_then(|k| usize::try_from(*k).ok()?.checked_sub(1))
                .and_then(|i| r.table.columns.get(i))
                .is_some_and(|c| key.is_some_and(|k| c.field() == k));
            // Its paths beside the side's filter too (RP-1171).
            if leads_with_key {
                continue;
            }
            if !filter.is_empty() {
                return None;
            }
            let held: Vec<String> = r
                .keys
                .iter()
                .chain(&r.include)
                .filter_map(|k| usize::try_from(*k).ok()?.checked_sub(1))
                .filter_map(|i| r.table.columns.get(i))
                .map(|c| c.field())
                .collect();
            if read.iter().all(|f| held.contains(f)) {
                return None;
            }
        }
        self.user_seq_scan_with(table, filter, fields, &[], exprs, &[])
    }

    /// Plain aggregates over one user table whose WHERE compares columns
    /// with InitPlans' outputs (RP-440). The executor runs that WHERE as a FROM
    /// subquery under the Aggregate; PostgreSQL's `pull_up_simple_subquery`
    /// merges it, so its Subquery Scan is dropped and the Aggregate is
    /// priced by `cost_agg` (AGG_PLAIN) over the scan, the InitPlans' cost
    /// on the top node only.
    pub(crate) fn init_plan_count_agg(
        &self,
        agg: &secantus_pgplan::Aggregate,
        tree: &mut explain::PlanNode,
        param_quals: &[secantus_pgplan::InitPlan],
        init_cost: f64,
    ) {
        self.merged_plain_agg(agg, tree, MergedQuals::Inits(param_quals), init_cost);
    }

    /// Plain aggregates over one user table whose WHERE compares
    /// expressions with constants (RP-1551, RP-1570): the executor filters
    /// the table in a FROM subquery of its own name, which
    /// `pull_up_simple_subquery` merges as for an InitPlan's comparison
    /// ([`Self::init_plan_count_agg`]), the scan the path kept with every
    /// path filtering by `exprs` ([`Self::upper_scan_beside`]).
    pub(crate) fn expr_qual_plain_agg(
        &self,
        agg: &secantus_pgplan::Aggregate,
        tree: &mut explain::PlanNode,
        exprs: &[secantus_pgplan::ExprQual],
        array_filter: Option<&Document>,
    ) {
        if !exprs.is_empty() {
            self.merged_plain_agg(agg, tree, MergedQuals::Exprs(exprs, array_filter), 0.0);
        }
    }

    /// [`Self::init_plan_count_agg`] and [`Self::expr_qual_plain_agg`]:
    /// the merged subquery's scan filtered by `quals`.
    fn merged_plain_agg(
        &self,
        agg: &secantus_pgplan::Aggregate,
        tree: &mut explain::PlanNode,
        quals: MergedQuals<'_>,
        init_cost: f64,
    ) {
        let Some(sub) = agg.sub.as_ref() else { return };
        let Statement::Select(sel) = sub.plan.as_ref() else {
            return;
        };
        // `plain_agg_estimate` refuses the items it cannot price.
        let plain_counts = !agg.items.is_empty()
            && agg.group_by.is_empty()
            && agg.grouping_sets.is_none()
            && agg.groupings.is_empty()
            && agg.having.is_none()
            && agg.exprs.is_empty()
            && agg.order.is_empty()
            && agg.limit.is_none()
            && agg.offset == 0
            && !agg.distinct
            && agg.filter.is_empty()
            && agg.items.len() == agg.select.len()
            && agg
                .select
                .iter()
                .enumerate()
                .all(|(i, (_, c))| *c == secantus_pgplan::OutputCol::Agg(i));
        let simple_sub = sub.alias == sel.table
            && sel.sub.is_none()
            && sel.series.is_none()
            && sel.join.is_none()
            && sel.windows.is_empty()
            && sel.order.is_empty()
            && sel.limit.is_none()
            && sel.offset == 0
            && matches!(sel.distinct, secantus_pgplan::Distinct::None);
        let shaped = tree.name == "Aggregate"
            && tree.children.len() == 1
            && tree.children[0].name.starts_with("Subquery Scan on ")
            && tree.children[0].children.len() == 1
            && tree.children[0].children[0].children.is_empty()
            && match quals {
                MergedQuals::Inits(_) => {
                    tree.children[0].children[0].name == format!("Seq Scan on {}", sel.table)
                }
                // The scan the executor reads by, which the path kept
                // replaces.
                MergedQuals::Exprs(..) => {
                    explain::is_relation_scan(&tree.children[0].children[0].name)
                }
            };
        if simple_sub && !plain_counts {
            if let MergedQuals::Inits(param_quals) = quals {
                self.init_plan_grouped_aggs(agg, sel, tree, param_quals, init_cost);
            }
            return;
        }
        if !(plain_counts && simple_sub && shaped) {
            return;
        }
        let Some(clause) = agg_clause_costs_of(&agg.items) else {
            return;
        };
        let Some(reads) = stored_fields(sel, &clause.reads) else {
            return;
        };
        // `preprocess_minmax_aggregates`: where an index gives each one's
        // first row, every `min` and `max` an InitPlan of its own.
        if agg.items.iter().all(|it| {
            matches!(
                it.func,
                secantus_pgplan::AggFunc::Min | secantus_pgplan::AggFunc::Max
            ) && it
                .field
                .as_ref()
                .and_then(|f| stored_field(sel, f))
                .is_some_and(|f| self.index_leads_with(&sel.table, &f))
        }) {
            return;
        }
        let path = match quals {
            MergedQuals::Inits(param_quals) => self
                .init_plan_scan_path(
                    &sel.table,
                    &sel.filter,
                    param_quals,
                    &reads,
                    &[],
                    &PathWant::default(),
                )
                .map(|(path, _)| path),
            // The subquery filters by the expressions as its residual.
            MergedQuals::Exprs(exprs, array_filter) if sel.residual.is_some() => self
                .upper_scan_beside(
                    &sel.table,
                    array_filter.unwrap_or(&sel.filter),
                    exprs,
                    &reads,
                    &PathWant::default(),
                ),
            MergedQuals::Exprs(..) => None,
        };
        let Some((scan, index, _)) = path else {
            return;
        };
        let (startup, total, rows, w) = plain_agg_estimate_of(scan, &clause);
        let mut scan_node = tree.children[0].children.remove(0);
        explain::scan_path_node(&mut scan_node, index, &sel.table);
        scan_node.estimate = Some(scan);
        tree.children[0] = scan_node;
        tree.estimate = Some((startup + init_cost, total + init_cost, rows, w));
    }

    /// Aggregates grouped over one user table whose WHERE reads InitPlans
    /// (RP-440): the merged FROM subquery leaves a HashAggregate straight
    /// over the scan, priced by `cost_agg` (AGG_HASHED) with
    /// `get_agg_clause_costs`' sums (`agg_clause_costs_of`, an aggregate's
    /// expression argument priced per input row) where
    /// `add_paths_to_grouping_rel` keeps it over a Sort and GroupAggregate.
    /// A key is a stored column or an expression: `make_group_input_target`
    /// leaves an expression key whole in the scan's target list, which
    /// computes it per output row (`cost_seqscan`'s `pathtarget` cost) and
    /// returns its value rather than the columns it reads, the output
    /// target prices it again once a group, and `estimate_num_groups`
    /// counts the groups of the columns it reads.
    /// The scan is the path PostgreSQL keeps ([`Self::init_plan_scan_path`]),
    /// and an index scan in the keys' order competes as a GroupAggregate's
    /// input. Each key must be projected at most once, and the groups few enough
    /// that the hash table fits `hash_mem`; a GroupAggregate is not drawn.
    /// The keys are qualified, as the
    /// InitPlan lengthens the range table.
    fn init_plan_grouped_aggs(
        &self,
        agg: &secantus_pgplan::Aggregate,
        sel: &secantus_pgplan::Select,
        tree: &mut explain::PlanNode,
        param_quals: &[secantus_pgplan::InitPlan],
        init_cost: f64,
    ) {
        let shaped = tree.name == "HashAggregate"
            && tree.children.len() == 1
            && tree.children[0].name == format!("Subquery Scan on {}", sel.table)
            && tree.children[0].children.len() == 1
            && tree.children[0].children[0].children.is_empty()
            && tree.children[0].children[0].name == format!("Seq Scan on {}", sel.table);
        let Some(clause) = agg_clause_costs_of(&agg.items) else {
            return;
        };
        let indexed = self
            .planner_index_relations()
            .iter()
            .any(|ix| ix.table.name == sel.table);
        // The written keys, not a functionally dependent column (RP-2147).
        let keys = agg.written_group_keys();
        // Each bare key's stored field.
        let stored = |k: &secantus_pgplan::GroupKey| stored_field(sel, &k.field);
        // A key an InitPlan's equality fixes is no pathkey: the parameter
        // is a pseudo-constant member of the key's class
        // (`pathkey_is_redundant`), unless the column is the side coerced.
        // So is one a WHERE constant of its class fixes (as for an ORDER
        // BY, [`Self::order_keys_fixed`]).
        let def = self.lookup(&sel.table);
        let constant_fixed = |f: &str| {
            def.as_ref()
                .and_then(|d| d.columns.iter().find(|c| c.field() == f))
                .is_some_and(|col| {
                    matches!(
                        key_constant(&sel.filter, f),
                        Some(Some(v)) if constant_in_class(&col.pg_type, &v)
                    )
                })
        };
        let fixed: Vec<bool> = keys
            .iter()
            .map(|k| {
                k.expr.is_none()
                    && stored(k).is_some_and(|f| {
                        constant_fixed(&f)
                            || param_quals.iter().any(|q| {
                                q.field == f
                                    && q.op == secantus_pgplan::colstats::Op::Eq
                                    && matches!(
                                        q.coercion,
                                        secantus_pgplan::Coercion::None
                                            | secantus_pgplan::Coercion::Param
                                    )
                            })
                    })
            })
            .collect();
        let all_fixed = fixed.iter().all(|f| *f);
        // A key the WHERE's constants name otherwise may be fixed by an
        // equality: the sorted paths over it are not modelled.
        let mut named = Vec::new();
        let named_known = filter_fields(&sel.filter, &mut named).is_some();
        let named_key = !named_known
            || keys.iter().any(|k| {
                k.expr.is_none()
                    && stored(k).is_none_or(|f| named.contains(&f) && !constant_fixed(&f))
            });
        // Over an indexed table, a key the WHERE may fix by an equality
        // short of every key being fixed by an InitPlan's, or an
        // expression among the keys beside an index that leads with the
        // first (an Incremental Sort), is not modelled.
        let declined = indexed && {
            named_key
                || (!all_fixed
                    && keys.iter().zip(&fixed).any(|(k, fixed)| {
                        *fixed
                            || k.expr.is_none()
                                && stored(k).is_none_or(|f| {
                                    param_quals.iter().any(|q| {
                                        q.field == f && q.op == secantus_pgplan::colstats::Op::Eq
                                    })
                                })
                    }))
                || (keys.iter().any(|k| k.expr.is_some())
                    && keys
                        .first()
                        .and_then(stored)
                        .is_some_and(|f| self.index_leads_with(&sel.table, &f)))
        };
        if !(shaped
            && !declined
            && !keys.is_empty()
            && (1..keys.len()).all(|i| !keys[..i].iter().any(|k| same_group_key(k, &keys[i])))
            && grouped_select_is_plain(agg)
            && agg.grouping_sets.is_none()
            && agg.groupings.is_empty()
            && agg.having.is_none()
            && agg.exprs.is_empty()
            && agg.order.is_empty()
            && agg.limit.is_none()
            && agg.offset == 0
            && !agg.with_ties
            && !agg.distinct
            && agg.filter.is_empty()
            && agg.series.is_none()
            && agg.join.is_none())
        {
            return;
        }
        let alias = crate::explain::display_alias(&sel.table);
        // The bare keys' fields, the columns the groups are counted over,
        // and the expression keys' cost and width; each key's printed text.
        let Some(GroupKeyParts {
            plain,
            vars,
            cost: key_cost,
            width: key_width,
        }) = group_key_parts(keys, |f| stored_field(sel, f))
        else {
            return;
        };
        let Some(printed) = keys
            .iter()
            .map(|k| match &k.expr {
                None => Some(format!("{alias}.{}", k.field)),
                Some(_) => k.explain.clone().map(|(_, text)| text),
            })
            .collect::<Option<Vec<String>>>()
        else {
            return;
        };
        let mut fields = plain.clone();
        let Some(reads) = stored_fields(sel, &clause.reads) else {
            return;
        };
        for f in reads {
            if !fields.contains(&f) {
                fields.push(f);
            }
        }
        // The index scans already in the keys' order, each a GroupAggregate
        // straight over it. Where every key is fixed, every path is in the
        // keys' (empty) order, and the GroupAggregate is straight over the
        // scan kept.
        let want = PathWant {
            limit: None,
            order: if plain.len() == keys.len() && !all_fixed {
                plain.clone()
            } else {
                Vec::new()
            },
            floor: false,
            any_nulls: false,
        };
        let (Some(((mut scan, index, ordered), floor)), Some(keyed)) = (
            self.init_plan_scan_path(&sel.table, &sel.filter, param_quals, &fields, &vars, &want),
            self.init_plan_scan_estimate(&sel.table, &sel.filter, param_quals, &plain),
        ) else {
            return;
        };
        let rows = scan.2;
        let presorted: Vec<(Estimate, ScanIndex)> = ordered
            .into_iter()
            .map(|((s, t), path)| ((s, t + key_cost * rows, rows, scan.3 + key_width), path))
            .collect();
        scan.1 += key_cost * rows;
        scan.3 += key_width;
        let Some(groups) = self.distinct_groups_over(&sel.table, &sel.filter, &vars, Some(rows))
        else {
            return;
        };
        let mut aggs = secantus_pgplan::costsize::AggCosts::simple(clause.calls, clause.finals);
        aggs.trans_per_tuple +=
            secantus_pgplan::costsize::CPU_OPERATOR_COST * f64::from(clause.arg_ops);
        let group_over = |input: Estimate| {
            secantus_pgplan::costsize::presorted_group(
                input.0,
                input.1,
                rows,
                groups,
                keys.len(),
                Some(aggs),
            )
        };
        // The sorted paths, in the order `add_paths_to_grouping_rel` adds
        // them: over the cheapest path, sorted by the keys not fixed
        // (`cost_sort`) unless every key is, then over each index scan
        // in their order.
        let sort = sort_estimate(scan, self.sort_gucs());
        let sorted: Vec<(f64, f64)> =
            std::iter::once(group_over(if all_fixed { scan } else { sort }))
                .chain(presorted.iter().map(|(e, _)| group_over(*e)))
                .collect();
        let hash = secantus_pgplan::costsize::hashed_grouping_cost(
            scan.1,
            rows,
            groups,
            keys.len(),
            Some(aggs),
        );
        let choice = secantus_pgplan::costsize::grouping_choice(hash, &sorted, groups, false);
        // The output target holds each expression key whole, which
        // `set_pathtarget_cost_width` prices once a group (`create_agg_path`).
        let w = keyed.3 + key_width + clause.width;
        let mut scan_node = tree.children[0].children.remove(0);
        let ((startup, total), child) = match choice {
            // A hash table that would not fit `hash_mem` spills, which is
            // not priced.
            None if groups > 50_000.0 => return,
            None => {
                explain::scan_path_node(&mut scan_node, index, &sel.table);
                scan_node.estimate = Some(scan);
                (hash, scan_node)
            }
            // A sorted path where a key the constants name may be fixed,
            // or one sorted by an expression, is not modelled; nor an
            // index scan that wins as a floor ([`PathWant::floor`]).
            Some(_) if named_key || plain.len() != keys.len() => return,
            Some(0) if all_fixed => {
                explain::scan_path_node(&mut scan_node, index, &sel.table);
                scan_node.estimate = Some(scan);
                (sorted[0], scan_node)
            }
            Some(0) => {
                explain::scan_path_node(&mut scan_node, index, &sel.table);
                scan_node.estimate = Some(scan);
                let mut sort_node = explain::PlanNode::over("Sort", scan_node);
                let by: Vec<&String> = printed
                    .iter()
                    .zip(&fixed)
                    .filter(|(_, f)| !**f)
                    .map(|(p, _)| p)
                    .collect();
                sort_node.details.push((
                    "Sort Key".into(),
                    by.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", "),
                ));
                sort_node.estimate = Some(sort);
                (sorted[0], sort_node)
            }
            Some(_) if floor => return,
            Some(i) => {
                let (e, path) = presorted[i - 1].clone();
                explain::scan_path_node(&mut scan_node, Some(path), &sel.table);
                scan_node.estimate = Some(e);
                (sorted[i], scan_node)
            }
        };
        if choice.is_some() {
            tree.name = "GroupAggregate".into();
        }
        let total = total + key_cost * groups;
        tree.children[0] = child;
        for d in tree.details.iter_mut().filter(|(k, _)| k == "Group Key") {
            d.1 = printed.join(", ");
        }
        tree.estimate = Some((startup + init_cost, total + init_cost, groups, w));
    }

    /// A user table's sequential scan whose WHERE compares columns with
    /// InitPlans' outputs (`param_quals`), and with constants (`filter`):
    /// the scan's estimate, before the InitPlans' own cost (RP-440).
    pub(crate) fn init_plan_scan_estimate(
        &self,
        table: &str,
        filter: &Document,
        param_quals: &[secantus_pgplan::InitPlan],
        fields: &[String],
    ) -> Option<Estimate> {
        if !self
            .shared_table_defs()
            .ok()?
            .iter()
            .any(|d| d.name == table)
        {
            return None;
        }
        self.user_seq_scan_with(table, filter, fields, &[], &[], param_quals)
    }

    /// The path PostgreSQL keeps for one user table's scan whose WHERE
    /// compares columns with the outputs of `inits`, and with constants
    /// (`filter`), as [`Self::upper_scan`] answers for `want`, before the
    /// InitPlans' own cost (RP-440): a comparison of a bare column is an
    /// index qual, its value fixed before the scan runs. `reads` are the
    /// columns the scan reads but does not return. The last answer says
    /// the index scans in `want`'s order are floors ([`PathWant::floor`]):
    /// where one wins, the choice is not modelled. `None` where the scan's
    /// own is not.
    pub(crate) fn init_plan_scan_path(
        &self,
        table: &str,
        filter: &Document,
        inits: &[secantus_pgplan::InitPlan],
        fields: &[String],
        reads: &[String],
        want: &PathWant,
    ) -> Option<(UpperScan, bool)> {
        let relations = self.planner_index_relations();
        let mut own = relations
            .iter()
            .filter(|ix| ix.table.name == table)
            .peekable();
        let seq = || self.init_plan_scan_estimate(table, filter, inits, fields);
        if own.peek().is_none() {
            return Some(((seq()?, None, Vec::new()), false));
        }
        // An index on an expression could take a coerced column's clause.
        if own.any(|ix| ix.keys.contains(&0)) {
            return None;
        }
        let paths =
            |want: &PathWant| self.user_paths(table, filter, inits, &[], fields, reads, want);
        let (path, floor) = match paths(want) {
            Some(path) => (path, false),
            None if want.order.is_empty() => return None,
            None => {
                let floor = PathWant {
                    limit: want.limit,
                    order: want.order.clone(),
                    floor: true,
                    any_nulls: false,
                };
                (paths(&floor)?, true)
            }
        };
        let (estimate, index) = match path.chosen {
            Some(chosen) => chosen,
            None => (seq()?, None),
        };
        Some(((estimate, index, path.ordered), floor))
    }

    /// Whether an index of `table` leads with stored field `field`.
    pub(crate) fn index_leads_with(&self, table: &str, field: &str) -> bool {
        self.planner_index_relations().iter().any(|ix| {
            ix.table.name == table
                && ix
                    .keys
                    .first()
                    .and_then(|k| usize::try_from(*k).ok()?.checked_sub(1))
                    .and_then(|i| ix.table.columns.get(i))
                    .is_some_and(|c| c.field() == field)
        })
    }

    /// A user table's sequential scan whose WHERE is only array operators
    /// against constants (RP-367) and `constant OP ANY / ALL (array
    /// column)` (RP-368): each a `Filter`, selecting what `arraycontsel` /
    /// `scalararraysel` estimate over the column's element statistics.
    /// `None` over a catalog.
    pub(crate) fn array_qual_scan_estimate(
        &self,
        table: &str,
        quals: &[secantus_pgplan::ArrayQual],
        fields: &[String],
    ) -> Option<Estimate> {
        if quals.is_empty()
            || !self
                .shared_table_defs()
                .ok()?
                .iter()
                .any(|d| d.name == table)
        {
            return None;
        }
        self.user_seq_scan_with(table, &Document::new(), fields, quals, &[], &[])
    }

    /// One array conjunct's selectivity (`arraycontsel`, or
    /// `scalararraysel` of a `ScalarArrayOpExpr` over the column). `None`
    /// over an analysed table whose column's statistics are not modelled,
    /// or a constant element with no key.
    fn array_qual_selectivity(
        &self,
        pt: &PlannerTable,
        q: &secantus_pgplan::ArrayQual,
    ) -> Option<f64> {
        use crate::array_selfuncs as af;
        let col = pt.def.columns.iter().find(|c| c.field() == q.field)?;
        let stats = Self::array_column_stats(pt, &q.field)?;
        if let Some((use_or, containment)) = q.scalar {
            return match containment {
                Some(is_equality) => {
                    let key = self.array_element_keys(col, &q.elems)?;
                    Some(af::scalararraysel_containment(
                        key.first()?,
                        is_equality,
                        use_or,
                        &stats,
                    ))
                }
                None => af::scalararraysel_default(&q.op, use_or),
            };
        }
        let keys = self.array_element_keys(col, &q.elems)?;
        Some(af::arraycontsel(
            af::ArrayOp::of(&q.op)?,
            &keys,
            q.has_null,
            &stats,
        ))
    }

    /// What `examine_variable` finds for an array column: a column with no
    /// `pg_statistic` row (its table never analysed, though perhaps
    /// vacuumed) has none. `None` when its statistics are not modelled.
    pub(crate) fn array_column_stats<'a>(
        pt: &'a PlannerTable,
        field: &str,
    ) -> Option<crate::array_selfuncs::ColumnStats<'a>> {
        use crate::array_selfuncs::ColumnStats;
        Some(match pt.analyzed.as_ref().and_then(|c| c.get(field)) {
            None => ColumnStats::None,
            Some(a) => {
                let a = a.as_ref()?;
                ColumnStats::Analysed {
                    null_frac: a.stats.null_frac,
                    slots: a.elements.as_ref(),
                }
            }
        })
    }

    /// The sort keys of an array column's element values, ascending and
    /// distinct, as ANALYZE keyed its MCELEM slot.
    pub(crate) fn array_element_keys(
        &self,
        col: &secantus_pgcatalog::Column,
        elems: &[Bson],
    ) -> Option<Vec<Vec<u8>>> {
        let e = crate::statistic::element_column(col)?;
        let mut keys = elems
            .iter()
            .map(|v| Self::element_sample(&e, v).flatten().map(|(k, _)| k))
            .collect::<Option<Vec<_>>>()?;
        keys.sort();
        keys.dedup();
        Some(keys)
    }

    fn user_seq_scan_with(
        &self,
        table: &str,
        filter: &Document,
        fields: &[String],
        array_quals: &[secantus_pgplan::ArrayQual],
        expr_quals: &[secantus_pgplan::ExprQual],
        param_quals: &[secantus_pgplan::InitPlan],
    ) -> Option<Estimate> {
        let planned = self.planner_filter(table, filter);
        let filter: &Document = &planned;
        let counted: std::cell::OnceCell<Option<usize>> = std::cell::OnceCell::new();
        let count = || {
            *counted.get_or_init(|| {
                self.storage
                    .count_matching(self.db(), table, &Document::new(), None)
                    .ok()
            })
        };
        let pt = self.planner_table_lazy(table, &count)?;
        let (sel, quals) = if param_quals.is_empty() {
            self.where_selectivity(table, &pt, filter, &count)?
        } else {
            let never = HashMap::new();
            let stats = pt.analyzed.as_ref().unwrap_or(&never);
            let indexes = self.cost_indexes(table, &pt.def, count()? as u64);
            let w = self.analyzed_where_with(
                table,
                &pt.def,
                &pt.unique,
                stats,
                pt.tuples,
                filter,
                param_quals,
                &indexes,
            )?;
            (w.selectivity, w.quals)
        };
        let mut quals = with_in_lengths(quals);
        let mut sel = sel;
        for q in array_quals {
            sel *= self.array_qual_selectivity(&pt, q)?;
            quals.push((
                q.field.clone(),
                costsize::Qual::Filter(q.operators_per_row()),
            ));
        }
        if !expr_quals.is_empty() {
            let lowered = |d: &Document| Some(self.where_selectivity(table, &pt, d, &count)?.0);
            sel *= expr_selectivity(expr_quals, pt.tuples, &lowered)?;
            quals.extend(
                expr_quals
                    .iter()
                    .flat_map(|q| q.cost_quals(&explain_pattern)),
            );
        }
        let width = output_width(&pt.def, pt.analyzed.as_ref(), fields)?;
        let rel = costsize::Rel {
            pages: pt.pages,
            tuples: pt.tuples,
        };
        let (startup, total) = costsize::seq_scan_path(&rel, &quals);
        Some((
            startup,
            total,
            costsize::clamp_row_est(pt.tuples * sel),
            width,
        ))
    }

    /// Whether the quals of `quals` on columns an index of `table` covers
    /// are each a `<>`, never an index qual, or a bound or an equality,
    /// those all of one column (RP-1244). Every other qual reads no indexed
    /// column, so is only a filter of each row a scan fetches
    /// (`match_clause_to_index`, RP-1038). An index over an expression
    /// could match any qual, and beside a qual on an indexed column an
    /// `OR` of `filter` each of whose arms reads one could be a BitmapOr
    /// ANDed with it; an `OR` with an arm reading none is a filter
    /// (RP-1445).
    fn quals_index_one_column(
        &self,
        table: &str,
        filter: &Document,
        quals: &[(String, costsize::Qual)],
    ) -> bool {
        let Some(def) = self.lookup(table) else {
            return false;
        };
        let mut indexed: Vec<String> = Vec::new();
        for ix in self.planner_index_relations() {
            if ix.table.name != table {
                continue;
            }
            for k in ix.keys.iter().chain(ix.include.iter()) {
                let Some(c) = usize::try_from(*k)
                    .ok()
                    .and_then(|k| k.checked_sub(1))
                    .and_then(|k| def.columns.get(k))
                else {
                    return false;
                };
                let Some(f) = def.field_of(&c.name) else {
                    return false;
                };
                indexed.push(f);
            }
        }
        if quals.iter().all(|(f, _)| !indexed.contains(f)) {
            return !quals.is_empty();
        }
        let on_index: Vec<_> = quals
            .iter()
            .filter(|(f, q)| indexed.contains(f) && !matches!(q, costsize::Qual::Ne))
            .cloned()
            .collect();
        (on_index.is_empty() || own_bounds_only(&on_index))
            && may_be_bitmap_or(filter, &indexed) == Some(false)
    }

    /// [`MeasuredWhere::index_selectivity`](crate::MeasuredWhere) of
    /// `filter` over user table `table`; empty where it was never analysed.
    fn own_index_selectivity(
        &self,
        table: &str,
        filter: &Document,
    ) -> Option<HashMap<String, f64>> {
        let planned = self.planner_filter(table, filter);
        let filter: &Document = &planned;
        let counted: std::cell::OnceCell<Option<usize>> = std::cell::OnceCell::new();
        let count = || {
            *counted.get_or_init(|| {
                self.storage
                    .count_matching(self.db(), table, &Document::new(), None)
                    .ok()
            })
        };
        let pt = self.planner_table_lazy(table, &count)?;
        let Some(stats) = &pt.analyzed else {
            return Some(HashMap::new());
        };
        let indexes = self.cost_indexes(table, &pt.def, count()? as u64);
        let w = self.analyzed_where(
            table, &pt.def, &pt.unique, stats, pt.tuples, filter, &indexes,
        )?;
        Some(w.index_selectivity)
    }

    /// The quals `filter` is over user table `table`, as its scan's cost
    /// model sees them; none for an empty filter.
    fn own_quals(&self, table: &str, filter: &Document) -> Option<Vec<(String, costsize::Qual)>> {
        if filter.is_empty() {
            return Some(Vec::new());
        }
        let counted: std::cell::OnceCell<Option<usize>> = std::cell::OnceCell::new();
        let count = || {
            *counted.get_or_init(|| {
                self.storage
                    .count_matching(self.db(), table, &Document::new(), None)
                    .ok()
            })
        };
        let pt = self.planner_table_lazy(table, &count)?;
        Some(with_in_lengths(
            self.where_selectivity(table, &pt, filter, &count)?.1,
        ))
    }

    /// `clauselist_selectivity` of `filter` over user table `table`
    /// (`pt`), from its columns' statistics where it was analysed and
    /// PostgreSQL's defaults where not, and its quals as the cost model
    /// sees them; `count` counts the table's rows.
    fn where_selectivity(
        &self,
        table: &str,
        pt: &crate::PlannerTable,
        filter: &Document,
        count: &dyn Fn() -> Option<usize>,
    ) -> Option<(f64, Vec<(String, costsize::Qual)>)> {
        let planned = self.planner_filter(table, filter);
        let filter: &Document = &planned;
        if filter.is_empty() {
            return Some((1.0, Vec::new()));
        }
        if let Some(stats) = &pt.analyzed {
            let indexes = self.cost_indexes(table, &pt.def, count()? as u64);
            let w = self.analyzed_where(
                table, &pt.def, &pt.unique, stats, pt.tuples, filter, &indexes,
            )?;
            return Some((w.selectivity, w.quals));
        }
        // A pattern match over a table never analysed is `patternsel` with
        // no statistics (`DEFAULT_MATCH_SEL` for a fixed prefix, the rest
        // of the pattern's guess), the other clauses their defaults
        // (RP-423).
        if crate::where_clauses(filter, &explain_pattern).is_some_and(|cs| {
            fn has_pattern(cs: &[crate::WhereClause]) -> bool {
                cs.iter().any(|c| match c {
                    crate::WhereClause::Pattern(..) => true,
                    crate::WhereClause::Or(arms) => arms.iter().any(|a| has_pattern(a)),
                    _ => false,
                })
            }
            has_pattern(&cs)
        }) {
            let indexes = self.cost_indexes(table, &pt.def, count()? as u64);
            let w = self.analyzed_where(
                table,
                &pt.def,
                &pt.unique,
                &HashMap::new(),
                pt.tuples,
                filter,
                &indexes,
            )?;
            return Some((w.selectivity, w.quals));
        }
        let nd = |f: &str| {
            if pt.unique.iter().any(|u| u == f) {
                pt.tuples
            } else if pt
                .def
                .columns
                .iter()
                .any(|c| c.field() == f && c.pg_type == "bool")
            {
                2.0
            } else {
                pt.tuples.min(200.0)
            }
        };
        Some((
            hashagg::filter_selectivity(filter, &nd)?,
            costsize::conjuncts(filter)?,
        ))
    }

    /// `clause_selectivity` of a restriction clause over user table
    /// `table`, lowered to `filter` ([`Self::where_selectivity`]).
    fn restriction_selectivity(&self, table: &str, filter: &Document) -> Option<f64> {
        let counted: std::cell::OnceCell<Option<usize>> = std::cell::OnceCell::new();
        let count = || {
            *counted.get_or_init(|| {
                self.storage
                    .count_matching(self.db(), table, &Document::new(), None)
                    .ok()
            })
        };
        let pt = self.planner_table_lazy(table, &count)?;
        Some(self.where_selectivity(table, &pt, filter, &count)?.0)
    }

    /// [`expr_selectivity`] of `quals`, comparisons of expressions over
    /// user table `table`'s columns with constants.
    fn restriction_expr_selectivity(
        &self,
        table: &str,
        quals: &[secantus_pgplan::ExprQual],
    ) -> Option<f64> {
        let counted: std::cell::OnceCell<Option<usize>> = std::cell::OnceCell::new();
        let count = || {
            *counted.get_or_init(|| {
                self.storage
                    .count_matching(self.db(), table, &Document::new(), None)
                    .ok()
            })
        };
        let pt = self.planner_table_lazy(table, &count)?;
        let lowered = |d: &Document| Some(self.where_selectivity(table, &pt, d, &count)?.0);
        expr_selectivity(quals, pt.tuples, &lowered)
    }

    /// A built-in catalog of `pg_catalog`, sized and measured as `initdb`
    /// left it. Its rows written since are not counted: its heap's later
    /// pages are RP-291's, and PostgreSQL's estimate does not move with
    /// them until a VACUUM or ANALYZE of the catalog (RP-313).
    ///
    /// A clause on a column one of its B-tree indexes leads with opens that
    /// index's paths (`create_index_paths`): a plain index scan
    /// (`cost_index` over `btcostestimate`, the index's `initdb` pages and
    /// height) and a bitmap heap scan, kept over the sequential scan when
    /// cheaper (`set_cheapest`). An index holding every column read is
    /// scanned index-only, its heap fetches cut by the heap's all-visible
    /// fraction (RP-337). Not priced: a range on an indexed column
    /// (`get_actual_variable_range` reads the index), a clause on an
    /// index's later column, an `OR` over indexed columns (a BitmapOr),
    /// two indexes on different leading columns (a BitmapAnd).
    fn catalog_scan(
        &self,
        table: &str,
        filter: &Document,
        fields: &[String],
    ) -> Option<ScanEstimate> {
        let name = table.strip_prefix("pg_catalog.").unwrap_or(table);
        let oid = catalog_meta::system_class_lines().find_map(|line| {
            let c: Vec<&str> = line.split('\t').collect();
            (c.get(1) == Some(&name) && c.get(2) == Some(&"pg_catalog") && c.get(3) == Some(&"r"))
                .then(|| c.first()?.parse::<i64>().ok())
                .flatten()
        })?;
        let blocks = catalog_heap::initdb_heaps().get(&oid)?.blocks;
        let (relpages, reltuples, allvisible) = catalog_meta::initdb_class_size(oid)?;
        let def = Self::virtual_table(name)?;
        // Each column's `pg_statistic` row, its slots keyed as `colstats`
        // compares them; a column of a type whose order is not modelled
        // has its scalars only, so a clause on it is not estimated.
        // A database-wide ANALYZE's measure replaces `initdb`'s row of each
        // column it re-measured (RP-313).
        let measured = self
            .relstats(statistic::CATALOG_STATISTICS)
            .and_then(|d| d.get_document("catalogs").ok().cloned())
            .unwrap_or_default();
        let mut stats: HashMap<String, Option<AnalyzedColumn>> = HashMap::new();
        for row in statistic::builtin_stats(oid) {
            let get = |k: &str| row.iter().find(|(n, _)| n == k).map(|(_, v)| v);
            let Some(Bson::Int32(attnum)) = get("staattnum") else {
                continue;
            };
            let Some(i) =
                (0..def.columns.len()).find(|&i| i64::from(def.attnum(i)) == i64::from(*attnum))
            else {
                continue;
            };
            let c = &def.columns[i];
            if let Ok(entry) = measured.get_document(format!("{oid}:{attnum}")) {
                stats.insert(
                    c.field(),
                    Some(AnalyzedColumn {
                        stats: hashagg::ColumnStats {
                            null_frac: entry.get_f64("null_frac").unwrap_or(0.0) as f32,
                            distinct: entry.get_f64("distinct").unwrap_or(0.0) as f32,
                            width: entry.get_i32("width").unwrap_or(0),
                        },
                        slots: Self::stored_slots(entry),
                        elements: Self::stored_element_slots(entry),
                    }),
                );
                continue;
            }
            let base = c.pg_type.trim_start_matches("pg_catalog.");
            let float = |k: &str| get(k).and_then(Bson::as_f64).unwrap_or(0.0) as f32;
            let scalars = hashagg::ColumnStats {
                null_frac: float("stanullfrac"),
                distinct: float("stadistinct"),
                width: match get("stawidth") {
                    Some(Bson::Int32(w)) => *w,
                    _ => 0,
                },
            };
            let slot = |kind: i32| {
                (1..=5).find(|n| get(&format!("stakind{n}")) == Some(&Bson::Int32(kind)))
            };
            let keys = |n: usize| -> Option<Vec<Vec<u8>>> {
                match get(&format!("stavalues{n}"))? {
                    Bson::Array(values) => {
                        values.iter().map(|v| Self::stats_key(base, v)).collect()
                    }
                    _ => None,
                }
            };
            let slots = (|| {
                let mcv = match slot(1) {
                    Some(n) => {
                        let freqs = match get(&format!("stanumbers{n}"))? {
                            Bson::Array(f) => f
                                .iter()
                                .map(|x| x.as_f64().map(|x| x as f32))
                                .collect::<Option<Vec<_>>>()?,
                            _ => return None,
                        };
                        keys(n)?.into_iter().zip(freqs).collect()
                    }
                    None => Vec::new(),
                };
                let histogram = match slot(2) {
                    Some(n) => keys(n)?,
                    None => Vec::new(),
                };
                let correlation = slot(3).and_then(|n| match get(&format!("stanumbers{n}"))? {
                    Bson::Array(f) => f.first()?.as_f64().map(|x| x as f32),
                    _ => None,
                });
                Some(colstats::Slots {
                    mcv,
                    histogram,
                    correlation,
                    // The list `initdb`'s ANALYZE stored, not one this
                    // server sampled: its ties are already decided.
                    mcv_complete: true,
                    sorted: false,
                })
            })();
            stats.insert(
                c.field(),
                Some(AnalyzedColumn {
                    stats: scalars,
                    slots,
                    elements: None,
                }),
            );
        }
        let data_width: i64 = def
            .columns
            .iter()
            .map(|c| type_width(&c.pg_type, c.typmod))
            .sum();
        let measured = (reltuples >= 0.0).then_some((f64::from(relpages), reltuples));
        let (pages, tuples) = hashagg::table_size(data_width, 0, Some(u64::from(blocks)), measured);
        let rel = costsize::Rel { pages, tuples };
        let width = output_width(&def, Some(&stats), fields)?;
        if filter.is_empty() {
            let (startup, total) = costsize::seq_scan_path(&rel, &[]);
            return Some((
                (startup, total, costsize::clamp_row_est(tuples), width),
                None,
            ));
        }
        let w = self.analyzed_where(table, &def, &[], &stats, tuples, filter, &[])?;
        let rows = costsize::clamp_row_est(tuples * w.selectivity);
        let mut named = Vec::new();
        filter_fields(filter, &mut named)?;
        let removed = single_removed_reads(table, &def);
        let catalog = catalog_indexes(oid, &def)?;
        let mut indexes = Vec::new();
        for ix in &catalog {
            if !named.iter().any(|f| ix.columns.contains(f)) {
                continue;
            }
            let lead = ix.columns.first()?;
            // A clause only on a later key column: the B-tree path that
            // scans the whole index for it is not costed, and the index is
            // left out, as before RP-334.
            if !named.contains(lead) {
                continue;
            }
            let later = named.iter().any(|f| ix.columns[1..].contains(f));
            let ranged = w
                .quals
                .iter()
                .any(|(f, q)| f == lead && matches!(q, costsize::Qual::Range(_)));
            // `check_index_only`, which `enable_indexonlyscan = off` skips.
            let covering = self.index_only_scans()
                && fields
                    .iter()
                    .chain(named.iter())
                    .chain(removed.iter())
                    .all(|f| index_returns(&ix.columns, f));
            if later || ranged || !w.bitmap_ors.is_empty() {
                return None;
            }
            // An index holding every column read is scanned index-only,
            // its heap fetches cut to the pages not all-visible
            // (`cost_index` over `estimate_rel_size`'s `allvisfrac`:
            // `relallvisible` over the heap's actual blocks).
            let visible = if covering {
                let allvisible = f64::from(allvisible);
                let blocks = f64::from(blocks);
                if allvisible == 0.0 || blocks <= 0.0 {
                    0.0
                } else if allvisible >= blocks {
                    1.0
                } else {
                    allvisible / blocks
                }
            } else {
                0.0
            };
            let (ipages, height) = catalog_btree::initdb_index_size(ix.oid)?;
            let c = stats
                .get(lead)
                .and_then(|a| a.as_ref()?.slots.as_ref()?.correlation)
                .map_or(0.0, f64::from);
            indexes.push((
                ix.name.clone(),
                costsize::Index {
                    field: lead.clone(),
                    unique: ix.unique && ix.columns.len() == 1,
                    pages: f64::from(ipages),
                    height,
                    columns: ix.columns.clone(),
                    correlation: Some(if ix.columns.len() > 1 { c * 0.75 } else { c }),
                    visible,
                    tuples: None,
                    predicate: None,
                    hash: false,
                    later: Vec::new(),
                },
                covering,
            ));
        }
        // Two indexes' bitmap paths may be ANDed (`choose_bitmap_and`),
        // which is not costed here -- unless every index serves the same
        // clauses (each is used only on its leading column, above): an
        // index whose clauses an earlier one already covers is skipped as
        // redundant, so the bitmap is the cheapest single index's.
        if indexes
            .iter()
            .any(|(_, ix, _)| ix.field != indexes[0].1.field)
        {
            return None;
        }
        let paths: Vec<costsize::Index> = indexes.iter().map(|(_, ix, _)| ix.clone()).collect();
        let colsel =
            |f: &str| costsize::ColSel::Given(w.index_selectivity.get(f).copied().unwrap_or(1.0));
        // `set_cheapest` over every path, `disable_cost` added to the
        // startup and total of a kind an `enable_*` setting turns off.
        const DISABLE_COST: f64 = 1.0e10;
        let off = |name: &str| self.setting_is(name, "off");
        let mut best: Option<(costsize::ScanKind, (f64, f64))> = None;
        for (kind, (mut startup, mut total)) in
            costsize::scan_paths(&rel, &paths, &w.quals, &colsel, rows)
        {
            let disabled = match kind {
                costsize::ScanKind::Seq => off("enable_seqscan"),
                costsize::ScanKind::Bitmap(_) => off("enable_bitmapscan"),
                // `cost_index` disables an index-only scan with the plain
                // one; `enable_indexonlyscan` only stops it being built.
                costsize::ScanKind::Index(_) => off("enable_indexscan"),
            };
            if disabled {
                startup += DISABLE_COST;
                total += DISABLE_COST;
            }
            if best.is_none_or(|(_, (bs, bt))| total < bt || (total == bt && startup < bs)) {
                best = Some((kind, (startup, total)));
            }
        }
        let (kind, (startup, total)) = best?;
        let index = match kind {
            costsize::ScanKind::Seq => None,
            costsize::ScanKind::Index(i) => {
                let (name, _, only) = indexes.get(i)?;
                Some(ScanIndex {
                    name: name.clone(),
                    only: *only,
                    bitmap: None,
                    or_arms: Vec::new(),
                    predicate: Vec::new(),
                    implied: Vec::new(),
                })
            }
            // A bitmap heap scan over one index (`create_bitmap_subplan`):
            // the Bitmap Index Scan prints the index's own cost and the
            // rows its selectivity yields, width 0 (RP-338).
            costsize::ScanKind::Bitmap(i) => {
                let (name, ix, _) = indexes.get(i)?;
                let (itotal, isel) =
                    costsize::bitmap_index_scan(&rel, ix, &w.quals, colsel(&ix.field))?;
                Some(ScanIndex {
                    name: name.clone(),
                    only: false,
                    bitmap: Some((0.0, itotal, costsize::clamp_row_est(isel * tuples), 0)),
                    or_arms: Vec::new(),
                    predicate: Vec::new(),
                    implied: Vec::new(),
                })
            }
        };
        Some(((startup, total, rows, width), index))
    }
}

/// `clamp_row_est`: a row count rounded, and never below one.
/// `filter` with every field it names replaced by `rename`'s answer; `None`
/// where one has none.
fn rename_fields(filter: &Document, rename: &dyn Fn(&str) -> Option<String>) -> Option<Document> {
    let mut out = Document::new();
    for (k, v) in filter {
        let key = if k.starts_with('$') {
            k.clone()
        } else {
            rename(k)?
        };
        let value = match (k.starts_with('$'), v) {
            (true, bson::Bson::Array(items)) => bson::Bson::Array(
                items
                    .iter()
                    .map(|i| match i {
                        bson::Bson::Document(d) => {
                            rename_fields(d, rename).map(bson::Bson::Document)
                        }
                        other => Some(other.clone()),
                    })
                    .collect::<Option<Vec<_>>>()?,
            ),
            (true, bson::Bson::Document(d)) => bson::Bson::Document(rename_fields(d, rename)?),
            _ => v.clone(),
        };
        out.insert(key, value);
    }
    Some(out)
}

pub(crate) fn clamp_rows(rows: f64) -> f64 {
    if rows <= 1.0 {
        1.0
    } else {
        rows.round_ties_even()
    }
}

/// A Limit's estimate over its input's (RP-319): PostgreSQL 15's
/// `adjust_limit_rows_costs` (`pathnode.c`). `offset` and `count` are
/// `preprocess_limit`'s estimates: 0 is none, a negative one is unknown
/// (10% of the input), a constant LIMIT of 0 or less is counted as 1.
pub(crate) fn limit_estimate(input: Estimate, offset: i64, count: i64) -> Estimate {
    let (in_startup, in_total, in_rows, width) = input;
    let (mut startup, mut total, mut rows) = (in_startup, in_total, in_rows);
    if offset != 0 {
        let mut skip = if offset > 0 {
            offset as f64
        } else {
            clamp_rows(in_rows * 0.10)
        };
        if skip > rows {
            skip = rows;
        }
        if in_rows > 0.0 {
            startup += (in_total - in_startup) * skip / in_rows;
        }
        rows -= skip;
        if rows < 1.0 {
            rows = 1.0;
        }
    }
    if count != 0 {
        let mut take = if count > 0 {
            count as f64
        } else {
            clamp_rows(in_rows * 0.10)
        };
        if take > rows {
            take = rows;
        }
        if in_rows > 0.0 {
            total = startup + (in_total - in_startup) * take / in_rows;
        }
        rows = take;
        if rows < 1.0 {
            rows = 1.0;
        }
    }
    (startup, total, rows, width)
}

/// `disable_cost` (`costsize.c`): what a path of a kind an `enable_*`
/// setting turns off adds to its startup.
pub(crate) const DISABLE_COST: f64 = 1.0e10;

/// The settings `cost_sort` reads (RP-1315): `work_mem` in kB
/// (`sort_mem`), and `enable_sort`, off adding [`DISABLE_COST`] to every
/// Sort's startup, so a path that needs no Sort wins where there is one.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SortGucs {
    pub(crate) work_mem_kb: usize,
    pub(crate) enabled: bool,
}

impl SortGucs {
    /// `work_mem` with `enable_sort` on.
    #[cfg(test)]
    pub(crate) fn new(work_mem_kb: usize) -> Self {
        SortGucs {
            work_mem_kb,
            enabled: true,
        }
    }

    /// What `cost_sort` adds to a Sort's startup: [`DISABLE_COST`] when
    /// `enable_sort` is off, else 0.
    pub(crate) fn disable_cost(self) -> f64 {
        if self.enabled {
            0.0
        } else {
            DISABLE_COST
        }
    }
}

/// A Sort's estimate over its input's (RP-318): PostgreSQL 15's
/// `cost_sort` and `cost_tuplesort` (`costsize.c`), with no LIMIT bound,
/// `work_mem` in kB (`sort_mem`) and a comparison of
/// `2 * cpu_operator_cost`. The input is read in full before the first row
/// is returned, so its total cost is the Sort's startup.
pub(crate) fn sort_estimate(input: Estimate, gucs: SortGucs) -> Estimate {
    bounded_sort_estimate(input, gucs, -1.0)
}

/// A Sort's estimate with `cost_sort`'s `limit_tuples` (RP-440): a bound
/// below the input's rows, which fits `work_mem`, makes the sort a top-N
/// heap sort, `comparison_cost * tuples * LOG2(2 * bound)`. A bound of 0
/// or less is none. `enable_sort` off adds `disable_cost` to the startup
/// (RP-1315).
pub(crate) fn bounded_sort_estimate(
    input: Estimate,
    gucs: SortGucs,
    limit_tuples: f64,
) -> Estimate {
    let work_mem_kb = gucs.work_mem_kb;
    const CPU_OPERATOR_COST: f64 = 0.0025;
    const SEQ_PAGE_COST: f64 = 1.0;
    const RANDOM_PAGE_COST: f64 = 4.0;
    const BLCKSZ: f64 = 8192.0;
    let (_, in_total, rows, width) = input;
    let tuples = if rows < 2.0 { 2.0 } else { rows };
    let comparison_cost = 2.0 * CPU_OPERATOR_COST;
    // `relation_byte_size`: MAXALIGN(width) + MAXALIGN(SizeofHeapTupleHeader).
    let maxalign = |n: i64| ((n + 7) / 8 * 8) as f64;
    let input_bytes = tuples * (maxalign(width) + maxalign(23));
    let sort_mem_bytes = work_mem_kb as f64 * 1024.0;
    let (output_tuples, output_bytes) = if limit_tuples > 0.0 && limit_tuples < tuples {
        (
            limit_tuples,
            limit_tuples * (maxalign(width) + maxalign(23)),
        )
    } else {
        (tuples, input_bytes)
    };
    let mut startup = if output_bytes > sort_mem_bytes {
        // An external merge sort.
        let npages = (input_bytes / BLCKSZ).ceil();
        let nruns = input_bytes / sort_mem_bytes;
        // `tuplesort_merge_order`.
        let merge_order = (sort_mem_bytes / (2.0 * BLCKSZ + 32.0 * BLCKSZ))
            .floor()
            .clamp(6.0, 500.0);
        let log_runs = if nruns > merge_order {
            (nruns.ln() / merge_order.ln()).ceil()
        } else {
            1.0
        };
        let page_accesses = 2.0 * npages * log_runs;
        comparison_cost * tuples * secantus_pgplan::costsize::pg_log2(tuples)
            + page_accesses * (SEQ_PAGE_COST * 0.75 + RANDOM_PAGE_COST * 0.25)
    } else if tuples > 2.0 * output_tuples || input_bytes > sort_mem_bytes {
        // A bounded heap sort (`tuplesort_set_bound`).
        comparison_cost * tuples * secantus_pgplan::costsize::pg_log2(2.0 * output_tuples)
    } else {
        comparison_cost * tuples * secantus_pgplan::costsize::pg_log2(tuples)
    };
    let run = CPU_OPERATOR_COST * tuples;
    // `cost_sort` adds `disable_cost` before the input's cost.
    startup += gucs.disable_cost();
    startup += in_total;
    (startup, startup + run, rows, width)
}

/// A Unique's estimate over the Sort beneath it (RP-320): PostgreSQL 15's
/// `create_upper_unique_path` (`pathnode.c`). It starts when the Sort
/// does, compares `ncols` columns of every input row, and returns `groups`
/// rows (`estimate_num_groups`).
pub(crate) fn unique_estimate(input: Estimate, ncols: usize, groups: f64) -> Estimate {
    const CPU_OPERATOR_COST: f64 = 0.0025;
    let (startup, total, rows, width) = input;
    (
        startup,
        total + CPU_OPERATOR_COST * rows * ncols as f64,
        groups,
        width,
    )
}

/// The HashAggregate `create_distinct_paths` builds for a SELECT DISTINCT
/// (RP-320): `cost_agg` with `AGG_HASHED` and no aggregates, over its
/// input's estimate. Its spilling past `hash_mem` is not priced, which
/// only ever makes it cheaper than PostgreSQL's.
pub(crate) fn hashed_distinct_estimate(input: Estimate, ncols: usize, groups: f64) -> Estimate {
    const CPU_OPERATOR_COST: f64 = 0.0025;
    const CPU_TUPLE_COST: f64 = 0.01;
    let (_, in_total, rows, width) = input;
    let startup = in_total + CPU_OPERATOR_COST * ncols as f64 * rows;
    (startup, startup + CPU_TUPLE_COST * groups, groups, width)
}

impl PgHandler {
    /// `estimate_num_groups` for a SELECT DISTINCT of user table `table`'s
    /// stored `fields` through `filter` (RP-320): each column's
    /// `get_variable_numdistinct`, over the rows the WHERE keeps. `None`
    /// for a catalog, or a WHERE or column the model does not estimate.
    pub(crate) fn distinct_groups(
        &self,
        table: &str,
        filter: &Document,
        fields: &[String],
    ) -> Option<f64> {
        self.distinct_groups_over(table, filter, fields, None)
    }

    /// `distinct_groups` over a scan whose rows are already estimated
    /// (`rows`), as one whose WHERE reads an InitPlan (RP-440).
    pub(crate) fn distinct_groups_over(
        &self,
        table: &str,
        filter: &Document,
        fields: &[String],
        rows: Option<f64>,
    ) -> Option<f64> {
        if !self
            .shared_table_defs()
            .ok()?
            .iter()
            .any(|d| d.name == table)
        {
            return None;
        }
        let counted: std::cell::OnceCell<Option<usize>> = std::cell::OnceCell::new();
        let count = || {
            *counted.get_or_init(|| {
                self.storage
                    .count_matching(self.db(), table, &Document::new(), None)
                    .ok()
            })
        };
        let pt = self.planner_table_lazy(table, &count)?;
        let keys: Vec<hashagg::KeyStat> = fields
            .iter()
            .map(|f| {
                let c = pt.def.columns.iter().find(|c| &c.field() == f)?;
                let unique = pt.unique.contains(f);
                let measured = pt.analyzed.as_ref().and_then(|a| a.get(f));
                Some(if c.pg_type == "bool" {
                    hashagg::KeyStat::Bool
                } else if let Some(stats) = measured {
                    hashagg::KeyStat::Analyzed {
                        stats: stats.as_ref()?.stats,
                        unique,
                    }
                } else if unique {
                    hashagg::KeyStat::Unique
                } else {
                    hashagg::KeyStat::Unknown
                })
            })
            .collect::<Option<_>>()?;
        let rows = match rows {
            Some(rows) => rows,
            None => self.user_seq_scan(table, filter, &[])?.2,
        };
        Some(hashagg::estimate_groups(&keys, pt.tuples, rows) as f64)
    }

    /// An inner join of two stored tables on one column equality, with no
    /// WHERE but comparisons of one side's column with a constant (over
    /// tables never analysed), as a set operation's input (RP-841): its
    /// rows, and the groups
    /// of the select list's columns. The rows are the priced hash join's
    /// where both sides are analysed; over two tables never analysed they
    /// are `calc_joinrel_size_estimate`'s product of the scans' rows and
    /// `eqjoinsel` from `get_variable_numdistinct`'s defaults. The groups
    /// are `estimate_num_groups`': each table's columns' distinct counts
    /// clamped to that table's rows, multiplied, and clamped to the join's.
    pub(crate) fn join_input_estimate(&self, sel: &secantus_pgplan::Select) -> Option<(f64, f64)> {
        // A comma join's key equality is re-checked above the join as the
        // select's residual (`joined_rows_input_sides` admits only that).
        if !sel.filter.is_empty()
            || (sel.residual.is_some() && sel.join.is_some())
            || sel.casts.iter().any(Option::is_some)
        {
            return None;
        }
        // Each side's table, its join key's stored field, and the stored
        // fields the select list reads from it.
        let sides: [(String, String, Vec<String>); 2] = if let Some(js) = &sel.join {
            if js.left_join
                || js.order.is_some()
                || js.left_sub.is_some()
                || js.right_sub.is_some()
                || js.exprs.iter().any(Option::is_some)
            {
                return None;
            }
            let ((la, lc), (ra, rc)) = js.on.as_ref()?;
            let side =
                |(table, alias): &(String, String)| -> Option<(String, String, Vec<String>)> {
                    let def = self.lookup(table)?;
                    let key = if la == alias {
                        lc
                    } else if ra == alias {
                        rc
                    } else {
                        return None;
                    };
                    let read = js
                        .columns
                        .iter()
                        .filter(|(_, a, _)| a == alias)
                        .map(|(_, _, c)| def.field_of(c))
                        .collect::<Option<_>>()?;
                    Some((table.clone(), def.field_of(key)?, read))
                };
            if js.left.1 == js.right.1 {
                return None;
            }
            [side(&js.left)?, side(&js.right)?]
        } else {
            match self.joined_rows_input_sides(sel) {
                Some(sides) => sides,
                None => return self.join_chain_input_estimate(sel),
            }
        };
        let counted = |table: &str| {
            let counted: std::cell::OnceCell<Option<usize>> = std::cell::OnceCell::new();
            let count = || {
                *counted.get_or_init(|| {
                    self.storage
                        .count_matching(self.db(), table, &Document::new(), None)
                        .ok()
                })
            };
            self.planner_table_lazy(table, &count)
        };
        let tables = [counted(&sides[0].0)?, counted(&sides[1].0)?];
        // Each side's rows: its table's, or, under a WHERE over it, its
        // scan's (`set_baserel_size_estimates`), which the join's size and
        // each side's groups are clamped to.
        let side_rows: [f64; 2] = match &sel.join {
            Some(js) if !js.filter.is_empty() => {
                if tables.iter().any(|pt| pt.analyzed.is_some()) {
                    return None;
                }
                let scan = |(table, alias): &(String, String)| -> Option<f64> {
                    let filter = self.narrow_side_filter(&js.filter, table, alias, false)?;
                    Some(self.user_seq_scan(table, &filter, &[])?.2)
                };
                [scan(&js.left)?, scan(&js.right)?]
            }
            _ => [tables[0].tuples, tables[1].tuples],
        };
        let key_stat = |pt: &PlannerTable, field: &str| -> Option<hashagg::KeyStat> {
            let c = pt.def.columns.iter().find(|c| c.field() == field)?;
            let unique = pt.unique.iter().any(|u| u == field);
            let measured = pt.analyzed.as_ref().and_then(|a| a.get(field));
            Some(if c.pg_type == "bool" {
                hashagg::KeyStat::Bool
            } else if let Some(stats) = measured {
                hashagg::KeyStat::Analyzed {
                    stats: stats.as_ref()?.stats,
                    unique,
                }
            } else if unique {
                hashagg::KeyStat::Unique
            } else {
                hashagg::KeyStat::Unknown
            })
        };
        let rows = if tables.iter().all(|pt| pt.analyzed.is_none()) {
            let nd = |i: usize| -> Option<(f64, bool)> {
                let pt = &tables[i];
                Some(match key_stat(pt, &sides[i].1)? {
                    hashagg::KeyStat::Unique => (costsize::clamp_row_est(pt.tuples), false),
                    hashagg::KeyStat::Bool => (2.0, false),
                    hashagg::KeyStat::Unknown if pt.tuples < 200.0 => {
                        (costsize::clamp_row_est(pt.tuples), true)
                    }
                    hashagg::KeyStat::Unknown => (200.0, true),
                    hashagg::KeyStat::Analyzed { .. } => return None,
                })
            };
            let ((n1, d1), (n2, d2)) = (nd(0)?, nd(1)?);
            let k = |ndistinct, default_ndistinct| secantus_pgplan::joincost::KeyStats {
                ndistinct,
                default_ndistinct,
                null_frac: 0.0,
                mcv: &[],
            };
            let selec = secantus_pgplan::joincost::eqjoinsel_inner(&k(n1, d1), &k(n2, d2));
            costsize::clamp_row_est(side_rows[0] * side_rows[1] * selec)
        } else {
            self.hash_join_estimate(sel)
                .or_else(|| self.join_select_hash_estimate(sel))?
                .2
                 .2
        };
        let mut groups = 1.0f64;
        for (i, (_, _, read)) in sides.iter().enumerate() {
            let keys: Vec<hashagg::KeyStat> = read
                .iter()
                .map(|f| key_stat(&tables[i], f))
                .collect::<Option<_>>()?;
            if !keys.is_empty() {
                groups *= hashagg::estimate_groups(&keys, tables[i].tuples, side_rows[i]) as f64;
            }
        }
        Some((rows, groups.min(rows).max(1.0)))
    }

    /// An inner join of three or more stored tables as a set operation's
    /// input (RP-841), every join clause a column equality (an ON's or the
    /// WHERE's) and no table analysed: `calc_joinrel_size_estimate`'s
    /// product of the scans' rows and, for each equivalence class the
    /// equalities make, one `eqjoinsel` per member past its first (the
    /// clause `generate_join_implied_equalities` adds as each member's
    /// table joins), from `get_variable_numdistinct`'s defaults. The groups
    /// are `estimate_num_groups`', as for two tables.
    fn join_chain_input_estimate(&self, sel: &secantus_pgplan::Select) -> Option<(f64, f64)> {
        use secantus_pgplan::joins::{JoinKind, JoinNode};
        use secantus_pgplan::Statement;
        let sub = sel.sub.as_ref()?;
        let Statement::JoinRows(j) = sub.plan.as_ref() else {
            return None;
        };
        if !j.where_modelled
            || j.where_filters.len() != j.where_equalities.len()
            || sel.residual.is_some() && j.where_equalities.is_empty()
        {
            return None;
        }
        // Leaves in join order: (table, leaf columns, leaf select columns).
        let mut leaves: Vec<(&JoinNode, &secantus_pgplan::Select)> = Vec::new();
        let mut equalities: Vec<(String, String)> = j.where_equalities.clone();
        fn walk<'a>(
            n: &'a JoinNode,
            leaves: &mut Vec<(&'a JoinNode, &'a secantus_pgplan::Select)>,
            eqs: &mut Vec<(String, String)>,
        ) -> Option<()> {
            match n {
                JoinNode::Leaf { plan, .. } => {
                    let Statement::Select(leaf) = plan.as_ref() else {
                        return None;
                    };
                    if !leaf.filter.is_empty()
                        || leaf.residual.is_some()
                        || leaf.sub.is_some()
                        || leaf.series.is_some()
                        || leaf.join.is_some()
                        || leaf.casts.iter().any(Option::is_some)
                    {
                        return None;
                    }
                    leaves.push((n, leaf));
                }
                JoinNode::Join {
                    kind: JoinKind::Inner,
                    left,
                    right,
                    on,
                    on_other: false,
                    on_filters,
                    equi,
                    merged,
                    expr_keys,
                    ..
                } => {
                    if !merged.is_empty()
                        || !expr_keys.is_empty()
                        || !on_filters.is_empty()
                        || (on.is_some() && equi.is_empty())
                    {
                        return None;
                    }
                    if on.is_some() {
                        eqs.extend(equi.iter().cloned());
                    }
                    walk(left, leaves, eqs)?;
                    walk(right, leaves, eqs)?;
                }
                _ => return None,
            }
            Some(())
        }
        walk(&j.tree, &mut leaves, &mut equalities)?;
        if leaves.len() < 3 || equalities.is_empty() {
            return None;
        }
        // A joined-row key's leaf and the stored field it reads.
        let stored = |key: &str| -> Option<(usize, String)> {
            leaves.iter().enumerate().find_map(|(i, (n, leaf))| {
                let JoinNode::Leaf { columns, .. } = n else {
                    return None;
                };
                let (_, f) = columns.iter().find(|(ck, _)| ck == key)?;
                Some((i, leaf.columns.iter().find(|(out, _)| out == f)?.1.clone()))
            })
        };
        let mut reads: Vec<Vec<String>> = vec![Vec::new(); leaves.len()];
        for (_, f) in &sel.columns {
            let (i, field) = stored(f)?;
            reads[i].push(field);
        }
        // Equivalence classes over (leaf, field), members in leaf order.
        let mut classes: Vec<Vec<(usize, String)>> = Vec::new();
        for (l, r) in &equalities {
            let (l, r) = (stored(l)?, stored(r)?);
            let find = |classes: &Vec<Vec<(usize, String)>>, m: &(usize, String)| {
                classes.iter().position(|c| c.contains(m))
            };
            match (find(&classes, &l), find(&classes, &r)) {
                (Some(a), Some(b)) if a == b => {}
                (Some(a), Some(b)) => {
                    let moved = classes.remove(a.max(b));
                    classes[a.min(b)].extend(moved);
                }
                (Some(a), None) => classes[a].push(r),
                (None, Some(b)) => classes[b].push(l),
                (None, None) => classes.push(vec![l, r]),
            }
        }
        let mut joined = vec![false; leaves.len()];
        for c in &mut classes {
            c.sort();
            // Two members of one table would restrict its scan.
            if c.windows(2).any(|w| w[0].0 == w[1].0) {
                return None;
            }
            for (i, _) in c.iter() {
                joined[*i] = true;
            }
        }
        if joined.iter().any(|j| !j) {
            return None;
        }
        let counted = |table: &str| {
            let counted: std::cell::OnceCell<Option<usize>> = std::cell::OnceCell::new();
            let count = || {
                *counted.get_or_init(|| {
                    self.storage
                        .count_matching(self.db(), table, &Document::new(), None)
                        .ok()
                })
            };
            self.planner_table_lazy(table, &count)
        };
        let tables: Vec<PlannerTable> = leaves
            .iter()
            .map(|(_, leaf)| counted(&leaf.table))
            .collect::<Option<_>>()?;
        if tables.iter().any(|pt| pt.analyzed.is_some()) {
            return None;
        }
        let key_stat = |pt: &PlannerTable, field: &str| -> Option<hashagg::KeyStat> {
            let c = pt.def.columns.iter().find(|c| c.field() == field)?;
            Some(if c.pg_type == "bool" {
                hashagg::KeyStat::Bool
            } else if pt.unique.iter().any(|u| u == field) {
                hashagg::KeyStat::Unique
            } else {
                hashagg::KeyStat::Unknown
            })
        };
        let nd = |(i, field): &(usize, String)| -> Option<(f64, bool)> {
            let pt = &tables[*i];
            Some(match key_stat(pt, field)? {
                hashagg::KeyStat::Unique => (costsize::clamp_row_est(pt.tuples), false),
                hashagg::KeyStat::Bool => (2.0, false),
                hashagg::KeyStat::Unknown if pt.tuples < 200.0 => {
                    (costsize::clamp_row_est(pt.tuples), true)
                }
                _ => (200.0, true),
            })
        };
        let k = |(ndistinct, default_ndistinct)| secantus_pgplan::joincost::KeyStats {
            ndistinct,
            default_ndistinct,
            null_frac: 0.0,
            mcv: &[],
        };
        let mut rows: f64 = tables.iter().map(|pt| pt.tuples).product();
        for c in &classes {
            for w in c.windows(2) {
                rows *= secantus_pgplan::joincost::eqjoinsel_inner(&k(nd(&w[0])?), &k(nd(&w[1])?));
            }
        }
        let rows = costsize::clamp_row_est(rows);
        let mut groups = 1.0f64;
        for (i, read) in reads.iter().enumerate() {
            let keys: Vec<hashagg::KeyStat> = read
                .iter()
                .map(|f| key_stat(&tables[i], f))
                .collect::<Option<_>>()?;
            if !keys.is_empty() {
                groups *=
                    hashagg::estimate_groups(&keys, tables[i].tuples, tables[i].tuples) as f64;
            }
        }
        Some((rows, groups.min(rows).max(1.0)))
    }

    /// [`Self::join_input_estimate`]'s sides of an inner join planned as
    /// joined rows: each plain scan's table, its key's stored field and
    /// the stored fields the select list reads from it.
    fn joined_rows_input_sides(
        &self,
        sel: &secantus_pgplan::Select,
    ) -> Option<[(String, String, Vec<String>); 2]> {
        use secantus_pgplan::joins::{JoinKind, JoinNode};
        use secantus_pgplan::Statement;
        let sub = sel.sub.as_ref()?;
        let Statement::JoinRows(j) = sub.plan.as_ref() else {
            return None;
        };
        let JoinNode::Join {
            kind: JoinKind::Inner,
            left,
            right,
            on,
            on_other: false,
            equi,
            merged,
            expr_keys,
            ..
        } = &j.tree
        else {
            return None;
        };
        let [(left_key, right_key)] = equi.as_slice() else {
            return None;
        };
        if !merged.is_empty() || !expr_keys.is_empty() || !j.where_modelled {
            return None;
        }
        // The join clause is an ON's or -- a comma join, `FROM a, b WHERE
        // a.k = b.k` -- the WHERE's one conjunct, that same equality,
        // which the executor re-checks above the join as the residual:
        // PostgreSQL makes an inner join's WHERE and ON quals one list
        // (`deconstruct_jointree`), so both estimate alike.
        let comma_clause = on.is_none()
            && j.where_spans_equality
            && j.where_filters.len() == 1
            && j.where_equalities.len() == 1
            && j.where_equalities.iter().all(|(l, r)| {
                (l == left_key && r == right_key) || (l == right_key && r == left_key)
            })
            && sel
                .residual
                .as_ref()
                .is_none_or(|r| is_key_equality(r, equi, 0));
        if !comma_clause
            && (on.is_none()
                || sel.residual.is_some()
                || !j.where_filters.is_empty()
                || j.where_spans_equality)
        {
            return None;
        }
        let side = |n: &JoinNode, key: &str| -> Option<(String, String, Vec<String>)> {
            let JoinNode::Leaf { plan, columns, .. } = n else {
                return None;
            };
            let Statement::Select(leaf) = plan.as_ref() else {
                return None;
            };
            if !leaf.filter.is_empty()
                || leaf.residual.is_some()
                || leaf.sub.is_some()
                || leaf.series.is_some()
                || leaf.join.is_some()
                || leaf.casts.iter().any(Option::is_some)
            {
                return None;
            }
            let stored = |k: &str| -> Option<String> {
                let (_, f) = columns.iter().find(|(ck, _)| ck == k)?;
                Some(leaf.columns.iter().find(|(out, _)| out == f)?.1.clone())
            };
            let read = sel
                .columns
                .iter()
                .filter(|(_, f)| columns.iter().any(|(ck, _)| ck == f))
                .map(|(_, f)| stored(f))
                .collect::<Option<_>>()?;
            Some((leaf.table.clone(), stored(key)?, read))
        };
        let sides = [side(left, left_key)?, side(right, right_key)?];
        (sides[0].2.len() + sides[1].2.len() == sel.columns.len()).then_some(sides)
    }
}

#[cfg(test)]
mod join_class_tests {
    use super::join_classes;
    use secantus_pgplan::joins::{ExprEquality, SEP};
    use secantus_pgplan::ColumnExpr;

    fn key(alias: &str, column: &str) -> String {
        format!("{alias}{SEP}{column}")
    }

    /// `k.a - 1`, as an expression member (its shape does not matter).
    fn expr(tag: i32) -> ColumnExpr {
        ColumnExpr::Const {
            value: bson::Bson::Int32(tag),
            result_type: "integer".into(),
        }
    }

    fn expr_key(position: usize, tag: i32, reversed: bool) -> ExprEquality {
        ExprEquality {
            left: expr(0),
            right: expr(tag),
            left_ops: Some(0),
            right_ops: Some(1),
            left_column: Some(key("e", "a")),
            right_column: None,
            position,
            reversed,
            left_strict: true,
            right_strict: true,
        }
    }

    /// `e.a = k.a - 1 and e.a = k.a`: one class of three members, joined on
    /// the column pair, `k` restricted by its expression and its column in
    /// that order (RP-1117).
    #[test]
    fn a_shared_column_joins_one_class() {
        let equi = vec![(key("e", "a"), key("k", "a"))];
        let exprs = vec![expr_key(0, 1, false)];
        let c = join_classes(&equi, &[false], &exprs).expect("a shared class");
        let [(l, r)] = c.joins[..] else {
            panic!("one join clause: {:?}", c.joins);
        };
        assert_eq!(c.members[l].column, Some(key("e", "a").as_str()));
        assert_eq!(c.members[r].column, Some(key("k", "a").as_str()));
        let [(a, b)] = c.restricts[..] else {
            panic!("one restriction: {:?}", c.restricts);
        };
        assert!(c.members[a].expr.is_some() && !c.members[a].left);
        assert_eq!(c.members[b].column, Some(key("k", "a").as_str()));
    }

    /// The clauses the other way round add `k.a` first.
    #[test]
    fn members_join_in_on_order() {
        let equi = vec![(key("e", "a"), key("k", "a"))];
        let exprs = vec![expr_key(1, 1, false)];
        let c = join_classes(&equi, &[false], &exprs).expect("a shared class");
        let [(a, b)] = c.restricts[..] else {
            panic!("one restriction: {:?}", c.restricts);
        };
        assert_eq!(c.members[a].column, Some(key("k", "a").as_str()));
        assert!(c.members[b].expr.is_some());
    }

    /// With no column pair the join clause is the first expression member;
    /// two clauses sharing nothing are left to the plain path.
    #[test]
    fn two_expressions_join_on_the_first() {
        let exprs = vec![expr_key(0, 1, false), expr_key(1, 2, false)];
        let c = join_classes(&[], &[], &exprs).expect("a shared class");
        let [(_, r)] = c.joins[..] else {
            panic!("one join clause: {:?}", c.joins);
        };
        assert_eq!(c.members[r].expr, Some(&expr(1)));
        let apart = vec![ExprEquality {
            left_column: Some(key("e", "b")),
            ..expr_key(1, 2, false)
        }];
        let equi = vec![(key("e", "a"), key("k", "a"))];
        assert!(join_classes(&equi, &[false], &apart).is_none());
    }
}

#[cfg(test)]
mod key_order_tests {
    use super::{key_order_of, JoinEstimate, JoinPick, KeyOrder, KeyedPaths};

    /// A hash join of 1000 rows, width 10, cost 27.50..45.14 (`e join k`,
    /// RP-1119): its Sort costs 94.97..97.47.
    fn hash_join() -> JoinEstimate {
        let scan = (0.0, 15.0, 1000.0, 7);
        (
            scan,
            scan,
            (27.5, 45.14, 1000.0, 10),
            JoinPick::Hash { swap: false },
            [None, None],
        )
    }

    fn keyed(keyed: Option<Option<(f64, f64)>>) -> KeyedPaths {
        KeyedPaths {
            keyed,
            ..KeyedPaths::default()
        }
    }

    /// `create_ordered_paths`: the Sort over the cheapest path where no path
    /// in the key's order comes near it; neither where one does, or where
    /// they were not all weighed (RP-1119).
    #[test]
    fn the_sort_is_kept_only_beside_dearer_keyed_paths() {
        let est = hash_join();
        let order = |paths: &KeyedPaths, nullable: bool, ascending: bool| {
            key_order_of(&est, paths, false, nullable, ascending, 0.0)
        };
        assert_eq!(order(&keyed(Some(None)), false, true), KeyOrder::Sorted);
        assert_eq!(
            order(&keyed(Some(Some((60.0, 130.0)))), false, true),
            KeyOrder::Sorted
        );
        // Within the 1.01 fuzz, or cheaper: not this plan.
        assert_eq!(
            order(&keyed(Some(Some((60.0, 98.0)))), false, true),
            KeyOrder::Unpriced
        );
        assert_eq!(order(&keyed(None), false, true), KeyOrder::Unpriced);
        // Descending, the keyed paths read from their other end: not costed.
        assert_eq!(order(&keyed(Some(None)), false, false), KeyOrder::Unpriced);
        // A LEFT join's nullable key is in no path's order.
        assert_eq!(
            key_order_of(&est, &keyed(None), true, true, false, 0.0),
            KeyOrder::Sorted
        );
    }
}

#[cfg(test)]
mod may_be_bitmap_or_tests {
    use super::may_be_bitmap_or;
    use bson::doc;

    /// An `OR` could be a BitmapOr only where every arm reads an indexed
    /// column, however deep its conjunction (RP-1244, RP-1445).
    #[test]
    fn an_or_is_a_bitmap_or_only_where_every_arm_reads_an_index() {
        let indexed = ["_id".to_string()];
        let may = |filter| may_be_bitmap_or(&filter, &indexed);
        assert_eq!(may(doc! { "_id": 5, "b": { "$ne": "x" } }), Some(false));
        let nested = |or| {
            doc! { "$and": [
                { "$and": [{ "_id": 5 }, { "b": { "$ne": "x" } }] },
                { "$and": [{ "$or": or }] },
            ] }
        };
        assert_eq!(
            may(nested(vec![doc! { "b": "y" }, doc! { "c": 1 }])),
            Some(false)
        );
        assert_eq!(
            may(nested(vec![doc! { "_id": 7 }, doc! { "b": "v5" }])),
            Some(false)
        );
        assert_eq!(
            may(nested(vec![
                doc! { "_id": 7 },
                doc! { "$and": [{ "b": "v5" }, { "_id": 9 }] }
            ])),
            Some(true)
        );
        assert_eq!(may(doc! { "$nor": [{ "_id": 7 }] }), Some(true));
        assert_eq!(may(doc! { "_id": 5, "$expr": { "$gt": ["$b", 1] } }), None);
    }
}

#[cfg(test)]
mod ne_operator_tests {
    use super::ne_operator_exists;

    /// `pg_operator` has `<>` over two integer types and over real and
    /// double precision as they are; `int4 <> numeric` coerces first.
    #[test]
    fn cross_type_not_equal_operators() {
        assert!(ne_operator_exists(23, 20)); // int48ne
        assert!(ne_operator_exists(20, 21)); // int82ne
        assert!(ne_operator_exists(700, 701)); // float48ne
        assert!(!ne_operator_exists(23, 1700));
        assert!(!ne_operator_exists(23, 25));
    }
}

#[cfg(test)]
mod unique_tests {
    use super::{hashed_distinct_estimate, sort_estimate, unique_estimate, SortGucs};

    #[test]
    fn a_unique_compares_each_sorted_row() {
        // PostgreSQL 15.19: `select distinct a from e order by a` over a Sort
        // of (64.83..67.33 rows=1000 width=4) is (64.83..69.83 rows=1000).
        let (s, t, r, w) = unique_estimate((64.83, 67.33, 1000.0, 4), 1, 1000.0);
        assert_eq!(
            (format!("{s:.2}"), format!("{t:.2}"), r, w),
            ("64.83".into(), "69.83".into(), 1000.0, 4)
        );
    }

    #[test]
    fn few_groups_are_cheaper_hashed() {
        // Ten groups of 1000 rows: the HashAggregate and a Sort of its ten
        // rows undercut the Sort of all 1000, as PostgreSQL chooses.
        let scan = (0.0, 15.0, 1000.0, 3);
        let unique = unique_estimate(sort_estimate(scan, SortGucs::new(4096)), 1, 10.0);
        let hashed = sort_estimate(hashed_distinct_estimate(scan, 1, 10.0), SortGucs::new(4096));
        assert!(hashed.1 < unique.1);
    }
}

/// A plain Aggregate's estimate over its input's (RP-321), for `n` counts:
/// Whether an index scan already in the ORDER BY's order, `(startup,
/// total)`, is the path `create_ordered_paths` keeps over `sort`, the Sort
/// of the cheapest path (RP-382): `add_path` compares their totals within
/// `STD_FUZZ_FACTOR`, a tie going to the cheaper startup.
pub(crate) fn presorted_wins((startup, total): (f64, f64), sort: Estimate) -> bool {
    const STD_FUZZ_FACTOR: f64 = 1.01;
    let (sort_startup, sort_total, _, _) = sort;
    if total * STD_FUZZ_FACTOR < sort_total {
        true
    } else if sort_total * STD_FUZZ_FACTOR < total {
        false
    } else {
        startup < sort_startup
    }
}

#[cfg(test)]
mod presorted_tests {
    use super::presorted_wins;

    /// PostgreSQL 15.19 sorts `n`'s bitmap scan (`Sort (cost=37.57..37.82)`)
    /// rather than reading `n_ab` whole in its order, and an index scan
    /// cheaper than the Sort by more than the fuzz wins (RP-382).
    #[test]
    fn the_cheaper_total_beyond_the_fuzz_keeps_its_path() {
        let sort = (37.57, 37.82, 99.0, 11);
        assert!(!presorted_wins((0.29, 211.0), sort));
        assert!(presorted_wins((0.29, 30.0), sort));
        // Within 1%: the cheaper startup.
        assert!(presorted_wins((0.29, 37.9), sort));
        assert!(!presorted_wins((40.0, 37.9), sort));
    }
}

/// PostgreSQL 15's `cost_agg` with AGG_PLAIN (`costsize.c`). Each count's
/// transition function costs one `cpu_operator_cost` per input row and
/// none has a final function; the one output row costs `cpu_tuple_cost`.
/// Each result is an int8, eight bytes wide.
pub(crate) fn count_agg_estimate(input: Estimate, n: usize) -> Estimate {
    const CPU_OPERATOR_COST: f64 = 0.0025;
    const CPU_TUPLE_COST: f64 = 0.01;
    let (_, in_total, rows, _) = input;
    let startup = in_total + CPU_OPERATOR_COST * n as f64 * rows;
    (startup, startup + CPU_TUPLE_COST, 1.0, 8 * n as i64)
}

/// A plain Aggregate's estimate over `input` (RP-420): `cost_agg`'s
/// AGG_PLAIN with `get_agg_clause_costs`' sums. Each aggregate's
/// transition function (`procost` 1) runs once a row and its final
/// function, where `pg_aggregate` names one, once at the end, both at
/// startup; the one row costs `cpu_tuple_cost`. The width is each
/// result type's `get_typavgwidth`. `None` for an aggregate
/// `agg_clause_costs` does not resolve.
pub(crate) fn plain_agg_estimate(
    input: Estimate,
    items: &[secantus_pgplan::AggItem],
) -> Option<Estimate> {
    const CPU_OPERATOR_COST: f64 = 0.0025;
    const CPU_TUPLE_COST: f64 = 0.01;
    let (calls, finals, width) = agg_clause_costs(items)?;
    let (_, in_total, rows, _) = input;
    let startup =
        in_total + CPU_OPERATOR_COST * calls as f64 * rows + CPU_OPERATOR_COST * finals as f64;
    Some((startup, startup + CPU_TUPLE_COST, 1.0, width))
}

/// `plain_agg_estimate` from `agg_clause_costs_of`' sums: each input row
/// also evaluates the aggregates' expression arguments (RP-440).
pub(crate) fn plain_agg_estimate_of(input: Estimate, clause: &AggClauseCosts) -> Estimate {
    const CPU_OPERATOR_COST: f64 = 0.0025;
    const CPU_TUPLE_COST: f64 = 0.01;
    let (_, in_total, rows, _) = input;
    let per_row = (clause.calls as f64 + f64::from(clause.arg_ops)) * CPU_OPERATOR_COST;
    let startup = in_total + per_row * rows + CPU_OPERATOR_COST * clause.finals as f64;
    (startup, startup + CPU_TUPLE_COST, 1.0, clause.width)
}

/// `get_agg_clause_costs` over `items`, as `(transition calls, final
/// calls, width)`: each distinct call's transition function (`procost` 1)
/// runs once an input row and its final function, where `pg_aggregate`
/// names one, once a group; `find_compatible_agg` shares one state, and
/// one final call, between identical calls, each still its own output
/// column of its result type's `get_typavgwidth`. `None` for an aggregate
/// whose `pg_aggregate` row is not resolved here: one over an expression,
/// a DISTINCT, a FILTER, an ORDER BY, or a function outside the list
/// below.
pub(crate) fn agg_clause_costs(items: &[secantus_pgplan::AggItem]) -> Option<(usize, usize, i64)> {
    if items.iter().any(|it| it.expr.is_some()) {
        return None;
    }
    let c = agg_clause_costs_of(items)?;
    Some((c.calls, c.finals, c.width))
}

/// `get_agg_clause_costs` over `items`, with an aggregate's argument an
/// expression `column_expr_cost` prices (RP-440): `cost_qual_eval_node`
/// of each distinct transition state's arguments is added to the
/// per-input-row cost, in operators (`arg_ops`), and the stored fields
/// those arguments read, which the scan below returns, are `reads`; a
/// bare column argument reads its field. `None` as `agg_clause_costs`
/// otherwise.
pub(crate) struct AggClauseCosts {
    pub calls: usize,
    pub finals: usize,
    pub arg_ops: u32,
    pub width: i64,
    pub reads: Vec<String>,
}

pub(crate) fn agg_clause_costs_of(items: &[secantus_pgplan::AggItem]) -> Option<AggClauseCosts> {
    use secantus_pgplan::AggFunc;
    if items.is_empty() {
        return None;
    }
    let facts = crate::catalog_facts::builtin();
    let (mut finals, mut width, mut arg_ops) = (0usize, 0i64, 0u32);
    let mut reads: Vec<String> = Vec::new();
    let mut seen: Vec<(AggFunc, Option<&str>, Option<String>)> = Vec::new();
    let mut distinct_calls = 0usize;
    for it in items {
        if it.expr2.is_some()
            || it.field2.is_some()
            || it.distinct
            || it.filter.is_some()
            || !it.order.is_empty()
        {
            return None;
        }
        let (name, args): (&str, Vec<i64>) = match it.func {
            AggFunc::CountStar => ("count", Vec::new()),
            // `count("any")`.
            AggFunc::Count => ("count", vec![2276]),
            // `string_agg(text, text)`, or `(bytea, bytea)`: the separator
            // is the call's second argument (RP-2143).
            AggFunc::StringAgg => match it.source_type.as_deref() {
                Some("bytea") => ("string_agg", vec![17, 17]),
                _ => ("string_agg", vec![25, 25]),
            },
            f => {
                let name = match f {
                    AggFunc::Sum => "sum",
                    AggFunc::Avg => "avg",
                    AggFunc::Min => "min",
                    AggFunc::Max => "max",
                    AggFunc::BoolAnd => "bool_and",
                    AggFunc::BoolOr => "bool_or",
                    _ => return None,
                };
                let ty = secantus_pgplan::pgtypes::oid_of_name(it.source_type.as_deref()?)?;
                (name, vec![ty])
            }
        };
        let oid = facts.procs_by_name.get(name)?.iter().copied().find(|o| {
            facts
                .procs
                .get(o)
                .is_some_and(|p| p.kind == 'a' && p.args == args)
        })?;
        let (_, fin, _) = facts.aggregates.get(&oid).copied()?;
        // An expression's hidden slot is the item's own, so identical
        // calls are matched by the expression, its locations erased.
        let (ops, read) = match &it.expr {
            Some(e) => {
                let (ops, read) = column_expr_cost(e)?;
                (ops, read)
            }
            None => (0, it.field.iter().cloned().collect()),
        };
        let call = match &it.expr {
            Some(secantus_pgplan::ColumnExpr::Row { expr, fields, .. }) => (
                it.func,
                None,
                Some(format!("{}|{fields:?}", secantus_pgplan::node_print(expr))),
            ),
            Some(_) => return None,
            // Calls that differ by separator are two (RP-2143).
            None if it.func == AggFunc::StringAgg => {
                (it.func, it.field.as_deref(), Some(format!("{:?}", it.sep)))
            }
            None => (it.func, it.field.as_deref(), None),
        };
        if !seen.contains(&call) {
            seen.push(call);
            distinct_calls += 1;
            arg_ops += ops;
            if fin != 0 {
                finals += 1;
            }
        }
        for f in read {
            if !reads.contains(&f) {
                reads.push(f);
            }
        }
        width += type_width(&secantus_pgplan::aggregate_item_type(it), -1);
    }
    Some(AggClauseCosts {
        calls: distinct_calls,
        finals,
        arg_ops,
        width,
        reads,
    })
}

/// A HashAggregate's estimate for a GROUP BY of `ncols` keys with `n`
/// counts (RP-322): PostgreSQL 15's `cost_agg` with AGG_HASHED
/// (`costsize.c`), over its input's estimate. Every input row hashes each
/// key (one `cpu_operator_cost` a column) and runs each count's transition
/// function (one more); each of the `groups` output rows costs
/// `cpu_tuple_cost`, and a count has no final function. `width` is the
/// projected keys' width; each count adds an int8. The hash table's
/// spilling past `hash_mem` is not priced: the caller prices no plan with
/// that many groups.
pub(crate) fn hashed_count_agg_estimate(
    input: Estimate,
    ncols: usize,
    (calls, finals, agg_width): (usize, usize, i64),
    groups: f64,
    width: i64,
) -> Estimate {
    let (startup, total) = secantus_pgplan::costsize::hashed_grouping_cost(
        input.1,
        input.2,
        groups,
        ncols,
        Some(secantus_pgplan::costsize::AggCosts::simple(calls, finals)),
    );
    (startup, total, groups, width + agg_width)
}

#[cfg(test)]
mod hashed_agg_tests {
    use super::hashed_count_agg_estimate;

    #[test]
    fn a_grouped_count_hashes_each_input_row() {
        // PostgreSQL 15.19: `select b, count(*) from e group by b` over a
        // Seq Scan of (0.00..15.00 rows=1000 width=3), ten groups, is
        // (20.00..20.10 rows=10 width=11).
        let (s, t, r, w) = hashed_count_agg_estimate((0.0, 15.0, 1000.0, 3), 1, (1, 0, 8), 10.0, 3);
        assert_eq!(
            (format!("{s:.2}"), format!("{t:.2}"), r, w),
            ("20.00".into(), "20.10".into(), 10.0, 11)
        );
    }
}

/// A `generate_series` Function Scan's estimate (RP-327): PostgreSQL 15's
/// `cost_functionscan` (`costsize.c`). The row count is the support
/// function's (`generate_series_int4_support` / `_int8_support`, which
/// answer for constant arguments): `floor((stop - start) / step) + 1`, none
/// when that is negative, clamped to at least one row
/// (`expression_returns_set_rows`; PostgreSQL 15.19 prints `rows=1` for
/// `generate_series(5, 1)`). The function call's own
/// cost (`procost` 1, one `cpu_operator_cost`) is paid at startup; each row
/// then costs `cpu_tuple_cost`. Each of `columns` output entries is the
/// series' type wide: four bytes for int4, eight for int8.
pub(crate) fn series_scan_estimate(series: &secantus_pgplan::Series, columns: usize) -> Estimate {
    const CPU_OPERATOR_COST: f64 = 0.0025;
    let nsteps = ((series.stop as f64 - series.start as f64) / series.step as f64).floor() + 1.0;
    let rows = nsteps.max(0.0);
    // clamp_row_est
    let rows = if rows <= 1.0 { 1.0 } else { rows.round() };
    // A pseudoconstant qual's cost too, once (RP-2138).
    let startup = CPU_OPERATOR_COST + EXPLAIN_GATING_COST.with(std::cell::Cell::get);
    let width = if series.int8 { 8 } else { 4 } * columns as i64;
    (
        startup,
        startup + costsize::CPU_TUPLE_COST * rows,
        rows,
        width,
    )
}

/// A FROM-less select's one set-returning call (RP-1777): the one-row
/// Result's estimate and the ProjectSet's over it, as PostgreSQL 15's
/// `create_set_projection_path` prices it. The Result is `cpu_tuple_cost`;
/// the ProjectSet returns its input's rows times the call's (`rows`,
/// `expression_returns_set_rows`), each input row paying `cpu_tuple_cost`
/// and the call's `procost` (1 for `generate_series` and `unnest`) times
/// `cpu_operator_cost`, and each row past the input's half a
/// `cpu_tuple_cost`. Its constant arguments cost nothing.
pub(crate) fn project_set_result_estimate(rows: f64, width: i64) -> (Estimate, Estimate) {
    const CPU_OPERATOR_COST: f64 = 0.0025;
    let input_rows = 1.0;
    let result = (0.0, costsize::CPU_TUPLE_COST, input_rows, 0);
    let total = result.1
        + (costsize::CPU_TUPLE_COST + CPU_OPERATOR_COST) * input_rows
        + (rows - input_rows) * costsize::CPU_TUPLE_COST / 2.0;
    (result, (0.0, total, rows, width))
}

/// [`series_scan_estimate`] of a select list of the series' column and
/// constants (RP-1751): a constant costs nothing per row
/// (`cost_qual_eval` of a `Const`) and is its type's width
/// (`set_pathtarget_cost_width`). `None` for any other entry.
pub(crate) fn series_target_estimate(
    sel: &secantus_pgplan::Select,
    series: &secantus_pgplan::Series,
) -> Option<Estimate> {
    let (mut plain, mut consts) = (0, 0);
    for (i, (_, field)) in sel.columns.iter().enumerate() {
        match sel.casts.get(i).and_then(Option::as_ref) {
            None if *field == series.column => plain += 1,
            Some(e) => consts += const_entry_width(e)?,
            None => return None,
        }
    }
    let (startup, total, rows, width) = series_scan_estimate(series, plain);
    Some((startup, total, rows, width + consts))
}

/// `cost_functionscan` of a `generate_series` scan with a Filter (RP-847):
/// every row the series yields pays `cpu_tuple_cost` and the quals, and
/// the estimate is the rows times their selectivity. The scan returns its
/// one column, which the Filter reads.
pub(crate) fn filtered_series_scan_estimate(
    series: &secantus_pgplan::Series,
    qual: &secantus_pgplan::SeriesQual,
) -> Estimate {
    const CPU_OPERATOR_COST: f64 = 0.0025;
    let (startup, _, rows, width) = series_scan_estimate(series, 1);
    let per_row = costsize::CPU_TUPLE_COST + CPU_OPERATOR_COST * f64::from(qual.ops);
    (
        startup,
        startup + per_row * rows,
        clamp_rows(rows * qual.selectivity(rows)),
        width,
    )
}

#[cfg(test)]
mod series_tests {
    use super::series_scan_estimate;

    fn series(start: i64, stop: i64, step: i64, int8: bool) -> secantus_pgplan::Series {
        secantus_pgplan::Series {
            start,
            stop,
            step,
            column: "generate_series".into(),
            int8,
        }
    }

    fn shown(e: super::Estimate) -> (String, String, f64, i64) {
        (format!("{:.2}", e.0), format!("{:.2}", e.1), e.2, e.3)
    }

    #[test]
    fn ten_steps_are_ten_rows() {
        // PostgreSQL 15.19: `select * from generate_series(1, 10)` is
        // (cost=0.00..0.10 rows=10 width=4).
        assert_eq!(
            shown(series_scan_estimate(&series(1, 10, 1, false), 1)),
            ("0.00".into(), "0.10".into(), 10.0, 4)
        );
    }

    #[test]
    fn an_empty_series_is_one_row_and_a_bigint_is_eight_bytes() {
        // PostgreSQL 15.19: `generate_series(5, 1)` is (0.00..0.01 rows=1
        // width=4) and `generate_series(1::int8, 300)` (0.00..3.00 rows=300
        // width=8).
        assert_eq!(
            shown(series_scan_estimate(&series(5, 1, 1, false), 1)),
            ("0.00".into(), "0.01".into(), 1.0, 4)
        );
        assert_eq!(
            shown(series_scan_estimate(&series(1, 300, 1, true), 1)),
            ("0.00".into(), "3.00".into(), 300.0, 8)
        );
    }

    #[test]
    fn a_from_less_call_is_a_project_set_over_a_result() {
        // A private PostgreSQL 15.20 cluster (RP-1777): `select
        // generate_series(1::int8, 300)` is ProjectSet (0.00..1.52 rows=300
        // width=8) over Result (0.00..0.01 rows=1 width=0), and
        // `generate_series(5, 1)` ProjectSet (0.00..0.02 rows=1 width=4).
        let at = |s: &secantus_pgplan::Series| {
            let (_, _, rows, width) = series_scan_estimate(s, 1);
            let (result, set) = super::project_set_result_estimate(rows, width);
            (shown(result), shown(set))
        };
        let result = ("0.00".to_string(), "0.01".to_string(), 1.0, 0);
        assert_eq!(
            at(&series(1, 300, 1, true)),
            (result.clone(), ("0.00".into(), "1.52".into(), 300.0, 8))
        );
        assert_eq!(
            at(&series(5, 1, 1, false)),
            (result, ("0.00".into(), "0.02".into(), 1.0, 4))
        );
    }
}

#[cfg(test)]
mod agg_tests {
    use super::count_agg_estimate;

    #[test]
    fn a_count_prices_one_transition_per_input_row() {
        // PostgreSQL 15.19: `select count(*) from e` over a Seq Scan of
        // (0.00..15.00 rows=1000 width=0) is (17.50..17.51 rows=1 width=8).
        let (s, t, r, w) = count_agg_estimate((0.0, 15.0, 1000.0, 0), 1);
        assert_eq!(
            (format!("{s:.2}"), format!("{t:.2}"), r, w),
            ("17.50".into(), "17.51".into(), 1.0, 8)
        );
    }
}

/// A WindowAgg's estimate over its input's (RP-323), for `n`
/// argument-less ranking functions (`row_number`, `rank`, `dense_rank`)
/// over an empty window: PostgreSQL 15's `cost_windowagg` (`costsize.c`).
/// Each function costs its `procost` (1) times `cpu_operator_cost` per
/// input row, there are no partition or order columns to compare, and
/// each row passed up costs `cpu_tuple_cost`; the startup is the input's.
/// The rows are the input's, each wider by the functions' int8 results.
///
/// `key_cols` is the window's partition plus order columns (RP-347), each
/// compared once per input row at `cpu_operator_cost`.
///
/// `results` is each window function's result type (RP-351): every
/// built-in window function and aggregate has `procost` 1, and an argument
/// that is a plain column is a `Var`, which costs nothing to evaluate; each
/// result widens the row by its type's `get_typavgwidth`.
///
/// `arg_ops` is the operators the functions' arguments and FILTER clauses
/// evaluate per row, together (RP-352): `cost_windowagg` adds each one's
/// `cost_qual_eval_node` to the function's per-row cost.
pub(crate) fn window_agg_estimate(
    input: Estimate,
    results: &[&str],
    arg_ops: u32,
    key_cols: usize,
) -> Estimate {
    const CPU_OPERATOR_COST: f64 = 0.0025;
    const CPU_TUPLE_COST: f64 = 0.01;
    let (startup, in_total, rows, width) = input;
    let n = results.len();
    let total = in_total
        + CPU_OPERATOR_COST * (n as f64 + f64::from(arg_ops)) * rows
        + CPU_OPERATOR_COST * key_cols as f64 * rows
        + CPU_TUPLE_COST * rows;
    let widened: i64 = results.iter().map(|t| type_width(t, -1)).sum();
    (startup, total, rows, width + widened)
}

#[cfg(test)]
mod window_tests {
    use super::window_agg_estimate;

    #[test]
    fn a_filter_clause_costs_its_operators_per_row() {
        // PostgreSQL 15.19: `select a, sum(a) filter (where a > 5) over ()
        // from e` over a Seq Scan of (0.00..15.00 rows=1000 width=4) is
        // (0.00..30.00 rows=1000 width=12): the `>` is one more
        // `cpu_operator_cost` a row (RP-352).
        let (s, t, r, w) = window_agg_estimate((0.0, 15.0, 1000.0, 4), &["int8"], 1, 0);
        assert_eq!(
            (format!("{s:.2}"), format!("{t:.2}"), r, w),
            ("0.00".into(), "30.00".into(), 1000.0, 12)
        );
    }

    #[test]
    fn a_lag_widens_the_row_by_its_argument_type() {
        // PostgreSQL 15.19: `select a, lag(a) over (order by a) from e`
        // over a Sort of (64.83..67.33 rows=1000 width=4) is
        // (64.83..82.33 rows=1000 width=8): lag's result is int4 (RP-351).
        let (s, t, r, w) = window_agg_estimate((64.83, 67.33, 1000.0, 4), &["int4"], 0, 1);
        assert_eq!(
            (format!("{s:.2}"), format!("{t:.2}"), r, w),
            ("64.83".into(), "82.33".into(), 1000.0, 8)
        );
    }

    #[test]
    fn an_ordered_window_compares_its_key_once_per_row() {
        // PostgreSQL 15.19: `select a, row_number() over (order by a) from e`
        // over a Sort of (64.83..67.33 rows=1000 width=4) is
        // (64.83..82.33 rows=1000 width=12) (RP-347).
        let (s, t, r, w) = window_agg_estimate((64.83, 67.33, 1000.0, 4), &["int8"], 0, 1);
        assert_eq!(
            (format!("{s:.2}"), format!("{t:.2}"), r, w),
            ("64.83".into(), "82.33".into(), 1000.0, 12)
        );
    }

    #[test]
    fn a_row_number_prices_one_call_and_one_tuple_per_row() {
        // PostgreSQL 15.19: `select a, row_number() over () from e` over a
        // Seq Scan of (0.00..15.00 rows=1000 width=4) is
        // (0.00..27.50 rows=1000 width=12).
        let (s, t, r, w) = window_agg_estimate((0.0, 15.0, 1000.0, 4), &["int8"], 0, 0);
        assert_eq!(
            (format!("{s:.2}"), format!("{t:.2}"), r, w),
            ("0.00".into(), "27.50".into(), 1000.0, 12)
        );
    }
}

#[cfg(test)]
mod sort_tests {
    use super::{sort_estimate, SortGucs};

    #[test]
    fn a_sort_prices_its_comparisons_over_the_whole_input() {
        // PostgreSQL 15.19: `select * from e order by b` over a Seq Scan of
        // (0.00..15.00 rows=1000 width=7) is (64.83..67.33).
        let (s, t, r, w) = sort_estimate((0.0, 15.0, 1000.0, 7), SortGucs::new(4096));
        assert_eq!(
            (format!("{s:.2}"), format!("{t:.2}"), r, w),
            ("64.83".into(), "67.33".into(), 1000.0, 7)
        );
    }

    #[test]
    fn a_sort_past_work_mem_prices_its_merge_pages() {
        // PostgreSQL 15.19, `work_mem = 4MB`: 200000 rows of width 7 over a
        // Seq Scan of (0.00..2885.00) is (23231.64..23731.64); with 8MB it
        // sorts in memory, (20494.64..20994.64).
        let (s, t, _, _) = sort_estimate((0.0, 2885.0, 200000.0, 7), SortGucs::new(4096));
        assert_eq!(
            (format!("{s:.2}"), format!("{t:.2}")),
            ("23231.64".into(), "23731.64".into())
        );
        let (s, t, _, _) = sort_estimate((0.0, 2885.0, 200000.0, 7), SortGucs::new(8192));
        assert_eq!(
            (format!("{s:.2}"), format!("{t:.2}")),
            ("20494.64".into(), "20994.64".into())
        );
    }

    #[test]
    fn a_sort_of_one_row_counts_two() {
        // `cost_tuplesort` sorts at least two tuples; the rows stay one.
        let (s, t, r, _) = sort_estimate((0.0, 1.0, 1.0, 4), SortGucs::new(4096));
        assert!((s - 1.01).abs() < 1e-9 && (t - 1.015).abs() < 1e-9 && r == 1.0);
    }

    #[test]
    fn a_sort_under_enable_sort_off_adds_the_disable_cost() {
        // PostgreSQL 15.20, `set enable_sort = off`: `select * from e order
        // by a` over a Seq Scan of (0.00..15.00 rows=1000 width=7) is
        // (10000000064.83..10000000067.33), `cost_sort` adding
        // `disable_cost` to the startup (RP-1315).
        let off = SortGucs {
            work_mem_kb: 4096,
            enabled: false,
        };
        let (s, t, r, _) = sort_estimate((0.0, 15.0, 1000.0, 7), off);
        assert_eq!(
            (format!("{s:.2}"), format!("{t:.2}"), r),
            ("10000000064.83".into(), "10000000067.33".into(), 1000.0)
        );
        // And `secantus_pgplan::joincost`'s, above a join, the same.
        let (s, t) = secantus_pgplan::joincost::cost_sort_disabled(
            15.0,
            1000.0,
            7,
            None,
            off.disable_cost(),
        );
        assert_eq!(
            (format!("{s:.2}"), format!("{t:.2}")),
            ("10000000064.83".into(), "10000000067.33".into())
        );
    }
}

#[cfg(test)]
mod limit_tests {
    use super::limit_estimate;

    #[test]
    fn a_limit_prices_its_share_of_the_input() {
        // PostgreSQL 15.19: `select * from e limit 5` over a Seq Scan of
        // (0.00..15.00 rows=1000 width=7) is (0.00..0.07 rows=5 width=7).
        let (s, t, r, w) = limit_estimate((0.0, 15.0, 1000.0, 7), 0, 5);
        assert_eq!(
            (format!("{s:.2}"), format!("{t:.2}"), r, w),
            ("0.00".into(), "0.07".into(), 5.0, 7)
        );
        // `offset 100 limit 5`: (1.50..1.57 rows=5).
        let (s, t, r, _) = limit_estimate((0.0, 15.0, 1000.0, 7), 100, 5);
        assert_eq!(
            (format!("{s:.2}"), format!("{t:.2}"), r),
            ("1.50".into(), "1.57".into(), 5.0)
        );
        // A limit past the input keeps the input's rows.
        let (_, t, r, _) = limit_estimate((0.0, 15.0, 1000.0, 7), 0, 5000);
        assert_eq!((t, r), (15.0, 1000.0));
    }
}

/// The built-in operators whose every PostgreSQL 15 implementation over
/// the built-in types is a function of `procost` 1 (`pg_proc.dat`): one
/// `cpu_operator_cost` per evaluation.
const UNIT_COST_OPERATORS: &[&str] = &[
    "+", "-", "*", "/", "%", "||", "=", "<>", "<", ">", "<=", ">=", "<->", "<#>", "<=>",
];

/// `cost_qual_eval_node`'s per-row cost, in operators, of a select-list
/// expression over one row (RP-333): each operator one `cpu_operator_cost`
/// (its function's `procost`), a column, a constant or a parameter free. A
/// subtree reading no column is folded to a constant by
/// `eval_const_expressions` and costs nothing, as does a literal's cast
/// (RP-1751). `None` for any node not modelled here: any other cast (a
/// relabelling, a cast function or an I/O conversion, priced
/// differently), a function call, an operator not known to cost one.
fn row_expr_ops(n: &pg_query::protobuf::Node, nparams: usize) -> Option<(u32, bool)> {
    expr_ops(n, nparams, false).map(|(o, r)| (o as u32, r))
}

/// `row_expr_ops`, in `cpu_operator_cost` units, with `calls` also pricing
/// a plain call of a built-in at its `procost` (`cost_qual_eval` of a
/// FuncExpr), as a sort key's is (RP-1036).
fn expr_ops(n: &pg_query::protobuf::Node, nparams: usize, calls: bool) -> Option<(f64, bool)> {
    use pg_query::protobuf::node::Node as N;
    match n.node.as_ref()? {
        N::FuncCall(f) if calls => {
            let procost = secantus_pgplan::joins::plain_call_procost(f)?;
            let (mut ops, mut reads) = (0.0, false);
            for a in &f.args {
                let (o, r) = expr_ops(a, nparams, calls)?;
                ops += o;
                reads |= r;
            }
            Some((if reads { ops + procost } else { 0.0 }, reads))
        }
        N::AConst(_) => Some((0.0, false)),
        // A COLLATE is a RelabelType, or a constant's collation: nothing of
        // its own (RP-1971).
        N::CollateClause(c) => expr_ops(c.arg.as_deref()?, nparams, calls),
        // An InitPlan's output parameter costs nothing to read, and is not
        // a constant `eval_const_expressions` folds: an operator over it
        // is evaluated for every row, as one over a column is (RP-1332).
        N::TypeCast(_) if secantus_pgplan::init_plan_param(n).is_some() => Some((0.0, true)),
        N::ParamRef(p) => Some((0.0, usize::try_from(p.number).ok()? > nparams)),
        // A literal's cast is a constant: an unknown literal's is typed by
        // the parser itself, and a built-in type's literal cast to another
        // is folded by `eval_const_expressions` (`1::int4`, RP-1751). A
        // cast of anything else may run a non-immutable function, which is
        // not folded, and is not priced here.
        N::TypeCast(tc)
            if matches!(
                tc.arg.as_deref().and_then(|a| a.node.as_ref()),
                Some(N::AConst(_))
            ) =>
        {
            Some((0.0, false))
        }
        N::AExpr(e) if e.kind == pg_query::protobuf::AExprKind::AexprOp as i32 => {
            let op = match e.name.last()?.node.as_ref()? {
                N::String(s) => s.sval.as_str(),
                _ => return None,
            };
            if !UNIT_COST_OPERATORS.contains(&op) {
                return None;
            }
            let (mut ops, mut reads) = (0.0, false);
            for side in [e.lexpr.as_deref(), e.rexpr.as_deref()]
                .into_iter()
                .flatten()
            {
                let (o, r) = expr_ops(side, nparams, calls)?;
                ops += o;
                reads |= r;
            }
            Some((if reads { ops + 1.0 } else { 0.0 }, reads))
        }
        _ => None,
    }
}

/// The stored fields a row expression reads: the `ParamRef`s past the
/// statement's parameters, which `row_column_expr` binds to `fields`. Walks
/// only the nodes `row_expr_ops` prices.
fn row_expr_reads(
    n: &pg_query::protobuf::Node,
    nparams: usize,
    fields: &[secantus_pgplan::RowField],
    out: &mut Vec<String>,
) -> Option<()> {
    use pg_query::protobuf::node::Node as N;
    match n.node.as_ref()? {
        N::AConst(_) => Some(()),
        N::ParamRef(p) => {
            let i = usize::try_from(p.number).ok()?;
            if i > nparams {
                let (_, field, _) = fields.get(i - nparams - 1)?;
                if !out.contains(field) {
                    out.push(field.clone());
                }
            }
            Some(())
        }
        N::AExpr(e) => {
            for side in [e.lexpr.as_deref(), e.rexpr.as_deref()]
                .into_iter()
                .flatten()
            {
                row_expr_reads(side, nparams, fields, out)?;
            }
            Some(())
        }
        _ => None,
    }
}

/// `cost_qual_eval_node`'s per-row cost, in operators, of an expression a
/// window function evaluates per input row -- its argument or its FILTER
/// (RP-352) -- and the stored fields it reads, which the scan below the
/// WindowAgg returns. `None` for an expression not priced here (see
/// `row_expr_ops`), or one over a type not built in.
pub(crate) fn column_expr_cost(e: &secantus_pgplan::ColumnExpr) -> Option<(u32, Vec<String>)> {
    let secantus_pgplan::ColumnExpr::Row {
        expr,
        fields,
        params,
        result_type,
        ..
    } = e
    else {
        return None;
    };
    let mut read = Vec::new();
    row_expr_reads(expr, params.len(), fields, &mut read)?;
    let builtin = |t: &str| secantus_pgplan::pgtypes::oid_of_name(t).is_some_and(|oid| oid < 10000);
    if !builtin(result_type)
        || read
            .iter()
            .any(|r| !fields.iter().any(|(_, f, t)| f == r && builtin(t)))
    {
        return None;
    }
    let (ops, _) = row_expr_ops(expr, params.len())?;
    Some((ops, read))
}

/// The stored field behind the output column `name` of a FROM subquery
/// `sel`: a primary key `a` is stored as `_id` (RP-440).
fn stored_field(sel: &secantus_pgplan::Select, name: &str) -> Option<String> {
    sel.columns
        .iter()
        .find(|(out, _)| out == name)
        .map(|(_, field)| field.clone())
}

/// [`stored_field`] of each of `names`.
fn stored_fields(sel: &secantus_pgplan::Select, names: &[String]) -> Option<Vec<String>> {
    names.iter().map(|n| stored_field(sel, n)).collect()
}

/// A select list's cost and width beside its plain columns (RP-333):
/// `(per-row cost, width)` of its computed entries, as
/// `set_pathtarget_cost_width` sets them -- an expression's width is its
/// type's `get_typavgwidth` -- and the plain columns' stored fields, whose
/// widths the scan measures. `None` where an entry is not priced.
/// The stored fields a computed select list reads (RP-378): an index-only
/// scan's index must hold them too.
pub(crate) fn computed_reads(sel: &secantus_pgplan::Select) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for c in sel.casts.iter().flatten() {
        if let secantus_pgplan::ColumnExpr::Row { fields, .. } = c {
            for (_, f, _) in fields {
                if !out.contains(f) {
                    out.push(f.clone());
                }
            }
        }
    }
    out
}

/// A select list of plain columns and constants (RP-1751): the constants'
/// width, each its type's (`set_pathtarget_cost_width`; a `Const` costs
/// nothing per row), and the columns' stored fields. `None` for any
/// other computed entry.
pub(crate) fn const_target(sel: &secantus_pgplan::Select) -> Option<(i64, Vec<String>)> {
    let (mut width, mut fields) = (0, Vec::new());
    for (i, (_, field)) in sel.columns.iter().enumerate() {
        match sel.casts.get(i).and_then(Option::as_ref) {
            None => fields.push(field.clone()),
            Some(e) => width += const_entry_width(e)?,
        }
    }
    Some((width, fields))
}

/// The width of a select-list entry that reads nothing of the row and
/// costs nothing per row (RP-1751): a literal, an expression of built-in
/// type over constants alone (`1::int4`), which `eval_const_expressions`
/// folds to one, or an InitPlan's output parameter, which is read per row
/// for nothing (`cost_qual_eval` of a `Param`). Its type's width
/// (`set_pathtarget_cost_width`). `None` for any other entry, an operator
/// over an InitPlan's output among them.
pub(crate) fn const_entry_width(e: &secantus_pgplan::ColumnExpr) -> Option<i64> {
    match e {
        secantus_pgplan::ColumnExpr::Const { result_type, .. } => Some(type_width(result_type, -1)),
        secantus_pgplan::ColumnExpr::Row {
            expr,
            fields,
            params,
            result_type,
            ..
        } if fields.is_empty()
            && secantus_pgplan::pgtypes::oid_of_name(result_type)
                .is_some_and(|oid| oid < 10000) =>
        {
            let (ops, _) = expr_ops(expr, params.len(), true)?;
            (ops == 0.0).then(|| type_width(result_type, -1))
        }
        _ => None,
    }
}

pub(crate) fn target_cost(sel: &secantus_pgplan::Select) -> Option<(f64, i64, Vec<String>)> {
    use secantus_pgplan::ColumnExpr;
    let (mut cost, mut width, mut fields) = (0.0, 0, Vec::new());
    // The select list, then each resjunk entry a dropped pseudoconstant
    // ORDER BY key still is (`Select::junk_keys`, RP-2061): the scan
    // computes it, and its width counts.
    let entries = sel
        .columns
        .iter()
        .enumerate()
        .map(|(i, (_, field))| (sel.casts.get(i).and_then(Option::as_ref), field.as_str()))
        .chain(sel.junk_keys.iter().map(|e| (Some(e), "")));
    for (entry, field) in entries {
        let field = field.to_string();
        match entry {
            None => fields.push(field.clone()),
            Some(ColumnExpr::Const { result_type, .. }) => {
                width += type_width(result_type, -1);
            }
            // A cast that comes back to the column's own type through
            // RelabelTypes alone is the column (`b::text` over text,
            // `applyRelabelType`), its width its statistics' (RP-1933).
            Some(e @ ColumnExpr::Row { .. }) if noop_cast_entry(e) => fields.push(field.clone()),
            Some(e @ ColumnExpr::Row { .. }) => {
                let (c, w) = row_entry_cost(e)?;
                cost += c;
                width += w;
            }
            // A call over the column among constants (RP-1036): its
            // `procost`, as `cost_qual_eval` charges a FuncExpr.
            Some(ColumnExpr::Call {
                name,
                args,
                result_type,
            }) => {
                if secantus_pgplan::pgtypes::oid_of_name(result_type).is_none_or(|oid| oid >= 10000)
                {
                    return None;
                }
                let procost = secantus_pgplan::joins::column_call_procost(name, args.len())?;
                if procost > 10.0 {
                    return None;
                }
                cost += procost * costsize::CPU_OPERATOR_COST;
                width += type_width(result_type, -1);
            }
            // A chain of casts over the column (`a::text::int4`, RP-1933).
            Some(ColumnExpr::Casts {
                source: Some(source),
                chain,
            }) => {
                let c = cast_chain(source, chain)?;
                if c.noop {
                    fields.push(field.clone());
                } else {
                    cost += c.ops * costsize::CPU_OPERATOR_COST;
                    width += type_width(&c.pg_type, c.typmod);
                }
            }
            Some(_) => return None,
        }
    }
    fields.extend(junk_key_fields(sel));
    Some((cost, width, fields))
}

/// The stored field of each ORDER BY key that is a resjunk entry of its
/// own over a column (`OrderKey::junk`): the scan's target list holds it
/// again, and its width counts again (`set_pathtarget_cost_width`, RP-1971).
pub(crate) fn junk_key_fields(sel: &secantus_pgplan::Select) -> Vec<String> {
    sel.order
        .iter()
        .filter(|k| k.junk)
        .map(|k| k.field.clone())
        .collect()
}

/// What a chain of casts over a column of declared type `source` costs
/// `cost_qual_eval` per row, and what it yields.
pub(crate) struct CastChain {
    /// Each cast a cast function's `procost` or a CoerceViaIO's output and
    /// input functions (1 each), a binary-coercible one a RelabelType that
    /// costs nothing, and a type modifier its length-coercion function
    /// (`coerce_type_typmod`) unless the value already has it.
    pub(crate) ops: f64,
    /// The last cast's type and modifier.
    pub(crate) pg_type: String,
    pub(crate) typmod: i32,
    /// The chain comes back to the column's own type and modifier through
    /// RelabelTypes alone, which `applyRelabelType` strips: the entry is
    /// the column itself.
    pub(crate) noop: bool,
}

pub(crate) fn cast_chain(source: &str, chain: &[String]) -> Option<CastChain> {
    let oid = |t: &str| secantus_pgplan::pgtypes::oid_of_name(t).filter(|&oid| oid < 10000);
    let (mut ty, mut typmod) = secantus_pgplan::declared_type_and_typmod(source)?;
    let from = (ty.clone(), typmod);
    let mut ops = 0usize;
    for t in chain {
        let (to, to_mod) = secantus_pgplan::declared_type_and_typmod(t)?;
        let (a, b) = (oid(&ty)?, oid(&to)?);
        ops += secantus_pgplan::pg_casts::coercion_cost(a, b)?;
        if to_mod >= 0 && !(a == b && typmod == to_mod) {
            ops += secantus_pgplan::pg_casts::length_coercion_cost(b);
        }
        (ty, typmod) = (to, to_mod);
    }
    Some(CastChain {
        ops: ops as f64,
        noop: ops == 0 && (ty.as_str(), typmod) == (from.0.as_str(), from.1),
        pg_type: ty,
        typmod,
    })
}

/// What a GROUP BY's keys bring to its estimate (RP-440, RP-1310).
pub(crate) struct GroupKeyParts {
    /// Each bare key's stored field, in the keys' order.
    pub(crate) plain: Vec<String>,
    /// The stored columns the groups are counted over: `estimate_num_groups`
    /// counts an expression key's groups by the columns it reads.
    pub(crate) vars: Vec<String>,
    /// The expression keys' per-row cost: `make_group_input_target` leaves
    /// each whole in the scan's target list, which computes it per output
    /// row (`cost_seqscan`'s `pathtarget` cost), and the aggregate's output
    /// target prices it again once a group.
    pub(crate) cost: f64,
    /// The expression keys' width: the scan returns each one's value rather
    /// than the columns it reads.
    pub(crate) width: i64,
}

/// [`GroupKeyParts`] of `keys`, `stored` naming the stored field behind a
/// bare key's field or an expression's column. `None` where a key is not
/// priced: an expression not over built-in types ([`row_entry_cost`]), or
/// one that reads no column.
pub(crate) fn group_key_parts(
    keys: &[secantus_pgplan::GroupKey],
    stored: impl Fn(&str) -> Option<String>,
) -> Option<GroupKeyParts> {
    let mut parts = GroupKeyParts {
        plain: Vec::new(),
        vars: Vec::new(),
        cost: 0.0,
        width: 0,
    };
    for k in keys {
        match &k.expr {
            None => {
                let field = stored(&k.field)?;
                if !parts.vars.contains(&field) {
                    parts.vars.push(field.clone());
                }
                parts.plain.push(field);
            }
            Some(e @ secantus_pgplan::ColumnExpr::Row { fields, .. }) if !fields.is_empty() => {
                let (cost, width) = row_entry_cost(e)?;
                parts.cost += cost;
                parts.width += width;
                for (_, f, _) in fields {
                    let f = stored(f)?;
                    if !parts.vars.contains(&f) {
                        parts.vars.push(f);
                    }
                }
            }
            Some(_) => return None,
        }
    }
    Some(parts)
}

/// Whether a grouped select list is its keys and aggregates alone, each
/// aggregate once and each key at most once (RP-1310). A key left out of
/// the select list is a resjunk entry of the aggregate's target list,
/// which PostgreSQL prices and measures as though projected; a key
/// projected twice is not modelled (its second entry is not a group key,
/// so `make_group_input_target` hands the scan the columns it reads).
pub(crate) fn grouped_select_is_plain(agg: &secantus_pgplan::Aggregate) -> bool {
    use secantus_pgplan::OutputCol;
    let count = |c: OutputCol| agg.select.iter().filter(|(_, s)| *s == c).count();
    agg.select
        .iter()
        .all(|(_, c)| matches!(c, OutputCol::Group(_) | OutputCol::Agg(_)))
        && (0..agg.group_by.len()).all(|i| count(OutputCol::Group(i)) <= 1)
        && (0..agg.items.len()).all(|i| {
            // An aggregate only a HAVING names is computed, not output
            // (RP-1566).
            count(OutputCol::Agg(i)) == 1 || (agg.having.is_some() && count(OutputCol::Agg(i)) == 0)
        })
}

/// The width of the aggregates `agg`'s select list outputs (RP-1566): one
/// only its HAVING names is computed by the Agg and no column of its
/// output. `None` where an aggregate is not priced.
pub(crate) fn output_agg_width(agg: &secantus_pgplan::Aggregate) -> Option<i64> {
    use secantus_pgplan::OutputCol;
    let shown: Vec<secantus_pgplan::AggItem> = agg
        .items
        .iter()
        .enumerate()
        .filter(|(i, _)| agg.select.iter().any(|(_, c)| *c == OutputCol::Agg(*i)))
        .map(|(_, it)| it.clone())
        .collect();
    if shown.is_empty() {
        return Some(0);
    }
    agg_clause_costs(&shown).map(|c| c.2)
}

/// Whether two GROUP BY keys are the same key: a bare column by its field,
/// an expression by its tree or its printed text.
pub(crate) fn same_group_key(a: &secantus_pgplan::GroupKey, b: &secantus_pgplan::GroupKey) -> bool {
    match (&a.expr, &b.expr) {
        (None, None) => a.field == b.field,
        (Some(x), Some(y)) => x == y || (a.explain.is_some() && a.explain == b.explain),
        _ => false,
    }
}

/// An entry's per-row operators as `cost_qual_eval` charges them over its
/// typed tree (`secantus_pgplan::joins::row_entry_ops`): the coercions its
/// operators and calls add and its casts of what reads the row, which the
/// untyped [`expr_ops`] cannot see (`a || 'x'` is three, RP-1933). Only
/// for an entry of the shapes [`expr_ops`] prices, with a cast of anything
/// besides; `None` otherwise, and [`expr_ops`] answers.
fn typed_entry_ops(
    expr: &pg_query::protobuf::Node,
    fields: &[secantus_pgplan::RowField],
    params: &[bson::Bson],
) -> Option<f64> {
    fn shape(n: &pg_query::protobuf::Node) -> bool {
        use pg_query::protobuf::node::Node as N;
        if secantus_pgplan::init_plan_param(n).is_some() {
            return false;
        }
        match n.node.as_ref() {
            Some(N::AConst(_) | N::ParamRef(_)) => true,
            Some(N::TypeCast(tc)) => tc.arg.as_deref().is_some_and(shape),
            Some(N::FuncCall(f)) => {
                secantus_pgplan::joins::plain_call_procost(f).is_some() && f.args.iter().all(shape)
            }
            Some(N::AExpr(e)) if e.kind == pg_query::protobuf::AExprKind::AexprOp as i32 => {
                let unit = match e.name.last().and_then(|x| x.node.as_ref()) {
                    Some(N::String(s)) => UNIT_COST_OPERATORS.contains(&s.sval.as_str()),
                    _ => false,
                };
                unit && [e.lexpr.as_deref(), e.rexpr.as_deref()]
                    .into_iter()
                    .flatten()
                    .all(shape)
            }
            _ => false,
        }
    }
    if !shape(expr) {
        return None;
    }
    secantus_pgplan::joins::row_entry_ops(expr, fields, params).map(f64::from)
}

/// `(per-row cost, width)` of one computed target entry over built-in
/// types (RP-333): each operator one `cpu_operator_cost`, each built-in
/// call its `procost` (RP-1036), the width its
/// type's `get_typavgwidth`. `None` for any entry not priced.
fn row_entry_cost(e: &secantus_pgplan::ColumnExpr) -> Option<(f64, i64)> {
    let secantus_pgplan::ColumnExpr::Row {
        expr,
        fields: read,
        params,
        result_type,
        ..
    } = e
    else {
        return None;
    };
    if read.iter().any(|(_, _, t)| {
        !secantus_pgplan::vector::is_vector_type(t)
            && secantus_pgplan::pgtypes::oid_of_name(t).is_none_or(|oid| oid >= 10000)
    }) || secantus_pgplan::pgtypes::oid_of_name(result_type).is_none_or(|oid| oid >= 10000)
    {
        return None;
    }
    // A built-in call at its `procost` (RP-1036). An entry with a call
    // that comes to more than `make_sort_input_target`'s expensive bound
    // may be postponed above a Sort, which this target does not model:
    // declined, as before calls were priced.
    let ops = match typed_entry_ops(expr, read, params) {
        Some(ops) => ops,
        None => expr_ops(expr, params.len(), true)?.0,
    };
    if ops > 10.0 && row_expr_ops(expr, params.len()).is_none() {
        return None;
    }
    // A cast with a modifier is that modifier's width
    // (`get_typavgwidth`: `b::varchar(3)` is 16, RP-1933).
    let typmod = match expr.node.as_ref() {
        Some(pg_query::protobuf::node::Node::TypeCast(tc)) => tc
            .type_name
            .as_ref()
            .map_or(-1, |t| secantus_pgplan::type_name_and_typmod(t).1),
        _ => -1,
    };
    Some((
        ops * costsize::CPU_OPERATOR_COST,
        type_width(result_type, typmod),
    ))
}

/// `(per-row cost, width)` the ORDER BY's computed keys add to the scan
/// under its Sort (RP-966): each is a resjunk entry of the scan's target
/// list (`make_sort_input_target` leaves it to the scan), priced as a
/// select-list expression, a built-in call at its `procost` (RP-1036). A
/// key equal to a computed select-list entry is that entry, already in the
/// target list; the columns a key reads are not (the scan returns the key's
/// value, not them). `None` where a key is not priced.
pub(crate) fn sort_key_cost(sel: &secantus_pgplan::Select) -> Option<(f64, i64)> {
    let (mut cost, mut width) = (0.0, 0);
    for k in &sel.order {
        let Some(e) = &k.expr else { continue };
        if sel.casts.iter().flatten().any(|c| same_row_expr(c, e))
            || sel
                .columns
                .iter()
                .zip(&sel.casts)
                .any(|((_, field), c)| c.as_ref().is_some_and(|c| cast_entry_is(c, field, e)))
        {
            continue;
        }
        let secantus_pgplan::ColumnExpr::Row {
            expr,
            fields,
            params,
            result_type,
            ..
        } = e
        else {
            return None;
        };
        if fields.iter().any(|(_, _, t)| {
            !secantus_pgplan::vector::is_vector_type(t)
                && secantus_pgplan::pgtypes::oid_of_name(t).is_none_or(|oid| oid >= 10000)
        }) || secantus_pgplan::pgtypes::oid_of_name(result_type).is_none_or(|oid| oid >= 10000)
        {
            return None;
        }
        let ops = if relabelled_column(expr, params.len(), fields) {
            0.0
        } else {
            match typed_entry_ops(expr, fields, params) {
                Some(ops) => ops,
                None => expr_ops(expr, params.len(), true)?.0,
            }
        };
        cost += ops * costsize::CPU_OPERATOR_COST;
        width += type_width(result_type, -1);
    }
    Some((cost, width))
}

/// Whether a computed ORDER BY key reads a column not in `fields`.
pub(crate) fn keys_read_beside(sel: &secantus_pgplan::Select, fields: &[String]) -> bool {
    sel.order.iter().filter_map(|k| k.expr.as_ref()).any(|e| {
        matches!(e, secantus_pgplan::ColumnExpr::Row { fields: read, .. }
            if read.iter().any(|(_, f, _)| !fields.contains(f)))
    })
}

/// Is `expr` a column of a string type cast to `text` or `varchar`, which
/// is binary-coercible: a RelabelType, costing nothing (RP-1971)?
fn relabelled_column(
    expr: &pg_query::protobuf::Node,
    nparams: usize,
    fields: &[secantus_pgplan::RowField],
) -> bool {
    use pg_query::protobuf::node::Node as N;
    let Some(N::TypeCast(tc)) = expr.node.as_ref() else {
        return false;
    };
    let Some(N::ParamRef(p)) = tc.arg.as_deref().and_then(|a| a.node.as_ref()) else {
        return false;
    };
    let Some(column) = usize::try_from(p.number)
        .ok()
        .filter(|&i| i > nparams)
        .and_then(|i| fields.get(i - nparams - 1))
    else {
        return false;
    };
    // `text` or `varchar`, by one name each.
    let string = |t: &str| match t.trim_start_matches("pg_catalog.") {
        "text" => Some("text"),
        "varchar" | "character varying" => Some("varchar"),
        _ => None,
    };
    let Some(target) = tc.type_name.as_ref() else {
        return false;
    };
    let name = target
        .names
        .last()
        .and_then(|n| match n.node.as_ref() {
            Some(N::String(s)) => Some(s.sval.as_str()),
            _ => None,
        })
        .unwrap_or("");
    // A cast to the column's own type is no node at all.
    target.typmods.is_empty()
        && target.array_bounds.is_empty()
        && string(name)
            .zip(string(&column.2))
            .is_some_and(|(to, from)| to != from)
}

/// The casts of a row expression that is casts alone over one column,
/// innermost first: each its type and modifier, with the column's type.
fn casts_over_column(e: &secantus_pgplan::ColumnExpr) -> Option<(String, Vec<(String, i32)>)> {
    use pg_query::protobuf::node::Node as N;
    let secantus_pgplan::ColumnExpr::Row {
        expr,
        fields,
        params,
        ..
    } = e
    else {
        return None;
    };
    let [(_, _, column_type)] = fields.as_slice() else {
        return None;
    };
    let mut casts = Vec::new();
    let mut n: &pg_query::protobuf::Node = expr;
    loop {
        match n.node.as_ref()? {
            N::TypeCast(tc) => {
                let tn = tc.type_name.as_ref()?;
                if !tn.array_bounds.is_empty() {
                    return None;
                }
                casts.push(secantus_pgplan::type_name_and_typmod(tn));
                n = tc.arg.as_deref()?;
            }
            N::ParamRef(p) if usize::try_from(p.number).ok()? == params.len() + 1 => break,
            _ => return None,
        }
    }
    casts.reverse();
    Some((column_type.clone(), casts))
}

/// Is `e` casts over one column that come back to its own type through
/// binary-coercible steps with no modifier, which `applyRelabelType`
/// strips to the column itself?
fn noop_cast_entry(e: &secantus_pgplan::ColumnExpr) -> bool {
    let Some((column_type, casts)) = casts_over_column(e) else {
        return false;
    };
    let oid = |t: &str| secantus_pgplan::pgtypes::oid_of_name(t).filter(|&o| o < 10000);
    let mut from = column_type.as_str();
    for (t, typmod) in &casts {
        if *typmod >= 0 {
            return false;
        }
        match oid(from).zip(oid(t)) {
            Some((a, b)) if secantus_pgplan::pg_casts::coercion_cost(a, b) == Some(0) => from = t,
            _ => return false,
        }
    }
    !casts.is_empty() && from == column_type
}

/// Is the select-list entry `entry`, a chain of casts over the stored
/// column `field`, the same expression as the row expression `key`
/// (`select a::text ... order by a::text`, RP-1933)? The key is then the
/// entry, already in the target list.
fn cast_entry_is(
    entry: &secantus_pgplan::ColumnExpr,
    field: &str,
    key: &secantus_pgplan::ColumnExpr,
) -> bool {
    use pg_query::protobuf::node::Node as N;
    let (
        secantus_pgplan::ColumnExpr::Casts { chain, .. },
        secantus_pgplan::ColumnExpr::Row {
            expr,
            fields,
            params,
            ..
        },
    ) = (entry, key)
    else {
        return false;
    };
    let [(_, f, _)] = fields.as_slice() else {
        return false;
    };
    if f != field {
        return false;
    }
    // The key's casts, outermost first, down to the column's parameter.
    let mut names = Vec::new();
    let mut n: &pg_query::protobuf::Node = expr;
    loop {
        match n.node.as_ref() {
            Some(N::TypeCast(tc)) => {
                let Some(t) = tc.type_name.as_ref() else {
                    return false;
                };
                names.push(secantus_pgplan::type_name_and_typmod(t).0);
                let Some(a) = tc.arg.as_deref() else {
                    return false;
                };
                n = a;
            }
            Some(N::ParamRef(p)) => {
                if usize::try_from(p.number).ok() != Some(params.len() + 1) {
                    return false;
                }
                break;
            }
            _ => return false,
        }
    }
    names.reverse();
    let canon = |t: &str| secantus_pgplan::declared_type_and_typmod(t);
    names.len() == chain.len()
        && names
            .iter()
            .zip(chain)
            .all(|(a, b)| canon(a).is_some() && canon(a) == canon(b))
}

/// `equal()` of two row expressions: the same tree over the same columns,
/// wherever in the statement each was written.
fn same_row_expr(a: &secantus_pgplan::ColumnExpr, b: &secantus_pgplan::ColumnExpr) -> bool {
    use secantus_pgplan::ColumnExpr::Row;
    static LOCATION: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let location =
        LOCATION.get_or_init(|| regex::Regex::new(r"location: -?\d+").expect("static regex"));
    match (a, b) {
        (
            Row {
                expr: x,
                fields: fx,
                params: px,
                ..
            },
            Row {
                expr: y,
                fields: fy,
                params: py,
                ..
            },
        ) => {
            fx == fy
                && px == py
                && location.replace_all(&format!("{x:?}"), "")
                    == location.replace_all(&format!("{y:?}"), "")
        }
        _ => false,
    }
}

#[cfg(test)]
mod target_tests {
    use super::row_expr_ops;

    fn target(sql: &str) -> pg_query::protobuf::Node {
        use pg_query::protobuf::node::Node as N;
        let tree = pg_query::parse(sql).unwrap().protobuf;
        let Some(N::SelectStmt(s)) = tree.stmts[0].stmt.as_ref().unwrap().node.as_ref() else {
            panic!("not a select");
        };
        let Some(N::ResTarget(t)) = s.target_list[0].node.as_ref() else {
            panic!("not a target");
        };
        *t.val.clone().unwrap()
    }

    #[test]
    fn each_operator_over_a_column_costs_one() {
        // `$1` is the statement's parameter, `$2` a column.
        assert_eq!(
            row_expr_ops(&target("select $2 * 2 + 1"), 1),
            Some((2, true))
        );
        // Folded by `eval_const_expressions`: free.
        assert_eq!(row_expr_ops(&target("select $1 + 2"), 1), Some((0, false)));
        // A literal's cast is a constant (RP-1751).
        assert_eq!(row_expr_ops(&target("select 1::int4"), 1), Some((0, false)));
        assert_eq!(
            row_expr_ops(&target("select $2 + 1::int8"), 1),
            Some((1, true))
        );
        // Not modelled: any other cast, a function call.
        assert_eq!(row_expr_ops(&target("select $2::text"), 1), None);
        assert_eq!(row_expr_ops(&target("select ($1 + 1)::text"), 1), None);
        assert_eq!(row_expr_ops(&target("select abs($2)"), 1), None);
    }
}

#[cfg(test)]
mod append_tests {
    use super::append_estimate;

    fn shown(e: (f64, f64, f64, i64)) -> (String, String, f64, i64) {
        (format!("{:.2}", e.0), format!("{:.2}", e.1), e.2, e.3)
    }

    #[test]
    fn an_append_adds_half_a_tuple_cost_per_row() {
        // PostgreSQL 15.19: `select a from e union all select a from k`,
        // two analysed 1000-row tables, is (0.00..40.00 rows=2000 width=4).
        let scan = (0.0, 15.0, 1000.0, 4);
        assert_eq!(
            shown(append_estimate(&[(scan, 15.0), (scan, 15.0)]).unwrap()),
            ("0.00".into(), "40.00".into(), 2000.0, 4)
        );
    }

    #[test]
    fn a_filtered_side_is_priced_through_its_subquery_scan() {
        // PostgreSQL 15.19: `select a from e where a < 100 union all select
        // a from k` is (0.00..38.98 rows=1099); the filtered side's 17.50
        // carries a cpu_tuple_cost per row of the Subquery Scan setrefs
        // removes. Widths 3 and 7 weigh by rows: (99*3 + 1000*7) / 1099.
        let filtered = (0.0, 17.5, 99.0, 3);
        let plain = (0.0, 15.0, 1000.0, 7);
        assert_eq!(
            shown(append_estimate(&[(filtered, 17.5 + 0.99), (plain, 15.0)]).unwrap()),
            ("0.00".into(), "38.98".into(), 1099.0, 7)
        );
    }
}

thread_local! {
    /// The EXPLAIN being estimated: its single relation's top-level
    /// `col IN (...)` lists, each column's stored field and the list's
    /// length with its NULL elements (RP-349).
    static EXPLAIN_IN_LENGTHS: std::cell::RefCell<Vec<(String, usize)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

thread_local! {
    /// The EXPLAIN being estimated: its WHERE's pseudoconstant conjuncts'
    /// `cost_qual_eval` ([`secantus_pgplan::ExplainOptions::gating_qual`],
    /// RP-2138), which a series' `cost_functionscan` charges at startup.
    static EXPLAIN_GATING_COST: std::cell::Cell<f64> = const { std::cell::Cell::new(0.0) };
}

/// Holds an EXPLAIN's gating qual cost until it is dropped, then puts back
/// the cost of the EXPLAIN around it, if any.
pub(crate) struct GatingCostGuard(f64);

impl Drop for GatingCostGuard {
    fn drop(&mut self) {
        EXPLAIN_GATING_COST.with(|c| c.set(self.0));
    }
}

/// Make `cost` what this EXPLAIN's series scans charge at startup for the
/// WHERE's pseudoconstant conjuncts, until the guard is dropped.
pub(crate) fn explain_gating_cost(cost: f64) -> GatingCostGuard {
    GatingCostGuard(EXPLAIN_GATING_COST.with(|c| c.replace(cost)))
}

/// Holds an EXPLAIN's `IN` list lengths until it is dropped.
pub(crate) struct InLengthsGuard(());

impl Drop for InLengthsGuard {
    fn drop(&mut self) {
        EXPLAIN_IN_LENGTHS.with(|c| c.borrow_mut().clear());
    }
}

/// Make `lengths` (`ExplainOptions::scan_in_lengths`) what this EXPLAIN's
/// scans are priced with, until the guard is dropped.
pub(crate) fn explain_in_lengths(lengths: &[(String, usize)]) -> InLengthsGuard {
    EXPLAIN_IN_LENGTHS.with(|c| *c.borrow_mut() = lengths.to_vec());
    InLengthsGuard(())
}

thread_local! {
    /// The EXPLAIN being estimated: its single relation's LIKE / ILIKE
    /// conjuncts, which the lowered filter keeps only as regexes (RP-404).
    static EXPLAIN_PATTERNS: std::cell::RefCell<Vec<secantus_pgplan::ScanPattern>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

thread_local! {
    /// The expression comparisons each table of an EXPLAIN's join is
    /// filtered by ([`secantus_pgplan::ExplainOptions::join_expr_quals`],
    /// RP-423): the join's leaves keep them only as a residual.
    static EXPLAIN_JOIN_EXPRS: std::cell::RefCell<Vec<(String, Option<Vec<secantus_pgplan::ExprQual>>)>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// The same of its ONs' conjuncts pushed to one table's scan
    /// ([`secantus_pgplan::ExplainOptions::join_on_expr_quals`], RP-1549).
    static EXPLAIN_JOIN_ON_EXPRS: std::cell::RefCell<Vec<(String, Option<Vec<secantus_pgplan::ExprQual>>)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Holds an EXPLAIN's join expression quals until it is dropped.
pub(crate) struct JoinExprsGuard(());

impl Drop for JoinExprsGuard {
    fn drop(&mut self) {
        EXPLAIN_JOIN_EXPRS.with(|c| c.borrow_mut().clear());
        EXPLAIN_JOIN_ON_EXPRS.with(|c| c.borrow_mut().clear());
    }
}

/// Make `quals`, the WHERE's, and `on_quals`, the ONs', what this
/// EXPLAIN's joined scans of each alias are filtered by beside their
/// lowered filter, until the guard is dropped.
pub(crate) fn explain_join_exprs(
    quals: &[(String, Option<Vec<secantus_pgplan::ExprQual>>)],
    on_quals: &[(String, Option<Vec<secantus_pgplan::ExprQual>>)],
) -> JoinExprsGuard {
    EXPLAIN_JOIN_EXPRS.with(|c| *c.borrow_mut() = quals.to_vec());
    EXPLAIN_JOIN_ON_EXPRS.with(|c| *c.borrow_mut() = on_quals.to_vec());
    JoinExprsGuard(())
}

/// What the joins removed from an EXPLAIN's query read of the relations
/// left (RP-1486).
#[derive(Default)]
struct RemovedReads {
    /// [`secantus_pgplan::ExplainOptions::removed_reads`].
    reads: Vec<(String, String)>,
    /// The one relation left, where that is all the query reads: its table
    /// and the name it is read under.
    single: Option<(String, String)>,
}

thread_local! {
    /// The EXPLAIN being estimated: what its removed joins' ONs read,
    /// still in each relation's target list (`remove_rel_from_query`).
    static EXPLAIN_REMOVED_READS: std::cell::RefCell<RemovedReads> =
        const { std::cell::RefCell::new(RemovedReads { reads: Vec::new(), single: None }) };
}

/// Holds an EXPLAIN's removed joins' reads until it is dropped.
pub(crate) struct RemovedReadsGuard(());

impl Drop for RemovedReadsGuard {
    fn drop(&mut self) {
        EXPLAIN_REMOVED_READS.with(|c| *c.borrow_mut() = RemovedReads::default());
    }
}

/// Make `reads` what this EXPLAIN's scans read beside what its query does,
/// `single` the one relation a query with no join left reads, until the
/// guard is dropped.
pub(crate) fn explain_removed_reads(
    reads: &[(String, String)],
    single: Option<(String, String)>,
) -> RemovedReadsGuard {
    EXPLAIN_REMOVED_READS.with(|c| {
        *c.borrow_mut() = RemovedReads {
            reads: reads.to_vec(),
            single,
        };
    });
    RemovedReadsGuard(())
}

thread_local! {
    /// The relation of the EXPLAIN being estimated that stands for a
    /// `security_barrier` view (RP-1326), and its own scan's estimate once
    /// it is priced.
    static EXPLAIN_BARRIER: std::cell::RefCell<
        Option<(secantus_pgplan::BarrierSide, Option<Estimate>)>,
    > = const { std::cell::RefCell::new(None) };
}

thread_local! {
    static BARRIER_VERBOSE_UNMODELLED: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

thread_local! {
    /// The EXPLAIN being estimated locks its rows (`FOR UPDATE` / `FOR
    /// SHARE`, RP-1748): see [`explain_locked_rows`].
    static EXPLAIN_LOCKED_ROWS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Holds [`explain_locked_rows`] until it is dropped.
pub(crate) struct LockedRowsGuard(bool);

impl Drop for LockedRowsGuard {
    fn drop(&mut self) {
        EXPLAIN_LOCKED_ROWS.with(|c| c.set(self.0));
    }
}

/// Price the scans of a statement that locks its rows until the guard is
/// dropped. `preprocess_rowmarks` gives every base relation of the query
/// level a row mark (`FOR UPDATE`'s own, a `ROW_MARK_REFERENCE` for the
/// rest), and `preprocess_targetlist` adds each mark's `ctid` junk column
/// to the target list: a system column no index holds, so
/// `check_index_only` refuses every index-only path and the scan is a
/// plain index scan, priced as one. Set after the CTEs' plans and the
/// select list's InitPlans are priced, which are query levels of their
/// own with no marks.
pub(crate) fn explain_locked_rows(locked: bool) -> LockedRowsGuard {
    LockedRowsGuard(EXPLAIN_LOCKED_ROWS.with(|c| c.replace(locked)))
}

/// Holds an EXPLAIN's `security_barrier` side until it is dropped.
pub(crate) struct BarrierGuard(());

impl Drop for BarrierGuard {
    fn drop(&mut self) {
        EXPLAIN_BARRIER.with(|c| *c.borrow_mut() = None);
        BARRIER_VERBOSE_UNMODELLED.with(|c| c.set(false));
    }
}

/// Note that the plan drawn with a `security_barrier` view's table in its
/// place has VERBOSE lists this server does not model (RP-1703).
pub(crate) fn barrier_verbose_unmodelled() {
    BARRIER_VERBOSE_UNMODELLED.with(|c| c.set(true));
}

/// Whether [`barrier_verbose_unmodelled`] was noted, cleared.
pub(crate) fn take_barrier_verbose_unmodelled() -> bool {
    BARRIER_VERBOSE_UNMODELLED.with(|c| c.replace(false))
}

/// Make `side` the relation that stands for a `security_barrier` view in
/// the joins priced until the guard is dropped.
pub(crate) fn explain_barrier_side(side: &secantus_pgplan::BarrierSide) -> BarrierGuard {
    EXPLAIN_BARRIER.with(|c| *c.borrow_mut() = Some((side.clone(), None)));
    BarrierGuard(())
}

/// The side that stands for a `security_barrier` view, with the estimate
/// of the scan its subquery is: where a join over it was priced.
pub(crate) fn priced_barrier_side() -> Option<(secantus_pgplan::BarrierSide, Estimate)> {
    EXPLAIN_BARRIER.with(|c| {
        let c = c.borrow();
        let (side, scan) = c.as_ref()?;
        Some((side.clone(), (*scan)?))
    })
}

/// Where `alias` stands for a `security_barrier` view, `h` as the
/// subquery's relation (RP-1326): its path `cost_subqueryscan`'s --
/// PostgreSQL 15 charges `cpu_tuple_cost` a row whether or not
/// `set_plan_references` then removes the node -- and none of its table's
/// statistics (`examine_simple_variable`), indexes or unique keys.
fn barrier_stand_in(alias: &str, h: &mut HashSide) {
    EXPLAIN_BARRIER.with(|c| {
        let mut c = c.borrow_mut();
        let Some((side, scan)) = c.as_mut().filter(|(side, _)| side.alias == alias) else {
            return;
        };
        h.partial = crate::parallel_paths::stand_in_partial(h.partial);
        let (startup, total, rows, width) = h.scan;
        // What the join does not read is a NULL of its type, as wide as
        // that type's values are taken to be.
        let unread: i64 = side.unread.iter().map(|(t, m)| type_width(t, *m)).sum();
        *scan = Some((startup, total, rows, width + unread));
        h.scan.1 = total + costsize::CPU_TUPLE_COST * rows;
        h.tuples = rows;
        h.rel_rows = rows;
        h.one_row = false;
        h.key_only_read = false;
        h.no_stats = true;
        let pg_type = h.pg_type.clone();
        key_is_expression(h, 0.0, &pg_type);
        h.group_nd = (h.stats.0, h.default_nd);
    });
}

/// Whether a removed join's ON reads the joined-row key `key`: its
/// relation's scan carries it, and nothing above that scan does.
pub(crate) fn removed_read_key(key: &str) -> bool {
    let key = key
        .strip_prefix(secantus_pgplan::SUBMS_PREFIX)
        .unwrap_or(key);
    EXPLAIN_REMOVED_READS.with(|c| {
        c.borrow().reads.iter().any(|(alias, column)| {
            crate::join_search::alias_of(key) == alias
                && crate::join_search::column_of(key) == Some(column.as_str())
        })
    })
}

/// The stored fields the removed joins' ONs read of `def`, read as
/// `alias`, added to `read`.
pub(crate) fn add_removed_reads(
    read: &mut Vec<String>,
    alias: &str,
    def: &secantus_pgcatalog::TableDef,
) {
    EXPLAIN_REMOVED_READS.with(|c| {
        for (_, column) in c.borrow().reads.iter().filter(|(a, _)| a == alias) {
            if let Some(f) = def.field_of(column) {
                if !read.contains(&f) {
                    read.push(f);
                }
            }
        }
    });
}

/// [`add_removed_reads`]' fields of `table`, where it is the one relation
/// the query is left with; none for a join's side, whose own reads hold
/// them.
fn single_removed_reads(table: &str, def: &secantus_pgcatalog::TableDef) -> Vec<String> {
    let alias = EXPLAIN_REMOVED_READS.with(|c| {
        let c = c.borrow();
        let (t, alias) = c.single.as_ref()?;
        (t == table).then(|| alias.clone())
    });
    let mut out = Vec::new();
    if let Some(alias) = alias {
        add_removed_reads(&mut out, &alias, def);
    }
    out
}

/// Whether this EXPLAIN's join WHERE has expression comparisons, each
/// alias's all modelled.
fn join_exprs_modelled() -> bool {
    EXPLAIN_JOIN_EXPRS.with(|c| {
        let c = c.borrow();
        !c.is_empty() && c.iter().all(|(_, q)| q.is_some())
    })
}

/// How many expression comparisons this EXPLAIN's join WHERE pushes to
/// its scans, over every alias.
fn join_exprs_count() -> usize {
    EXPLAIN_JOIN_EXPRS.with(|c| {
        c.borrow()
            .iter()
            .map(|(_, q)| q.as_ref().map_or(0, Vec::len))
            .sum()
    })
}

/// Whether every expression comparison this EXPLAIN's join WHERE pushes
/// is over `alias`.
fn join_exprs_only_of(alias: &str) -> bool {
    EXPLAIN_JOIN_EXPRS.with(|c| c.borrow().iter().all(|(a, _)| a == alias))
}

/// The alias of a join side that is one table's scan.
fn leaf_alias(node: &secantus_pgplan::joins::JoinNode) -> Option<&str> {
    let secantus_pgplan::joins::JoinNode::Leaf { columns, .. } = node else {
        return None;
    };
    columns.first()?.0.split(secantus_pgplan::joins::SEP).next()
}

/// The expression comparisons a joined scan of `alias` runs as its
/// residual: the WHERE's pushed to it (RP-423), then its ONs' (RP-1549).
/// `None` where this EXPLAIN models none, or not all, of them.
fn join_exprs_of(alias: &str) -> Option<Vec<secantus_pgplan::ExprQual>> {
    type Quals = Vec<(String, Option<Vec<secantus_pgplan::ExprQual>>)>;
    let of = |c: &std::cell::RefCell<Quals>| {
        c.borrow()
            .iter()
            .find(|(a, _)| a == alias)
            .map(|(_, q)| q.clone())
    };
    let on = EXPLAIN_JOIN_ON_EXPRS.with(of);
    match (EXPLAIN_JOIN_EXPRS.with(of), on) {
        (None, None) => None,
        (Some(q), None) | (None, Some(q)) => q,
        (Some(q), Some(o)) => Some(q?.into_iter().chain(o?).collect()),
    }
}

/// Holds an EXPLAIN's LIKE patterns until it is dropped.
pub(crate) struct PatternsGuard(());

impl Drop for PatternsGuard {
    fn drop(&mut self) {
        EXPLAIN_PATTERNS.with(|c| c.borrow_mut().clear());
    }
}

/// Make `patterns` (`ExplainOptions::scan_patterns`) what this EXPLAIN's
/// scans read a `$regex` clause as, until the guard is dropped.
pub(crate) fn explain_patterns(patterns: &[secantus_pgplan::ScanPattern]) -> PatternsGuard {
    EXPLAIN_PATTERNS.with(|c| *c.borrow_mut() = patterns.to_vec());
    PatternsGuard(())
}

/// Holds a join restriction's LIKE patterns beside the EXPLAIN's own
/// until it is dropped.
pub(crate) struct ExtraPatternsGuard(usize);

impl Drop for ExtraPatternsGuard {
    fn drop(&mut self) {
        EXPLAIN_PATTERNS.with(|c| c.borrow_mut().truncate(self.0));
    }
}

/// Add `patterns` (a join restriction's, [`secantus_pgplan::joins::Restriction`])
/// to what this EXPLAIN's scans read a `$regex` clause as, until the guard
/// is dropped.
fn with_explain_patterns(patterns: &[secantus_pgplan::ScanPattern]) -> ExtraPatternsGuard {
    EXPLAIN_PATTERNS.with(|c| {
        let mut c = c.borrow_mut();
        let len = c.len();
        c.extend_from_slice(patterns);
        ExtraPatternsGuard(len)
    })
}

/// The LIKE / ILIKE or regex-match pattern behind a lowered `$regex`
/// clause on `field`: `(pattern, insensitive, is_regex)`, or `None` where
/// this EXPLAIN holds none that lowers to it.
pub(crate) fn explain_pattern(
    field: &str,
    regex: &str,
    insensitive: bool,
    negated: bool,
) -> Option<(String, bool, bool)> {
    EXPLAIN_PATTERNS.with(|c| {
        c.borrow()
            .iter()
            .find(|p| {
                p.field == field
                    && p.regex == regex
                    && p.insensitive == insensitive
                    && p.negated == negated
            })
            .map(|p| (p.pattern.clone(), p.insensitive, p.is_regex))
    })
}

thread_local! {
    /// The EXPLAIN being estimated: its `char(n)` range bounds as written,
    /// which the lowered filter keeps only trimmed (RP-1313).
    static EXPLAIN_BPCHAR_BOUNDS: std::cell::RefCell<Vec<secantus_pgplan::BpcharBound>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Holds an EXPLAIN's `char(n)` range bounds until it is dropped, then
/// puts back those of the EXPLAIN it was run in, if any.
pub(crate) struct BpcharBoundsGuard(Vec<secantus_pgplan::BpcharBound>);

impl Drop for BpcharBoundsGuard {
    fn drop(&mut self) {
        EXPLAIN_BPCHAR_BOUNDS.with(|c| *c.borrow_mut() = std::mem::take(&mut self.0));
    }
}

/// Make `bounds` (`ExplainOptions::bpchar_bounds`) what this EXPLAIN's
/// scans read a `char(n)` column's range bounds as, until the guard is
/// dropped.
pub(crate) fn explain_bpchar_bounds(bounds: &[secantus_pgplan::BpcharBound]) -> BpcharBoundsGuard {
    BpcharBoundsGuard(EXPLAIN_BPCHAR_BOUNDS.with(|c| c.replace(bounds.to_vec())))
}

/// The bound behind `field op key` over `table`, as it was written;
/// `None` where this EXPLAIN holds none, or holds several that differ in
/// their blanks, which the filter does not tell apart.
pub(crate) fn explain_bpchar_bound(
    table: &str,
    field: &str,
    op: secantus_pgplan::colstats::Op,
    key: &[u8],
) -> Option<Vec<u8>> {
    EXPLAIN_BPCHAR_BOUNDS.with(|c| {
        let c = c.borrow();
        let mut found = c.iter().filter(|b| {
            b.table == table && b.field == field && b.op == op && b.key.as_bytes() == key
        });
        match (found.next(), found.next()) {
            (Some(b), None) => Some(b.written.clone().into_bytes()),
            _ => None,
        }
    })
}

/// An `IN` list's cost counts every element, NULLs included
/// (`estimate_array_length`), though the lowered filter -- where a NULL
/// would match a NULL column -- drops them; its selectivity keeps counting
/// only the non-NULL ones (RP-349).
fn with_in_lengths(mut quals: Vec<(String, costsize::Qual)>) -> Vec<(String, costsize::Qual)> {
    EXPLAIN_IN_LENGTHS.with(|c| {
        let lengths = c.borrow();
        for (field, q) in &mut quals {
            if let costsize::Qual::In(len, nonnull) = q {
                if let Some((_, full)) = lengths.iter().find(|(f, n)| f == field && *n > *len) {
                    *q = costsize::Qual::In(*full, *nonnull);
                }
            }
        }
    });
    quals
}

/// A side of a priced hash join: its scan's estimate, the width it
/// carries above the join, its key column's type and statistics
/// (distinct count, null fraction, MCVs), whether the key is unique, and
/// the table's tuples.
/// One side of a two-table join planned as joined rows
/// ([`PgHandler::joined_sides`]).
/// Each side's expression of a join clause, `[left, right]`: the
/// operators it evaluates and its result type, `None` for a bare column.
type KeyExprs = [Option<(u32, String)>; 2];

/// One expression equality of a join (RP-981) as a pair of joined-row
/// keys: a bare column's, or the one column an expression reads, on each
/// side, with each side's expression ([`KeyExprs`]); both sides may be
/// expressions (`e.b || 'y' = e2.b || 'x'`, RP-1131). `None` where both
/// are bare columns, or an expression reads other than one column.
fn expr_key_pair(e: &secantus_pgplan::joins::ExprEquality) -> Option<(String, String, KeyExprs)> {
    let read = |x: &secantus_pgplan::ColumnExpr| {
        let mut keys = std::collections::HashSet::new();
        if !secantus_pgplan::joins::expr_reads(x, &mut keys) || keys.len() != 1 {
            return None;
        }
        keys.into_iter().next()
    };
    let ty = |x: &secantus_pgplan::ColumnExpr| secantus_pgplan::column_expr_type(x).to_string();
    match (&e.left_column, &e.right_column) {
        (Some(l), None) => Some((
            l.clone(),
            read(&e.right)?,
            [None, Some((e.right_ops?, ty(&e.right)))],
        )),
        (None, Some(r)) => Some((
            read(&e.left)?,
            r.clone(),
            [Some((e.left_ops?, ty(&e.left))), None],
        )),
        (None, None) => Some((
            read(&e.left)?,
            read(&e.right)?,
            [
                Some((e.left_ops?, ty(&e.left))),
                Some((e.right_ops?, ty(&e.right))),
            ],
        )),
        (Some(_), Some(_)) => None,
    }
}

/// A member of an equivalence class of a two-table join's ON (RP-1117):
/// a bare column or an expression over one table's columns.
#[derive(Debug, Clone)]
pub(crate) struct ClassMember<'j> {
    /// Whether it is the join's left table's.
    pub(crate) left: bool,
    /// The bare column's joined-row key.
    pub(crate) column: Option<&'j str>,
    /// The expression, where it is one.
    pub(crate) expr: Option<&'j secantus_pgplan::ColumnExpr>,
    /// The operators the expression evaluates (`cost_qual_eval`), none for
    /// a column; `None` where one is not priced.
    pub(crate) ops: Option<u32>,
    /// The ON conjunct it was first written in, and whether as that
    /// conjunct's right operand: where its text is.
    pub(crate) at: (usize, bool),
}

impl ClassMember<'_> {
    fn same(&self, other: &Self) -> bool {
        self.left == other.left
            && match (self.column, other.column) {
                (Some(a), Some(b)) => a == b,
                (None, None) => self.expr == other.expr,
                _ => false,
            }
    }
}

/// What PostgreSQL's equivalence classes make of a two-table inner join's
/// ON equalities where an expression key shares a member with another
/// clause (RP-1117): `process_equivalence` puts `e.a`, `k.a - 1` and
/// `k.a` of `e.a = k.a - 1 and e.a = k.a` in one class, members in the
/// order the clauses add them. `generate_base_implied_equalities_no_const`
/// restricts each table by an equality of each two of its members in
/// turn (`(k.a - 1) = k.a`), and `generate_join_implied_equalities_normal`
/// joins on one clause per class, the pair of a left and a right member
/// that scores best -- a plain column on each side, then a hashable
/// operator -- first found in member order.
#[derive(Debug, Clone)]
pub(crate) struct JoinClasses<'j> {
    pub(crate) members: Vec<ClassMember<'j>>,
    /// Each class's join clause, `(left member, right member)`, in the
    /// order of `root->eq_classes`.
    pub(crate) joins: Vec<(usize, usize)>,
    /// Each side's restrictions, `(earlier member, later member)`, in
    /// class order.
    pub(crate) restricts: Vec<(usize, usize)>,
}

/// [`JoinClasses`] of a join's ON equalities: its column pairs (`equi`,
/// each with whether the ON wrote it right key first) and its expression
/// keys, every one of the ON's conjuncts one of them. `None` where no
/// class holds more than two members -- every clause its own class, which
/// joins on that clause and restricts nothing.
pub(crate) fn join_classes<'j>(
    equi: &'j [(String, String)],
    equi_reversed: &[bool],
    expr_keys: &'j [secantus_pgplan::joins::ExprEquality],
) -> Option<JoinClasses<'j>> {
    let n = equi.len() + expr_keys.len();
    // The column pairs hold the places among the conjuncts the expression
    // keys do not, in order.
    let mut taken = vec![false; n];
    for e in expr_keys {
        if *taken.get(e.position)? {
            return None;
        }
        taken[e.position] = true;
    }
    let mut free = (0..n).filter(|i| !taken[*i]);
    // Each conjunct's two members, as written.
    let mut clauses: Vec<(usize, ClassMember<'j>, ClassMember<'j>)> = Vec::with_capacity(n);
    for (i, (l, r)) in equi.iter().enumerate() {
        let at = free.next()?;
        let reversed = equi_reversed.get(i).copied().unwrap_or(false);
        let col = |key: &'j str, left: bool| ClassMember {
            left,
            column: Some(key),
            expr: None,
            ops: Some(0),
            at: (at, left == reversed),
        };
        let (x, y) = (col(l, true), col(r, false));
        clauses.push(if reversed { (at, y, x) } else { (at, x, y) });
    }
    for e in expr_keys {
        let at = e.position;
        let side = |column: &'j Option<String>,
                    expr: &'j secantus_pgplan::ColumnExpr,
                    ops: Option<u32>,
                    left: bool| ClassMember {
            left,
            column: column.as_deref(),
            expr: column.is_none().then_some(expr),
            ops: if column.is_some() { Some(0) } else { ops },
            at: (at, left == e.reversed),
        };
        let x = side(&e.left_column, &e.left, e.left_ops, true);
        let y = side(&e.right_column, &e.right, e.right_ops, false);
        clauses.push(if e.reversed { (at, y, x) } else { (at, x, y) });
    }
    clauses.sort_by_key(|c| c.0);
    let mut members: Vec<ClassMember<'j>> = Vec::new();
    let mut classes: Vec<Vec<usize>> = Vec::new();
    let id = |m: ClassMember<'j>, members: &mut Vec<ClassMember<'j>>| -> usize {
        match members.iter().position(|o| o.same(&m)) {
            Some(i) => i,
            None => {
                members.push(m);
                members.len() - 1
            }
        }
    };
    for (_, x, y) in clauses {
        let (x, y) = (id(x, &mut members), id(y, &mut members));
        let find =
            |classes: &Vec<Vec<usize>>, m: usize| classes.iter().position(|c| c.contains(&m));
        match (find(&classes, x), find(&classes, y)) {
            (Some(i), Some(j)) if i == j => {}
            // The first operand's class absorbs the second's, and keeps
            // its place.
            (Some(i), Some(j)) => {
                let absorbed = std::mem::take(&mut classes[j]);
                classes[i].extend(absorbed);
                classes.remove(j);
            }
            (Some(i), None) => classes[i].push(y),
            (None, Some(j)) => classes[j].push(x),
            (None, None) => classes.push(vec![x, y]),
        }
    }
    if classes.iter().all(|c| c.len() <= 2) {
        return None;
    }
    let mut joins = Vec::new();
    let mut restricts = Vec::new();
    for class in &classes {
        for left in [true, false] {
            let mine: Vec<usize> = class
                .iter()
                .copied()
                .filter(|m| members[*m].left == left)
                .collect();
            restricts.extend(mine.windows(2).map(|w| (w[0], w[1])));
        }
        let plain = |m: usize| members[m].column.is_some();
        let mut best: Option<((usize, usize), u32)> = None;
        'outer: for &o in class.iter().filter(|m| members[**m].left) {
            for &i in class.iter().filter(|m| !members[**m].left) {
                // Every equality modelled here is hashable.
                let score = u32::from(plain(o)) + u32::from(plain(i)) + 1;
                if best.is_none_or(|(_, s)| score > s) {
                    best = Some(((o, i), score));
                    if score == 3 {
                        break 'outer;
                    }
                }
            }
        }
        joins.push(best?.0);
    }
    Some(JoinClasses {
        members,
        joins,
        restricts,
    })
}

/// The one equivalence class of `sel`'s ON where a WHERE constant could
/// fix it (RP-1347, [`PgHandler::expr_class_constant`]): an inner join
/// of two tables whose every ON conjunct is an equality of the class, no
/// join filter beside them, with one bare column of each table among its
/// members. The class, the two tables' aliases, and its expression
/// members, in the class's order.
pub(crate) fn class_constant_members(
    sel: &secantus_pgplan::Select,
) -> Option<(JoinClasses<'_>, (&str, &str), Vec<usize>)> {
    use secantus_pgplan::joins::{JoinKind, JoinNode};
    let secantus_pgplan::Statement::JoinRows(j) = sel.sub.as_ref()?.plan.as_ref() else {
        return None;
    };
    let JoinNode::Join {
        kind: JoinKind::Inner,
        left,
        right,
        on: Some(_),
        on_other: false,
        on_filters,
        equi,
        equi_reversed,
        merged,
        expr_keys,
        ..
    } = &j.tree
    else {
        return None;
    };
    if !merged.is_empty() || expr_keys.is_empty() || !on_filters.is_empty() {
        return None;
    }
    let classes = join_classes(equi, equi_reversed, expr_keys)?;
    let [_] = classes.joins.as_slice() else {
        return None;
    };
    for left in [true, false] {
        let columns = classes
            .members
            .iter()
            .filter(|m| m.left == left && m.column.is_some())
            .count();
        if columns != 1 {
            return None;
        }
    }
    let exprs = (0..classes.members.len())
        .filter(|&m| classes.members[m].column.is_none())
        .collect();
    let aliases = (leaf_alias(left)?, leaf_alias(right)?);
    Some((classes, aliases, exprs))
}

/// The equivalence classes of `sel`'s join where an expression key shares
/// a member with another clause ([`join_classes`], RP-1117), and the two
/// tables' aliases, where [`classes_modelled`] says they are modelled.
pub(crate) fn shared_join_classes(
    sel: &secantus_pgplan::Select,
) -> Option<(JoinClasses<'_>, &str, &str)> {
    use secantus_pgplan::joins::JoinNode;
    let sub = sel.sub.as_ref()?;
    let secantus_pgplan::Statement::JoinRows(j) = sub.plan.as_ref() else {
        return None;
    };
    let JoinNode::Join {
        left,
        right,
        on: Some(_),
        equi,
        equi_reversed,
        merged,
        expr_keys,
        ..
    } = &j.tree
    else {
        return None;
    };
    if !merged.is_empty() || expr_keys.is_empty() {
        return None;
    }
    let classes = join_classes(equi, equi_reversed, expr_keys)?;
    if !classes_modelled(sel, j, &classes) {
        return None;
    }
    Some((classes, leaf_alias(left)?, leaf_alias(right)?))
}

/// Whether a join's [`JoinClasses`] are modelled: an inner join of two
/// plain tables (RP-1117), beside its ON's other conjuncts, its join
/// filter, and a WHERE whose conjuncts each read one table and no column
/// of a class, each pushed to its table's scan (RP-1171), whatever they
/// cost: `order_qual_clauses` sorts them among the class's restrictions
/// ([`crate::explain::attach_scan_filters`], RP-1347). A WHERE conjunct
/// over a class's column is modelled where it is a range or `<>`
/// comparison with a constant, a restriction like any other; an equality
/// adds its constant to the class (`process_equivalence`), which
/// [`PgHandler::class_join`] models instead
/// ([`PgHandler::expr_class_constant`]).
pub(crate) fn classes_modelled(
    sel: &secantus_pgplan::Select,
    j: &secantus_pgplan::joins::JoinRows,
    classes: &JoinClasses<'_>,
) -> bool {
    use secantus_pgplan::joins::{JoinKind, JoinNode};
    let JoinNode::Join {
        kind: JoinKind::Inner,
        left,
        right,
        ..
    } = &j.tree
    else {
        return false;
    };
    if sel.residual.is_some() || !j.where_filters.is_empty() {
        return false;
    }
    // The joined keys the classes' members read.
    let mut keys = std::collections::HashSet::new();
    for m in &classes.members {
        match (m.column, m.expr) {
            (Some(k), _) => {
                keys.insert(k.to_string());
            }
            (None, Some(e)) => {
                if !secantus_pgplan::joins::expr_reads(e, &mut keys) {
                    return false;
                }
            }
            (None, None) => return false,
        }
    }
    // An OR one side's scan holds whole is that side's (RP-1347), and its
    // own WHERE is checked below.
    let Some((above, _)) = conjuncts_above(&sel.filter, &[left, right]) else {
        return false;
    };
    if above
        .iter()
        .any(|(k, v)| keys.contains(k) && !adds_no_constant(v))
    {
        return false;
    }
    // Each side's own WHERE, over its stored fields.
    let plain = |n: &JoinNode| {
        let JoinNode::Leaf { plan, columns, .. } = n else {
            return false;
        };
        let secantus_pgplan::Statement::Select(leaf) = plan.as_ref() else {
            return false;
        };
        if leaf.residual.is_some() {
            return false;
        }
        // The stored fields of the classes' columns.
        let class_fields: Vec<&str> = columns
            .iter()
            .filter(|(key, _)| keys.contains(key))
            .filter_map(|(_, name)| {
                leaf.columns
                    .iter()
                    .find(|(out, _)| out == name)
                    .map(|(_, f)| f.as_str())
            })
            .collect();
        let Some(conjuncts) = top_conjuncts(&leaf.filter) else {
            return false;
        };
        conjuncts.iter().all(|c| {
            c.iter().all(|(k, v)| {
                let mut read = Vec::new();
                let one = Document::from_iter([(k.clone(), v.clone())]);
                crate::filter_fields(&one, &mut read).is_some()
                    && (!read.iter().any(|f| class_fields.contains(&f.as_str()))
                        || !k.starts_with('$') && adds_no_constant(v))
            })
        })
    };
    plain(left) && plain(right)
}

/// Whether a field's condition is a range or `<>` comparison with a
/// constant, which restricts a class's column without joining the class
/// (`process_equivalence` takes only an equality, RP-1347).
fn adds_no_constant(v: &bson::Bson) -> bool {
    match v {
        bson::Bson::Document(d) => {
            !d.is_empty()
                && d.iter().all(|(op, c)| {
                    matches!(op.as_str(), "$ne" | "$gt" | "$gte" | "$lt" | "$lte")
                        && !matches!(
                            c,
                            bson::Bson::Document(_) | bson::Bson::Array(_) | bson::Bson::Null
                        )
                })
        }
        _ => false,
    }
}

/// Whether `sel` joins two relations on expression equalities and no
/// column pair (RP-981; several, RP-1058), beside a join filter or not
/// (RP-1240).
pub(crate) fn has_expr_join_key(sel: &secantus_pgplan::Select) -> bool {
    use secantus_pgplan::joins::JoinNode;
    let Some(sub) = sel.sub.as_ref() else {
        return false;
    };
    let secantus_pgplan::Statement::JoinRows(j) = sub.plan.as_ref() else {
        return false;
    };
    matches!(
        &j.tree,
        JoinNode::Join { equi, merged, expr_keys, .. }
            if equi.is_empty() && merged.is_empty() && !expr_keys.is_empty()
    )
}

/// A join side whose key is an expression evaluating `ops` operators,
/// of type `pg_type`: no statistics for it, so `get_variable_numdistinct`'s
/// guess -- the table's rows where it has fewer than
/// `DEFAULT_NUM_DISTINCT`, which is no default estimate, else that 200 --
/// no MCVs and no NULLs (`eqjoinsel`, `estimate_hash_bucket_stats`); not
/// unique and in no index's order (RP-981, RP-411).
fn key_is_expression(h: &mut HashSide, ops: f64, pg_type: &str) {
    h.group_nd = (h.stats.0, h.default_nd);
    // A boolean expression has two values (`get_variable_numdistinct`'s
    // BOOLOID case, RP-1393).
    let (ndistinct, default_nd) = if matches!(
        pg_type.trim_start_matches("pg_catalog."),
        "bool" | "boolean"
    ) {
        (2.0, false)
    } else if h.tuples > 0.0 && h.tuples < 200.0 {
        (costsize::clamp_row_est(h.tuples), false)
    } else {
        (200.0, true)
    };
    h.stats = (ndistinct, 0.0, Vec::new());
    h.unique = false;
    h.column = None;
    h.ordered = false;
    h.key_indexed = false;
    h.key_index = None;
    h.key_index_name = None;
    h.pg_type = pg_type.to_string();
    // A string expression takes its column's collation; any other has none.
    if !matches!(
        pg_type.trim_start_matches("pg_catalog."),
        "text" | "varchar" | "character varying" | "bpchar" | "character" | "name"
    ) {
        h.collation = None;
    }
    h.key_ops = ops;
    h.key_expr = true;
    h.default_nd = default_nd;
}

#[derive(Default)]
struct JoinedSide {
    /// Its join key, as the joined rows name it (`alias` SEP `column`).
    key: String,
    table: String,
    alias: String,
    /// Its scan's filter, over stored fields, shared by every key of
    /// its table.
    filter: std::rc::Rc<Document>,
    /// Its join key's stored field.
    field: String,
    /// The fields its scan reads, and those it carries above the join.
    read: Vec<String>,
    above: Vec<String>,
    /// The expression comparisons its scan runs per row (RP-423).
    exprs: std::rc::Rc<Vec<secantus_pgplan::ExprQual>>,
    /// Its side of the join clause is an expression over `field` (RP-981):
    /// the operators it evaluates and its result type.
    key_expr: Option<(u32, String)>,
}

/// The sides of a join whose key a WHERE constant's class fixes
/// ([`PgHandler::joined_class_sides`]).
struct ClassSides {
    a: JoinedSide,
    b: JoinedSide,
    /// The ON's further equalities, whose classes hold no constant.
    more: Vec<(JoinedSide, JoinedSide)>,
    /// The other conjuncts over both tables, the ON's and the WHERE's:
    /// the Nested Loop's join filter where `more` is empty (RP-1573).
    filter: JoinFilterCost,
    target_width: i64,
    /// The classes a constant fixes, in the ON's order.
    fixed: Vec<FixedClass>,
    /// Each side's expression comparisons hold an expression class's
    /// members' equalities to its constant (RP-1347).
    expr_members: bool,
}

/// An ON equality's equivalence class that a WHERE constant fixes.
pub(crate) struct FixedClass {
    /// Its two members, as the joined rows name them.
    keys: [String; 2],
    /// The filters the class adds, `(alias, column)`.
    pub(crate) added: Vec<(String, String)>,
    /// The key the WHERE fixed, `(alias, column)`.
    pub(crate) from: (String, String),
}

/// The plan of a class-constant join ([`PgHandler::class_join`]).
pub(crate) struct ClassJoin {
    pub(crate) path: ClassPath,
    /// The left and right scans' estimates, and the index each reads.
    pub(crate) scans: (Estimate, Estimate),
    pub(crate) indexes: [Option<ScanIndex>; 2],
    pub(crate) join: Estimate,
    pub(crate) fixed: Vec<FixedClass>,
    /// Each further equality's operands (`alias.column`, left then right),
    /// in the ON's order: the join's clauses.
    pub(crate) further: Vec<(String, String)>,
}

/// The path a class-constant join takes.
pub(crate) enum ClassPath {
    /// A nested loop of the two scans, the further equalities its filter.
    Nest(secantus_pgplan::joincost::NestLoopPlan),
    /// A hash or merge join on the further equalities.
    Keyed(Box<JoinEstimate>),
}

impl ClassJoin {
    /// Whether the right table is the outer side.
    pub(crate) fn b_outer(&self) -> bool {
        match &self.path {
            ClassPath::Nest(plan) => plan.b_outer,
            ClassPath::Keyed(k) => matches!(
                k.3,
                JoinPick::Hash { swap: true } | JoinPick::Merge { b_outer: true, .. }
            ),
        }
    }
}

/// The ORDER BY of a class-constant join
/// ([`PgHandler::class_join_order`]).
pub(crate) struct ClassOrder {
    /// The select with its ORDER BY cleared.
    pub(crate) select: secantus_pgplan::Select,
    /// The `Sort Key` of a Sort over the join's cheapest path.
    pub(crate) sort_key: String,
    /// The merge join already in that order is the plan, with no Sort:
    /// what the direction adds to its inputs' `Sort Key`s.
    pub(crate) merged: Option<&'static str>,
}

/// A merge join with the left side outer, and one with the right.
type MergePair = (
    secantus_pgplan::joincost::MergePlan,
    secantus_pgplan::joincost::MergePlan,
);

/// What [`hash_join_of_with`] weighed: the costs of the hash and merge
/// paths `add_path` keeps, the join's rows, and the merge joins where they
/// are priced.
/// How a two-table join priced as `est`, over the paths `paths` weighed,
/// is planned ordered by a key of its one clause (RP-1119): the nullable
/// side's key with `nullable`, in the default ascending order with
/// `ascending`. PostgreSQL's `create_ordered_paths` sorts the cheapest
/// total path, unless it is in the key's order already, and keeps beside
/// it each path already in that order; `set_cheapest` takes the cheaper.
/// A merge join's order is its outer key's, which in an inner join is in
/// one class with the other's; a LEFT join's paths have only its
/// preserved side's order (`build_join_pathkeys`), so ordered by the
/// nullable side's key it is always the Sort.
///
/// [`KeyOrder::Unpriced`] where another path in the key's order is the
/// plan or comes within the 1.01 fuzz of the Sort, and where not every
/// such path is weighed: a descending order (whose merges read each input
/// from its other end), a key with an index that is not unique, a nested
/// loop whose outer is read through an index.
fn key_order_of(
    est: &JoinEstimate,
    paths: &KeyedPaths,
    left_join: bool,
    nullable: bool,
    ascending: bool,
    sort_disable: f64,
) -> KeyOrder {
    let (_, _, join, pick, indexes) = est;
    // The cheapest path already in the key's order: no Sort. A nested
    // loop's order is its outer scan's, which read through an index may
    // be the key's: not modelled.
    match pick {
        JoinPick::Merge { b_outer, .. } if !nullable && !(left_join && *b_outer) => {
            return if ascending {
                KeyOrder::Merged
            } else {
                KeyOrder::Unpriced
            };
        }
        JoinPick::Nest { .. } | JoinPick::NestParam { .. } if indexes[0].is_some() => {
            return KeyOrder::Unpriced;
        }
        _ => {}
    }
    let keyed = if nullable {
        None
    } else {
        match paths.keyed {
            Some(keyed) if ascending => keyed,
            _ => return KeyOrder::Unpriced,
        }
    };
    let (_, sorted) =
        secantus_pgplan::joincost::cost_sort_disabled(join.1, join.2, join.3, None, sort_disable);
    if keyed.is_none_or(|(_, total)| sorted * 1.01 < total) {
        KeyOrder::Sorted
    } else {
        KeyOrder::Unpriced
    }
}

/// How a join ordered by a key of its clause is planned (RP-1119).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyOrder {
    /// A Sort over the join's cheapest path.
    Sorted,
    /// The cheapest path, a merge join already in the key's order.
    Merged,
    /// Neither, or not known: not priced.
    Unpriced,
}

#[derive(Default)]
struct KeyedPaths {
    kept: Vec<(f64, f64)>,
    rows: f64,
    merges: Option<MergePair>,
    /// The cheapest path, `(startup, total)`, whose output is in the join
    /// clause's ascending order (`pathkeys`), where every such path was
    /// weighed (RP-1119): `Some(None)` where none is, `None` where they
    /// were not all weighed. For a LEFT join, the order of its preserved
    /// side's key: a JOIN_RIGHT path has none (`build_join_pathkeys`).
    keyed: Option<Option<(f64, f64)>>,
    /// Set by the caller: the query is ordered by the join clause's key,
    /// so its order is of use above the join (`pathkeys_useful_for_ordering`)
    /// and a path in it stays beside a cheaper one in none.
    ordered: bool,
    /// Set by the caller: the join is under a LIMIT of `.0` rows past an
    /// OFFSET of `.1`, with no ORDER BY, and the path picked is the one
    /// `get_cheapest_fractional_path` takes for them (RP-1375).
    limit: Option<(f64, f64)>,
}

/// Whether `add_path` lets a path costing `new`, `(startup, total)`,
/// replace one costing `old` that is as good otherwise:
/// `compare_path_costs_fuzzily` with the 1.01 fuzz -- total first, the
/// startup deciding between fuzzily equal totals -- and between fuzzily
/// equal paths the 1.0000000001 fuzz.
fn path_replaces(new: (f64, f64), old: (f64, f64)) -> bool {
    let better = |fuzz: f64| -> Option<bool> {
        if new.1 > old.1 * fuzz {
            Some(false)
        } else if old.1 > new.1 * fuzz {
            Some(true)
        } else if new.0 > old.0 * fuzz {
            Some(false)
        } else if old.0 > new.0 * fuzz {
            Some(true)
        } else {
            None
        }
    };
    better(1.01).unwrap_or_else(|| better(1.000_000_000_1) == Some(true))
}

/// The merge join `add_path` keeps of the two, and whether its outer side
/// is the right one: the second only where it replaces the first.
fn cheaper_merge((first, second): &MergePair) -> (bool, secantus_pgplan::joincost::MergePlan) {
    let cost = |m: &secantus_pgplan::joincost::MergePlan| (m.startup, m.total);
    if path_replaces(cost(second), cost(first)) {
        (true, *second)
    } else {
        (false, *first)
    }
}

/// One scan of a class-constant join, as EXPLAIN ANALYZE counts it
/// (RP-1303).
#[derive(Debug)]
pub(crate) struct ClassScan {
    pub(crate) alias: String,
    pub(crate) table: String,
    /// Its filter over stored fields, the class's constant included.
    pub(crate) filter: Document,
    /// It also runs expression comparisons, which `filter` does not hold.
    pub(crate) exprs: bool,
    /// Its columns the join's further equalities compare.
    pub(crate) joined_on: Vec<String>,
    /// The join has a filter over both tables (RP-1573).
    pub(crate) filtered: bool,
}

/// A merge join's side, as EXPLAIN ANALYZE recounts the join (RP-1033):
/// its key, the stored fields its Sort's input reads, and the type of the
/// column a key expression computes after them.
pub(crate) struct MergeSide {
    pub(crate) key: HashKey,
    pub(crate) read: Vec<String>,
    pub(crate) key_type: Option<String>,
}

/// A hash join's key on one side, as EXPLAIN ANALYZE recounts the join
/// (RP-386): a stored field, or an expression over one (RP-981), with the
/// joined-row key the expression reads that field as.
pub(crate) struct HashKey {
    pub(crate) field: String,
    pub(crate) expr: Option<(String, secantus_pgplan::ColumnExpr)>,
}

impl HashKey {
    pub(crate) fn field(field: String) -> Self {
        Self { field, expr: None }
    }
}

/// The stored fields of `alias` a two-table join's target list carries
/// for the query above it (`build_base_rel_tlists`), in the order
/// PostgreSQL adds them, each once (`add_vars_to_targetlist`): the select
/// list's columns, then an ORDER BY column the select list does not
/// take, a resjunk entry the Sort above the join keys on (RP-1676). A
/// hashed or sorted side holds those. `None` for an ORDER BY over an
/// expression, whose columns this does not track.
fn join_select_reads(
    sel: &secantus_pgplan::Select,
    j: &secantus_pgplan::JoinSelect,
    alias: &str,
    def: &secantus_pgcatalog::TableDef,
) -> Option<Vec<String>> {
    if sel.order.iter().any(|k| k.expr.is_some()) {
        return None;
    }
    let order = j.order.iter().map(|(a, c, _)| (a, c));
    let mut read: Vec<String> = Vec::new();
    for (a, c) in j.columns.iter().map(|(_, a, c)| (a, c)).chain(order) {
        if a != alias {
            continue;
        }
        let f = def.field_of(c)?;
        if !read.contains(&f) {
            read.push(f);
        }
    }
    Some(read)
}

/// `s`'s hash key: its field, or where its side of the join clause is an
/// expression (RP-981), that expression -- the ON's one expression
/// equality's operand that is not a bare column and reads `s`'s key (each
/// operand may be one, RP-1131). `None` where the clause cannot be found.
fn side_hash_key(sel: &secantus_pgplan::Select, s: &JoinedSide) -> Option<HashKey> {
    use secantus_pgplan::joins::JoinNode;
    if s.key_expr.is_none() {
        return Some(HashKey::field(s.field.clone()));
    }
    let secantus_pgplan::Statement::JoinRows(j) = sel.sub.as_ref()?.plan.as_ref() else {
        return None;
    };
    let JoinNode::Join {
        equi, expr_keys, ..
    } = &j.tree
    else {
        return None;
    };
    let ([], [e]) = (&equi[..], &expr_keys[..]) else {
        return None;
    };
    let reads_key = |expr: &secantus_pgplan::ColumnExpr| {
        let mut keys = std::collections::HashSet::new();
        secantus_pgplan::joins::expr_reads(expr, &mut keys)
            && keys.len() == 1
            && keys.contains(&s.key)
    };
    let expr = [(&e.left_column, &e.left), (&e.right_column, &e.right)]
        .into_iter()
        .find(|(column, expr)| column.is_none() && reads_key(expr))?
        .1;
    Some(HashKey {
        field: s.field.clone(),
        expr: Some((s.key.clone(), expr.clone())),
    })
}

/// Whether a WHERE equality of a column of type `pg_type` to `value` puts
/// the column itself in the constant's equivalence class (RP-1172): the
/// constant's type is in the column type's btree operator family, so the
/// operator compares the bare column (`int4 = int8`, `varchar = text`).
/// One whose column is cast first -- `a = 5.0` over an integer is
/// `(a)::numeric = 5.0` -- has the cast in the class, never the column.
/// Any type not listed answers `false`.
fn constant_in_class(pg_type: &str, value: &bson::Bson) -> bool {
    use bson::Bson as B;
    match pg_type {
        "int2" | "int4" | "int8" => matches!(value, B::Int32(_) | B::Int64(_)),
        "float4" | "float8" => matches!(value, B::Double(_) | B::Int32(_) | B::Int64(_)),
        "numeric" => matches!(value, B::Decimal128(_) | B::Int32(_) | B::Int64(_)),
        "text" | "varchar" => matches!(value, B::String(_)),
        "bool" => matches!(value, B::Boolean(_)),
        _ => false,
    }
}

/// Whether columns of these two types are of one type, or are two integer
/// types, which `integer_ops` compares with neither cast (RP-1495), or a
/// `varchar` and a `text`, which `text_ops` compares once the `varchar`
/// is relabelled as `text`, a binary-coercible cast (RP-1595).
pub(crate) fn one_equality_family(a: &str, b: &str) -> bool {
    let both = |family: &[&str]| family.contains(&a) && family.contains(&b);
    a == b || both(&["int2", "int4", "int8"]) || both(&["text", "varchar"])
}

/// A narrow join's WHERE predicate on stored field `field` as the clause
/// its side's scan is priced under. `NOT col` is the filter the one-table
/// lowering writes for it (`lower_negated`), `{col: false}`: the scan a
/// joined-rows plan prices for the same WHERE (RP-1550).
pub(crate) fn narrow_pred_clause(pred: &secantus_pgplan::JoinPred, field: String) -> Document {
    use secantus_pgplan::JoinOp;
    let op = match pred.op {
        JoinOp::Eq => "$eq",
        JoinOp::Gt => "$gt",
        JoinOp::Ge => "$gte",
        JoinOp::Lt => "$lt",
        JoinOp::Le => "$lte",
        JoinOp::NotTrue => return bson::doc! { field: false },
    };
    bson::doc! { field: { op: pred.value.clone() } }
}

/// Filter `p`'s scan by its join key's equality to `value`, the constant
/// of the key's equivalence class.
fn add_key_constant(p: &mut JoinedSide, value: bson::Bson) {
    let mut eq = Document::new();
    eq.insert(p.field.clone(), value);
    let own = std::rc::Rc::unwrap_or_clone(std::mem::take(&mut p.filter));
    p.filter = std::rc::Rc::new(if own.is_empty() {
        eq
    } else {
        bson::doc! { "$and": [bson::Bson::Document(own), eq] }
    });
}

/// The constant `filter` sets stored field `field` equal to, at its top
/// level or in a top-level `$and`: `None` where it sets none, `Some(None)`
/// where it sets several, NULL or one only a non-equality reaches.
fn key_constant(filter: &Document, field: &str) -> Option<Option<bson::Bson>> {
    let mut found: Vec<&bson::Bson> = Vec::new();
    let mut other = false;
    fn walk<'a>(d: &'a Document, field: &str, found: &mut Vec<&'a bson::Bson>, other: &mut bool) {
        for (k, v) in d {
            if k == "$and" {
                if let bson::Bson::Array(a) = v {
                    for x in a.iter().filter_map(bson::Bson::as_document) {
                        walk(x, field, found, other);
                    }
                }
            } else if k == field {
                match v {
                    bson::Bson::Document(op) if op.len() == 1 && op.contains_key("$eq") => {
                        found.push(op.get("$eq").expect("checked"));
                    }
                    // Another restriction of the key's scan beside its
                    // equality (`a = 3 and a < 10`) joins no class.
                    bson::Bson::Document(_)
                        if keeps_join_clause(&bson::doc! { k: v.clone() }, field) => {}
                    bson::Bson::Document(_) | bson::Bson::RegularExpression(_) => *other = true,
                    // `a IS NULL`, a `NullTest`: a restriction of the key's
                    // scan, never a member of its class (RP-1364).
                    bson::Bson::Null => {}
                    v => found.push(v),
                }
            }
        }
    }
    walk(filter, field, &mut found, &mut other);
    let first = found.first()?;
    let same = found
        .iter()
        .all(|v| secantus_pgplan::compare_values(v, first) == Some(std::cmp::Ordering::Equal));
    if other || !same || matches!(first, bson::Bson::Null) {
        return Some(None);
    }
    Some(Some((*first).clone()))
}

/// The WHERE conjuncts the planner already pushed into a scan: its filter
/// itself, and the single-field conjuncts of its `$and`, found by field
/// and value in constant time. Scanning the `$and` once per conjunct
/// above the join made EXPLAIN quadratic in the number of conjuncts a
/// client writes (RP-388). An `$and` nested in it is flattened, as
/// PostgreSQL's restriction list is one flat list of clauses: a `<>` is
/// lowered as its own `$and` with `$ne: null` beside it, and beside
/// another conjunct it is nested, where a top-level look missed it and
/// counted it again (RP-1139).
struct PushedConjuncts<'f> {
    filter: &'f Document,
    by_key: HashMap<(&'f str, u64), Vec<&'f bson::Bson>>,
}

impl<'f> PushedConjuncts<'f> {
    fn new(filter: &'f Document) -> Self {
        let mut by_key: HashMap<(&'f str, u64), Vec<&'f bson::Bson>> = HashMap::new();
        let mut ands: Vec<&'f bson::Array> = filter.get_array("$and").into_iter().collect();
        while let Some(items) = ands.pop() {
            for d in items.iter().filter_map(bson::Bson::as_document) {
                if let (1, Some((field, v))) = (d.len(), d.iter().next()) {
                    if field == "$and" {
                        if let bson::Bson::Array(inner) = v {
                            ands.push(inner);
                        }
                        continue;
                    }
                    by_key
                        .entry((field.as_str(), bson_value_hash(v)))
                        .or_default()
                        .push(v);
                }
            }
        }
        Self { filter, by_key }
    }

    /// `filter` is `{field: v}` itself, or holds it as one of its
    /// `$and` conjuncts, at any depth.
    fn holds(&self, field: &str, v: &bson::Bson) -> bool {
        self.filter.get(field) == Some(v)
            || self
                .by_key
                .get(&(field, bson_value_hash(v)))
                .is_some_and(|found| found.contains(&v))
    }
}

/// A hash of a BSON value that agrees with `Bson`'s `==`: values it calls
/// equal hash alike (a document's fields in any order, as `IndexMap`
/// compares them, and `-0.0` as `0.0`). Kinds it does not look into hash
/// by kind alone, which is coarse but never wrong: `holds` compares the
/// values a hash finds.
fn bson_value_hash(v: &bson::Bson) -> u64 {
    use std::hash::{Hash, Hasher};
    fn feed(v: &bson::Bson, h: &mut std::hash::DefaultHasher) {
        std::mem::discriminant(v).hash(h);
        match v {
            bson::Bson::Double(f) => (if *f == 0.0 { 0 } else { f.to_bits() }).hash(h),
            bson::Bson::String(s) | bson::Bson::Symbol(s) | bson::Bson::JavaScriptCode(s) => {
                s.hash(h)
            }
            bson::Bson::Int32(i) => i.hash(h),
            bson::Bson::Int64(i) => i.hash(h),
            bson::Bson::Boolean(b) => b.hash(h),
            bson::Bson::DateTime(d) => d.timestamp_millis().hash(h),
            bson::Bson::Decimal128(d) => d.bytes().hash(h),
            bson::Bson::ObjectId(o) => o.hash(h),
            bson::Bson::Binary(b) => b.bytes.hash(h),
            bson::Bson::Array(items) => {
                items.len().hash(h);
                for item in items {
                    feed(item, h);
                }
            }
            bson::Bson::Document(d) => {
                d.len().hash(h);
                let mut fields: u64 = 0;
                for (k, x) in d {
                    let mut one = std::hash::DefaultHasher::new();
                    k.hash(&mut one);
                    feed(x, &mut one);
                    fields = fields.wrapping_add(one.finish());
                }
                fields.hash(h);
            }
            _ => {}
        }
    }
    let mut h = std::hash::DefaultHasher::new();
    feed(v, &mut h);
    h.finish()
}

/// A join relation standing as one side of a two-table join's pricing
/// (RP-978): an inner join nested in an outer join, its cheapest path
/// priced as the two-table join it is, and the join above it priced over
/// that path as `add_paths_to_joinrel` prices one over any relation.
#[derive(Debug, Clone)]
pub(crate) struct JoinedRel {
    /// The alias of the table its join key is a column of.
    pub(crate) alias: String,
    /// Its cheapest path: `(startup, total, rows, width)`, the width its
    /// rows carry up to the join above, its clause's key among them.
    pub(crate) est: Estimate,
    /// The width of what it passes above that join: the columns the query
    /// reads (`build_joinrel_tlist` of the join above).
    pub(crate) above: i64,
    /// Its paths over an index leading with its key were weighed, and the
    /// hash join over its cheapest path kept ([`PgHandler::nested_pair_plan`]).
    pub(crate) weighed: bool,
}

impl JoinedRel {
    /// `h`, its key's table's side, as this relation: its path and width,
    /// and none of the facts only a base relation's scan has.
    fn stand_in(&self, h: &mut HashSide) {
        h.partial = crate::parallel_paths::stand_in_partial(h.partial);
        h.scan = self.est;
        h.above = self.above;
        h.index = None;
        h.one_row = false;
        h.unique = false;
        h.key_indexed = false;
        h.key_index = None;
        h.key_index_name = None;
        h.key_only_read = false;
    }
}

/// [`PgHandler::nested_pair_plan`]'s answer.
pub(crate) enum NestedPairPlan {
    /// A hash join, either side hashed, of the pair's cheapest path and the
    /// preserved table: priced as two tables are, at this total.
    Hash { total: f64 },
    /// A nested loop of the preserved table into the pair parameterized by
    /// its row.
    Param(Box<ParamPair>),
}

/// The pair probed by the preserved table's key: its other table hash
/// joined to the key table's index scan (hashed), each node's estimate one
/// run's, as PostgreSQL prints it.
pub(crate) struct ParamPair {
    pub(crate) preserved: Estimate,
    pub(crate) other: Estimate,
    pub(crate) key: Estimate,
    pub(crate) pair: Estimate,
    pub(crate) top: Estimate,
    /// The key table is the pair's left one.
    pub(crate) key_left: bool,
    /// The key table's index scan.
    pub(crate) scan: ParamScan,
}

/// One analysed side of the three-table join search (RP-1059,
/// [`PgHandler::analysed_join_side`]): its `JoinSide`, and the two-table
/// side it was built from, whose key statistics `eqjoinsel` and
/// `mergejoinscansel` read.
pub(crate) struct AnalysedSide {
    pub(crate) side: secantus_pgplan::joincost::JoinSide,
    hash: HashSide,
}

/// One of [`AnalysedSide::probes`]: the scan, which of the other side's
/// tables probes it, and whether it is a bitmap heap scan.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SideProbe {
    pub(crate) probe: secantus_pgplan::joincost::ProbePath,
    pub(crate) by: usize,
    pub(crate) bitmap: bool,
}

impl AnalysedSide {
    /// The key's statistics as `eqjoinsel` reads them.
    pub(crate) fn key_stats(&self) -> secantus_pgplan::joincost::KeyStats<'_> {
        secantus_pgplan::joincost::KeyStats {
            ndistinct: self.hash.stats.0,
            default_ndistinct: false,
            null_frac: self.hash.stats.1,
            mcv: &self.hash.stats.2,
        }
    }

    /// The index its ordered path reads, and whether that scan is
    /// index-only, where one plain B-tree leads with the key (RP-1059).
    pub(crate) fn ordered_index(&self) -> Option<(String, bool)> {
        self.hash.key_index.as_ref()?;
        Some((self.hash.key_index_name.clone()?, self.hash.key_only_read))
    }

    /// The index its probed scans read, whether an index scan of it is
    /// index-only, and whether its own WHERE reads a column the index
    /// holds (a further index qual of those scans, RP-1059).
    pub(crate) fn probe_index(&self) -> Option<(String, bool, bool)> {
        let k = self.hash.key_index.as_ref()?;
        let own = k.quals.iter().any(|(f, _)| k.index.columns.contains(f));
        let name = self.hash.key_index_name.clone()?;
        Some((name, self.hash.key_only_read, own))
    }

    /// Its scans probed by one of `others`' keys, each the other side's
    /// table and whether the join's own clause is the one between them
    /// (`ProbePath::enforces`): those `add_path` keeps beside its
    /// unparameterized ones, with which of `others` probes each and
    /// whether it is a bitmap heap scan (RP-1059); and its rows' width.
    /// `None` where its index's scans are not modelled.
    pub(crate) fn probes(
        &self,
        others: &[(&AnalysedSide, bool)],
        memoize: bool,
    ) -> Option<(Vec<SideProbe>, i64)> {
        let mut paths = whole_paths(&self.hash, 0)?;
        let mut bitmap = vec![false; paths.len()];
        for (i, (other, _)) in others.iter().enumerate() {
            let probed = probe_paths(&self.hash, &other.hash, 1 << i, None)?;
            // The index scan, then the bitmap heap scan.
            bitmap.extend((0..probed.len()).map(|n| n == 1));
            paths.extend(probed);
        }
        let (kept, ..) = secantus_pgplan::joincost::base_pathlist(&paths, false)?;
        let probes = kept
            .into_iter()
            .filter(|&i| paths[i].req_outer != 0)
            .map(|i| {
                let by = paths[i].req_outer.trailing_zeros() as usize;
                let mut path = paths[i];
                if !memoize {
                    path.memo_key = None;
                }
                SideProbe {
                    probe: secantus_pgplan::joincost::ProbePath {
                        path,
                        enforces: others[by].1,
                    },
                    by,
                    bitmap: bitmap[i],
                }
            })
            .collect();
        Some((probes, self.hash.scan.3))
    }

    /// Whether the LEFT join of `s` to the pair of `a` and `b` runs as the
    /// nested loop [`nested_search`] finds; `key` is the pair's table its
    /// clause reads, under that clause.
    pub(crate) fn nested_param_loop(
        (a, b): (&AnalysedSide, &AnalysedSide),
        s: &AnalysedSide,
        key: &AnalysedSide,
        key_first: bool,
        same_key: bool,
    ) -> bool {
        let width = a.hash.scan.3 + b.hash.scan.3;
        let sides = [a, b, s, key];
        if sides.iter().any(|x| x.hash.index.is_some()) {
            return false;
        }
        let found = nested_search(
            &a.hash,
            &b.hash,
            &s.hash,
            &key.hash,
            (key_first, same_key),
            width,
        );
        matches!(
            found,
            Some(NestedSearch {
                plan: NestedPlan::Param { .. },
                ..
            })
        )
    }

    /// The index its cheapest scan reads, `None` for a sequential scan.
    /// Never an index-only scan: a side whose WHERE an index covers with
    /// its reads is not priced (`index_scan_estimate`).
    pub(crate) fn scan_index(&self) -> Option<String> {
        self.hash.index.as_ref().map(|ix| ix.name.clone())
    }

    /// `mergejoinscansel` of a merge join of this key with `other`'s:
    /// `None` where it is not modelled (a key whose place in a histogram
    /// bin is not read, `merge_column`).
    pub(crate) fn merge_scansel(&self, other: &AnalysedSide) -> Option<(f64, f64, f64, f64)> {
        if self.hash.pg_type != other.hash.pg_type {
            return None;
        }
        secantus_pgplan::joincost::mergejoinscansel(
            &merge_column(&self.hash)?,
            &merge_column(&other.hash)?,
        )
    }
}

struct HashSide {
    scan: Estimate,
    /// The index path the scan is, when it is one (RP-369): a plain Index
    /// Scan, or any kind where the side was built with
    /// [`PgHandler::fixed_side`] (RP-1149).
    index: Option<ScanIndex>,
    /// Its WHERE fixes a unique index's columns: at most one row, so a
    /// join with it inner is `inner_unique` (RP-369).
    one_row: bool,
    above: i64,
    pg_type: String,
    /// The collation its key compares under ([`PgHandler::column_collation`]);
    /// `None` for a key whose type has none.
    collation: Option<String>,
    stats: (f64, f64, Vec<(Vec<u8>, f32)>),
    unique: bool,
    tuples: f64,
    /// The key column's statistics and how its keys order, for the merge
    /// path's `mergejoinscansel` (RP-366).
    column: Option<(
        secantus_pgplan::hashagg::ColumnStats,
        secantus_pgplan::colstats::Slots,
    )>,
    numeric: bool,
    ordered: bool,
    /// A B-tree index leads with the key: a merge could read it presorted,
    /// which is not modelled.
    key_indexed: bool,
    /// That index, as `cost_index` sizes it over the analysed table, for
    /// the whole-index and parameterized scans a join on a unique key
    /// weighs (RP-377). `None` where it is not one plain B-tree.
    key_index: Option<KeyIndex>,
    /// That index's name, where one index leads with the key (RP-401).
    key_index_name: Option<String>,
    /// The operators its side of the join clause evaluates, and whether
    /// its distinct count is the 200 default: an expression's, which has
    /// no statistics (RP-981).
    key_ops: f64,
    /// Its key is an expression, whatever it costs: a COALESCE over the
    /// column evaluates no operator, and still has no statistics (RP-1393).
    key_expr: bool,
    default_nd: bool,
    /// The distinct count `estimate_num_groups` finds for the key (a
    /// Memoize's cache keys): its column's, and over an expression still
    /// the one column it reads (`pull_var_clause`), not the 200 default
    /// `eqjoinsel` takes (RP-1032).
    group_nd: (f64, bool),
    /// Its table was never analysed (RP-1019): no statistics for the key,
    /// so `mergejoinscansel` keeps its defaults and reads it whole.
    no_stats: bool,
    /// Its scan reads no column but its key: an index on the key serves
    /// it index-only (`check_index_only`).
    key_only_read: bool,
    /// The rows of the base relation its key's column is in, which a hash
    /// bucket's size scales its distinct count by
    /// (`estimate_hash_bucket_stats`): the scan's own rows, and for a
    /// joined relation standing as this side ([`JoinedRel`]) still the
    /// base table's, as `examine_variable` finds the column there.
    rel_rows: f64,
    /// Its relation's partial path, while a parallel weighing runs
    /// (RP-1706): the side's own table's, `Unknown` for anything standing
    /// in for it.
    partial: crate::parallel_paths::PartialRel,
}

impl HashSide {
    /// Whether its scan is a plain Index Scan of the one index leading
    /// with its key: the side is already in the key's order (RP-978).
    fn reads_key_index(&self) -> bool {
        self.index
            .as_ref()
            .is_some_and(|ix| ix.bitmap.is_none() && Some(&ix.name) == self.key_index_name.as_ref())
    }
}

/// A join key's B-tree index over an analysed table (RP-377): the table
/// and index as `cost_index` reads them, the side's own WHERE quals (each
/// checked on every row fetched), its key's distinct count and the
/// table's rows its WHERE keeps.
struct KeyIndex {
    rel: secantus_pgplan::costsize::Rel,
    index: secantus_pgplan::costsize::Index,
    quals: Vec<(String, secantus_pgplan::costsize::Qual)>,
    ndistinct: f64,
    /// `scan.2 / tuples`: the WHERE's selectivity.
    where_sel: f64,
    /// The heap's all-visible fraction (`allvisfrac`), the pages an
    /// index-only scan does not fetch.
    allvisfrac: f64,
}

/// [`PgHandler::nest_loop_estimate`]'s answer: the plan, the two scans'
/// and the join's estimates, the inner's parameterized index scan, and
/// each side's index path (the join's left side, then its right) where
/// its own cheapest path is one: a LEFT join's preserved side (RP-354), or
/// a side no join clause can parameterize (RP-1068).
pub(crate) type NestLoopEstimate = (
    secantus_pgplan::joincost::NestLoopPlan,
    Estimate,
    Estimate,
    Estimate,
    Option<ParamScan>,
    [Option<ScanIndex>; 2],
);

/// `neqjoinsel` of a `<>` (or IS DISTINCT FROM) between two analysed
/// columns: one minus `eqjoinsel` over their statistics. Two integer
/// types compare through their cross-type operator (`int48ne`):
/// `eqjoinsel` matches their MCVs by value, which their shared `int_key`
/// encoding does byte for byte. Any other pair of types is not estimated.
fn neqjoinsel(x: &AnalysedKey, y: &AnalysedKey) -> Option<f64> {
    if x.column.pg_type != y.column.pg_type {
        let oid = |k: &AnalysedKey| secantus_pgplan::pgtypes::oid_of_name(&k.column.pg_type);
        let (lt, rt) = (oid(x)?, oid(y)?);
        let integer = |t: i64| matches!(t, 20 | 21 | 23);
        if !(integer(lt) && integer(rt) && ne_operator_exists(lt, rt)) {
            return None;
        }
    }
    fn key(s: &AnalysedKey) -> secantus_pgplan::joincost::KeyStats<'_> {
        secantus_pgplan::joincost::KeyStats {
            ndistinct: s.ndistinct,
            default_ndistinct: false,
            null_frac: s.null_frac,
            mcv: &s.mcv,
        }
    }
    let eq = secantus_pgplan::joincost::eqjoinsel_inner(&key(x), &key(y));
    Some(1.0 - eq.clamp(0.0, 1.0))
}

/// `neqjoinsel` of a `<>` between two joined keys of which one or both is
/// cast: a cast key is an expression with no statistics, its distinct
/// count `get_variable_numdistinct`'s default, no NULLs and no MCV list
/// (`examine_variable`). Operands of two types compare through
/// PostgreSQL's cross-type operator (`int48ne`) where one takes them as
/// they are; one that coerces an operand first (`int4 <> numeric`) is not
/// estimated. A cast key has no MCV list, so `eqjoinsel` never compares
/// values.
fn neqjoinsel_cast(
    h: &PgHandler,
    key_columns: &[(String, String, String)],
    l: &secantus_pgplan::joins::CastKey,
    r: &secantus_pgplan::joins::CastKey,
) -> Option<f64> {
    let (x, y) = (
        ne_operand(h, key_columns, l)?,
        ne_operand(h, key_columns, r)?,
    );
    if x.type_oid != y.type_oid && !ne_operator_exists(x.type_oid, y.type_oid) {
        return None;
    }
    let eq = secantus_pgplan::joincost::eqjoinsel_inner(&x.stats(), &y.stats());
    Some(1.0 - eq.clamp(0.0, 1.0))
}

/// [`PgHandler::nest_loop_chain_estimate`]'s answer: a table by its
/// index in the written chain, or a Nested Loop over two subtrees, left
/// and right as the join tree lists them (RP-919).
#[derive(Debug, Clone)]
pub(crate) enum NestLoopTree {
    Leaf(usize),
    Join(Box<NestLoopLevel>, Box<NestLoopTree>, Box<NestLoopTree>),
}

impl NestLoopTree {
    /// The written chain: left-deep, its tables in FROM order.
    fn is_written(&self) -> bool {
        fn walk(t: &NestLoopTree, next: &mut usize) -> bool {
            match t {
                NestLoopTree::Leaf(i) => {
                    let ok = *i == *next;
                    *next += 1;
                    ok
                }
                NestLoopTree::Join(_, l, r) => {
                    matches!(**r, NestLoopTree::Leaf(_)) && walk(l, next) && walk(r, next)
                }
            }
        }
        walk(self, &mut 0)
    }
}

/// One Nested Loop of [`PgHandler::nest_loop_chain_estimate`]'s answer:
/// its plan and its two inputs' and its own estimates, its inputs in the
/// order the join tree lists them.
pub(crate) type NestLoopLevel = (
    secantus_pgplan::joincost::NestLoopPlan,
    Estimate,
    Estimate,
    Estimate,
    Option<ParamScan>,
);

/// A nested loop's side as [`PgHandler::nest_loop_estimate`] reads it: its
/// table, each key with its stored field and SQL column, and the stored
/// fields its scan reads.
struct SideLeaf {
    table: String,
    keys: Vec<(String, String, String)>,
    read: Vec<String>,
    /// The side's own restriction: a parameterized scan of it takes those
    /// on the column the join bounds that are index quals in its Index
    /// Cond (RP-979, RP-1124), and checks the rest on each row it fetches
    /// (RP-918, RP-1244).
    quals: Vec<(String, costsize::Qual)>,
    /// By stored field, the selectivity of those of `quals` that are index
    /// quals (`MeasuredWhere::index_selectivity`); empty for a table never
    /// analysed, whose parameterized scan is not priced.
    index_sel: HashMap<String, f64>,
}

/// Whether a side's own quals are all constant bounds (`>`, `<`, ...) or
/// equalities of one column: an index scan bounded on that column by the
/// join takes them as index quals beside the join clause (RP-979,
/// RP-1124), `clauselist_selectivity` over them all.
fn own_bounds_only(quals: &[(String, costsize::Qual)]) -> bool {
    !quals.is_empty()
        && quals.iter().all(|(f, q)| {
            *f == quals[0].0 && matches!(q, costsize::Qual::Range(_) | costsize::Qual::Eq)
        })
}

/// An operand of a `<>` between joined keys, for `eqjoinsel` and
/// `var_eq_non_const`: its column's statistics, whether it is a cast of
/// the column -- an expression `examine_variable` finds no statistics for
/// -- and the type it compares as.
struct NeOperand {
    key: AnalysedKey,
    cast: bool,
    type_oid: i64,
}

impl NeOperand {
    /// `get_variable_numdistinct` of a cast key: no statistics, so the
    /// table's rows where fewer than `DEFAULT_NUM_DISTINCT`, else that
    /// default.
    fn expression_ndistinct(&self) -> (f64, bool) {
        let tuples = self.key.tuples;
        if tuples <= 0.0 || tuples >= 200.0 {
            (200.0, true)
        } else {
            (costsize::clamp_row_est(tuples), false)
        }
    }

    fn stats(&self) -> secantus_pgplan::joincost::KeyStats<'_> {
        if self.cast {
            let (ndistinct, default_ndistinct) = self.expression_ndistinct();
            secantus_pgplan::joincost::KeyStats {
                ndistinct,
                default_ndistinct,
                null_frac: 0.0,
                mcv: &[],
            }
        } else {
            secantus_pgplan::joincost::KeyStats {
                ndistinct: self.key.ndistinct,
                default_ndistinct: false,
                null_frac: self.key.null_frac,
                mcv: &self.key.mcv,
            }
        }
    }

    /// `var_eq_non_const` negated: the fraction of this side's rows
    /// unequal to a value of the other side's, a pseudo-constant here.
    fn not_equal_non_const(&self) -> f64 {
        let (selec, null_frac) = if self.cast {
            (1.0 / self.expression_ndistinct().0, 0.0)
        } else {
            let k = &self.key;
            let selec = if k.unique && k.tuples >= 1.0 {
                1.0 / k.tuples
            } else {
                let mut selec = 1.0 - k.null_frac;
                if k.ndistinct > 1.0 {
                    selec /= k.ndistinct;
                }
                // Never more than the most common value's frequency.
                if let Some((_, first)) = k.mcv.first() {
                    selec = selec.min(f64::from(*first));
                }
                selec
            };
            (selec, k.null_frac)
        };
        (1.0 - selec - null_frac).clamp(0.0, 1.0)
    }
}

/// Does a built-in `<>` take a left operand of type `l` and a right one of
/// type `r` exactly, both built-in oids -- a cross-type operator such as
/// `int48ne` that `oper_select_candidate` picks with no coercion?
fn ne_operator_exists(l: i64, r: i64) -> bool {
    use secantus_pgplan::pgtypes::name_of_oid;
    match (name_of_oid(l), name_of_oid(r)) {
        (Some(l), Some(r)) => {
            secantus_pgplan::binary_operator_result("<>", l, r).is_some_and(|t| t == "bool")
        }
        _ => false,
    }
}

/// `o`'s table, statistics and compared type. `None` where its column was
/// never analysed or its type is not a built-in one.
fn ne_operand(
    h: &PgHandler,
    key_columns: &[(String, String, String)],
    o: &secantus_pgplan::joins::CastKey,
) -> Option<NeOperand> {
    let (_, table, field) = key_columns.iter().find(|(c, _, _)| *c == o.key)?;
    let key = h.analysed_key(table, field)?;
    let type_oid = match o.cast {
        Some(t) => t,
        None => secantus_pgplan::pgtypes::oid_of_name(&key.column.pg_type)?,
    };
    Some(NeOperand {
        key,
        cast: o.cast.is_some(),
        type_oid,
    })
}

/// `clauselist_selectivity` of the join clauses `filters` with `varRelid`
/// `leaf`'s relation, as `get_parameterized_baserel_size` estimates the
/// rows of a scan of it parameterized by the other side (RP-354): each
/// clause a restriction of `leaf`, the other side's value a
/// pseudo-constant. An inequality is `DEFAULT_INEQ_SEL` (`scalarineqsel`
/// with no constant to compare against); a `<>` is `var_eq_non_const`
/// negated over `leaf`'s operand. `None` for any other clause.
fn param_selectivity(
    h: &PgHandler,
    leaf: &SideLeaf,
    filters: &[&secantus_pgplan::joins::JoinFilter],
    key_columns: &[(String, String, String)],
) -> Option<f64> {
    use secantus_pgplan::joins::{CastKey, FilterKind};
    let mine = |o: &CastKey| leaf.keys.iter().any(|(k, _, _)| *k == o.key);
    let mut sel = 1.0_f64;
    for f in filters {
        sel *= match &f.kind {
            FilterKind::Inequality => 1.0 / 3.0,
            FilterKind::NotEqual(..) | FilterKind::NotEqualCast(..) => {
                let (l, r) = match &f.kind {
                    FilterKind::NotEqual(l, r) => (
                        CastKey {
                            key: l.clone(),
                            cast: None,
                        },
                        CastKey {
                            key: r.clone(),
                            cast: None,
                        },
                    ),
                    FilterKind::NotEqualCast(l, r) => (l.clone(), r.clone()),
                    _ => unreachable!("matched above"),
                };
                let own = match (mine(&l), mine(&r)) {
                    (true, false) => l,
                    (false, true) => r,
                    _ => return None,
                };
                ne_operand(h, key_columns, &own)?.not_equal_non_const()
            }
            // Moved into the inner's scan, a restriction of it
            // (`varRelid`): `examine_variable` takes the expression for the
            // inner relation's, with no statistics, `get_variable_numdistinct`
            // its tuples where fewer than `DEFAULT_NUM_DISTINCT`, else that
            // default; `var_eq_const` one over that (RP-1946).
            FilterKind::ExprConst { negate } => {
                let count = h
                    .storage
                    .count_matching(h.db(), &leaf.table, &Document::new(), None)
                    .ok()?;
                let tuples = h.planner_table(&leaf.table, count)?.tuples;
                let nd = if tuples > 0.0 && tuples < secantus_pgplan::colstats::DEFAULT_NUM_DISTINCT
                {
                    costsize::clamp_row_est(tuples)
                } else {
                    secantus_pgplan::colstats::DEFAULT_NUM_DISTINCT
                };
                if *negate {
                    1.0 - 1.0 / nd
                } else {
                    1.0 / nd
                }
            }
            _ => return None,
        };
    }
    Some(sel)
}

/// A nested loop's inner index scan parameterized by the outer row
/// (RP-354): the index, the scan's alias, and the column whose join
/// clause is its `Index Cond`.
#[derive(Debug, Clone)]
pub(crate) struct ParamScan {
    pub index: String,
    pub alias: String,
    pub column: String,
    /// Read index-only: the index holds every column the side reads.
    pub index_only: bool,
    /// The stored fields the scan returns (its relation's `reltarget`),
    /// which a Memoize over it stores a row of each.
    pub read: Vec<String>,
    /// Under a Memoize (RP-916): the Memoize's `(startup, total)`.
    pub memoize: Option<(f64, f64)>,
    /// Read as a Bitmap Heap Scan over a Bitmap Index Scan (RP-1616): the
    /// Bitmap Index Scan's `(total, rows)`, as `create_bitmap_subplan`
    /// prints it; `None` for an index scan.
    pub bitmap: Option<(f64, f64)>,
}

enum ParamFound {
    None,
    Unmodelled,
    Scan(secantus_pgplan::joincost::ParamInner, Box<ParamScan>),
}

/// Whether the built-in type `oid` has hash support (`lookup_type_cache`'s
/// `TYPECACHE_HASH_PROC`: a default hash operator class, its own or a
/// binary-coercible type's). `None` for a type this does not know the
/// answer for: a user's type, or one a polymorphic class (`array_ops`,
/// `enum_ops`, ...) could serve.
fn hash_support(oid: i64) -> Option<bool> {
    /// `HASH_AM_OID`.
    const HASH_AM: i64 = 405;
    if crate::catalog_reads::default_opclass(oid, HASH_AM) != 0 {
        return Some(true);
    }
    // json, xml and the geometric types: no hash operator class at all.
    matches!(oid, 114 | 142 | 600 | 601 | 602 | 603 | 604 | 628 | 718).then_some(false)
}

/// One analysed column's statistics (`PgHandler::analysed_key`).
/// A join key of a table never analysed ([`PgHandler::unanalysed_key`]).
struct UnanalysedKey {
    tuples: f64,
    column: secantus_pgcatalog::Column,
    unique: bool,
    ndistinct: f64,
    default_nd: bool,
}

struct AnalysedKey {
    tuples: f64,
    column: secantus_pgcatalog::Column,
    stats: secantus_pgplan::hashagg::ColumnStats,
    slots: Option<secantus_pgplan::colstats::Slots>,
    unique: bool,
    ndistinct: f64,
    null_frac: f64,
    mcv: Vec<(Vec<u8>, f32)>,
}

/// [`PgHandler::semi_join_estimate`]'s answer: the outer scan's, the
/// inner scan's and the join's estimates, the inner side's `HashAggregate`
/// where it is unique-ified, and the index the inner scan reads.
pub(crate) type SemiJoinEstimate = (
    Estimate,
    Estimate,
    Estimate,
    Option<Estimate>,
    Option<ScanIndex>,
);

/// The most further equality clauses [`hash_join_of`] prices.
const MORE_HASH_CLAUSES: usize = 3;

/// The Hash Semi Join of `a`, the outer side, to `b` hashed (RP-411):
/// `final_cost_hashjoin`'s JOIN_SEMI over `compute_semi_anti_join_factors`
/// (`eqjoinsel_semi` the outer match fraction, `eqjoinsel_inner` over the
/// inner rows the match count), its rows the outer rows with a match
/// (`calc_joinrel_size_estimate`). PostgreSQL 15 hashes only the inner
/// side of a semi join. `add_path` also weighs a merge or nested-loop semi
/// join and the inner join of the inner side made unique
/// (`create_unique_path`). The last is priced where it is hashed on the
/// `HashAggregate` of the inner side (the second value, that aggregate's
/// estimate, when it is the cheaper path); the rest are not, so a hash
/// join is answered only where it is cheaper than a lower bound of each:
/// the two Sorts a merge must start with, the outer scan and the inner
/// rescans a nested loop pays for each unmatched outer row, and the outer
/// scan and the inner side's `HashAggregate` any join of the unique-ified
/// side reads. An outer side read through an index is not priced; the
/// inner one is (its index the join estimate's second).
fn hash_semi_join_of(
    a: HashSide,
    b: HashSide,
    group_nd: f64,
) -> Option<(JoinEstimate, Option<Estimate>)> {
    use secantus_pgplan::joincost::{self, JoinSide, KeyStats};
    const CPU_OPERATOR_COST: f64 = 0.0025;
    const CPU_TUPLE_COST: f64 = 0.01;
    let (a, b) = under_clause_collation(a, b)?;
    if !hash_key_types_match(&a, &b) || a.index.is_some() || a.key_indexed || b.key_indexed {
        return None;
    }
    fn key(s: &HashSide) -> KeyStats<'_> {
        KeyStats {
            ndistinct: s.stats.0,
            default_ndistinct: s.default_nd,
            null_frac: s.stats.1,
            mcv: &s.stats.2,
        }
    }
    let (ka, kb) = (key(&a), key(&b));
    let side = |s: &HashSide| JoinSide {
        rows: s.scan.2,
        tuples: s.tuples,
        scan: (s.scan.0, s.scan.1),
        startup_scan: (s.scan.0, s.scan.1),
        ordered: None,
        scan_ordered: false,
        unique: false,
        ndistinct: s.stats.0,
        default_ndistinct: s.default_nd,
        // An expression key's operators, charged with the clause's `=`.
        key_ops: s.key_ops,
        rel_rows: s.scan.2,
        width: Some(s.scan.3),
        extra: joincost::ExtraKeys::default(),
        null_frac: 0.0,
        mcv_freq: 0.0,
        markable: true,
    };
    let (outer, inner) = (side(&a), side(&b));
    let nselec = joincost::eqjoinsel_inner(&ka, &kb);
    let jselec = joincost::clamp_semi_selec(
        joincost::eqjoinsel_semi(&ka, &kb, inner.rows),
        nselec,
        inner.rows,
    );
    let match_count = if jselec > 0.0 {
        (nselec * inner.rows / jselec).max(1.0)
    } else {
        1.0
    };
    let (startup, total) =
        joincost::hash_semi_join(&outer, &inner, nselec, (jselec, match_count), &[kb]);
    let sorts = joincost::cost_sort(a.scan.1, a.scan.2, a.scan.3, None).0
        + joincost::cost_sort(b.scan.1, b.scan.2, b.scan.3, None).0;
    // A nested loop's unmatched outer rows read the whole inner side, its
    // matched ones `2 / (match_count + 1)` of it (`initial_cost_nestloop`).
    let matched = (outer.rows * jselec).round();
    let scanned = (outer.rows - matched) + matched * 2.0 / (match_count + 1.0);
    let nest_loop = a.scan.1 + b.scan.1 + scanned * CPU_OPERATOR_COST * inner.rows;
    // The inner join of the inner side made unique on its key
    // (`create_unique_path`, a `HashAggregate`: `cost_agg`'s AGG_HASHED,
    // one grouping column). Hashed, it is `inner_unique`, which
    // `final_cost_hashjoin` prices as a semi join is priced, over the
    // aggregate's rows; the outer side hashed, a plain hash join. A merge
    // must still sort the outer side, and a nested loop evaluates the
    // clause on every pair of rows: bounds of those.
    // `estimate_num_groups`: the key's distinct values scaled down to the
    // rows the inner side's own WHERE keeps.
    // An expression's groups are its column's (`estimate_num_groups` over
    // the Vars it reads).
    let mut reldistinct = group_nd.min(b.tuples);
    if reldistinct > 0.0 && inner.rows < b.tuples {
        reldistinct *= 1.0 - ((b.tuples - inner.rows) / b.tuples).powf(b.tuples / reldistinct);
    }
    let groups = costsize::clamp_row_est(costsize::clamp_row_est(reldistinct).min(inner.rows));
    let agg_startup = b.scan.1 + CPU_OPERATOR_COST * inner.rows;
    let agg = (agg_startup, agg_startup + CPU_TUPLE_COST * groups);
    let bounds = [
        joincost::cost_sort(a.scan.1, a.scan.2, a.scan.3, None).0 + agg.1,
        a.scan.1 + agg.1 + outer.rows * groups * CPU_OPERATOR_COST,
    ];
    let unique = JoinSide {
        rows: groups,
        scan: agg,
        startup_scan: agg,
        rel_rows: groups,
        ..side(&b)
    };
    let (u_startup, via_unique) =
        joincost::hash_join_over_unique_path(&outer, &unique, nselec, (jselec, match_count), &[kb]);
    // The outer side hashed under the aggregate's rows: an inner join on
    // a side not known unique (one that is is not modelled here).
    if a.unique {
        return None;
    }
    let (_, outer_hashed) = joincost::hash_join_stats(&unique, &outer, nselec, &[ka]);
    // `add_path` keeps the cheapest; ties go to the path added first, the
    // semi join.
    let via = via_unique < total;
    let (startup, total) = if via {
        (u_startup, via_unique)
    } else {
        (startup, total)
    };
    if total >= sorts
        || total >= nest_loop
        || total >= outer_hashed
        || bounds.iter().any(|b| total >= *b)
    {
        return None;
    }
    let rows = costsize::clamp_row_est(outer.rows * jselec);
    Some((
        (
            a.scan,
            b.scan,
            (startup, total, rows, a.above),
            JoinPick::Hash { swap: false },
            [a.index, b.index],
        ),
        via.then_some((agg.0, agg.1, groups, b.scan.3)),
    ))
}

/// A FULL join of two priced sides on their one join clause (RP-1297):
/// `add_paths_to_joinrel` for `JOIN_FULL`, each side outer in turn --
/// the merge join of both inputs sorted (`sort_inner_and_outer`), merge
/// joins over an outer read in the key's order through its B-tree with the
/// inner sorted or presorted (`match_unsorted_outer`, whose nested loops a
/// FULL join cannot use), then the hash join -- and the cheapest of the
/// paths `add_path` keeps (`set_cheapest`). A FULL merge reads both inputs
/// whole (`initial_cost_mergejoin` takes no `mergejoinscansel` for it), and
/// the join keeps at least every row of either side
/// (`calc_joinrel_size_estimate`). The clause's selectivity is
/// `eqjoinsel` over both keys' statistics, their MCV lists matched where a
/// column key has one (RP-1356); an expression key has none.
/// Beside a join filter (`filter`, RP-1240) only the hash joins are paths
/// (`select_mergejoin_clauses`), which check it on each tuple the clause
/// passes, and it scales the rows before they are clamped to a side's.
fn hash_full_join_of(a: HashSide, b: HashSide, filter: JoinFilterCost) -> Option<JoinEstimate> {
    use secantus_pgplan::joincost::{
        self, base_pathlist, InPath, JoinMethod, JoinRel, JoinSide, KeyStats, RelPaths,
    };
    let (a, b) = under_clause_collation(a, b)?;
    if !hash_key_types_match(&a, &b) {
        return None;
    }
    // The join clause's class (`Search`'s numbering, as
    // `unique_key_other_paths` keys it).
    const CLASS: usize = 2;
    let side = |s: &HashSide| JoinSide {
        rows: s.scan.2,
        tuples: s.tuples,
        scan: (s.scan.0, s.scan.1),
        startup_scan: (s.scan.0, s.scan.1),
        ordered: None,
        scan_ordered: false,
        // `innerrel_is_unique` holds for a FULL join too.
        unique: s.one_row || s.unique,
        ndistinct: s.stats.0,
        default_ndistinct: s.default_nd,
        key_ops: s.key_ops,
        rel_rows: s.rel_rows,
        width: Some(s.scan.3),
        extra: joincost::ExtraKeys::default(),
        null_frac: s.stats.1,
        mcv_freq: s.stats.2.first().map_or(0.0, |m| f64::from(m.1)),
        markable: true,
    };
    // Each side's pathlist: its cheapest scan, and for a key a B-tree
    // leads with, that index read whole in the key's order. A FULL join
    // takes no path parameterized by the other side.
    let paths = |s: &HashSide| -> Option<Vec<InPath>> {
        let mut out = vec![InPath::scan(s.scan.0, s.scan.1, s.scan.2, None)];
        if s.key_indexed {
            let k = s.key_index.as_ref()?;
            if s.reads_key_index() {
                out[0] = InPath::scan(s.scan.0, s.scan.1, s.scan.2, Some(CLASS));
            } else {
                let (st, tt) = costsize::ordered_index_scan_with(
                    &k.rel,
                    &k.index,
                    &k.quals,
                    costsize::ColSel::Ndistinct(k.ndistinct),
                );
                out.push(InPath::scan(st, tt, s.scan.2, Some(CLASS)));
            }
        }
        Some(out)
    };
    let (side_a, side_b) = (side(&a), side(&b));
    let (pa, pb) = (paths(&a)?, paths(&b)?);
    let (ka, ta, sa) = base_pathlist(&pa, false)?;
    let (kb, tb, sb) = base_pathlist(&pb, false)?;
    let pa: Vec<InPath> = ka.iter().map(|&i| pa[i]).collect();
    let pb: Vec<InPath> = kb.iter().map(|&i| pb[i]).collect();
    let rel_paths =
        |side: JoinSide, paths, (cheapest_total, cheapest_startup), s: &HashSide, bit| RelPaths {
            side,
            paths,
            cheapest_total,
            cheapest_startup,
            set: bit,
            width: s.scan.3,
            unique: side.unique,
            key_table: bit,
        };
    let ra = rel_paths(side_a, &pa, (ta, sa), &a, 1);
    let rb = rel_paths(side_b, &pb, (tb, sb), &b, 2);
    fn key(s: &HashSide) -> KeyStats<'_> {
        KeyStats {
            ndistinct: s.stats.0,
            default_ndistinct: s.default_nd,
            null_frac: s.stats.1,
            mcv: &s.stats.2,
        }
    }
    let selectivity = joincost::eqjoinsel_inner(&key(&a), &key(&b));
    let rows = costsize::clamp_row_est(
        (side_a.rows * side_b.rows * (selectivity * filter.selectivity))
            .max(side_a.rows)
            .max(side_b.rows),
    );
    let mut rel = JoinRel::new(false);
    let join_filter = (filter.count != 0)
        .then_some((filter.ops * costsize::CPU_OPERATOR_COST, filter.selectivity));
    rel.add_full_paths_general(
        0,
        Some(CLASS),
        Some(CLASS),
        &ra,
        &rb,
        rows,
        join_filter,
        Some(selectivity),
    );
    let (cheapest, _) = rel.set_cheapest()?;
    let best = rel.pathlist().get(cheapest).copied()?;
    let width = a.above + b.above;
    let join = (best.startup, best.total, rows, width);
    let (pick, b_first, by_index) = match best.method {
        JoinMethod::HashFullA => (JoinPick::Hash { swap: false }, false, (false, false)),
        JoinMethod::HashFullB => (JoinPick::Hash { swap: true }, true, (false, false)),
        JoinMethod::MergeFullA {
            a_by_index,
            b_by_index,
        }
        | JoinMethod::MergeFullB {
            a_by_index,
            b_by_index,
        } => {
            let b_outer = matches!(best.method, JoinMethod::MergeFullB { .. });
            let plan = rel.merge_plan(&best, &ra, &rb, false)?;
            let (first, second) = if b_outer { (&b, &a) } else { (&a, &b) };
            let index_only = (
                plan.presorted.0 && first.key_only_read,
                plan.presorted.1 && second.key_only_read,
            );
            (
                JoinPick::Merge {
                    b_outer,
                    plan,
                    index_only,
                },
                b_outer,
                (a_by_index, b_by_index),
            )
        }
        _ => return None,
    };
    // A side read in the key's order through its index names it.
    let index = |s: &HashSide, presorted: bool| {
        if presorted {
            s.key_index_name.clone().map(ScanIndex::plain)
        } else {
            s.index.clone()
        }
    };
    let (ia, ib) = (index(&a, by_index.0), index(&b, by_index.1));
    Some(if b_first {
        (b.scan, a.scan, join, pick, [ib, ia])
    } else {
        (a.scan, b.scan, join, pick, [ia, ib])
    })
}

/// The anti join of `a`, the preserved side, to `b` (RP-908), the path
/// `set_cheapest` takes of the Hash Anti Join and the nested loop probing
/// `b`'s index. The hash join hashes `b`, as PostgreSQL 15 hashes only the
/// nullable side of an anti join: `final_cost_hashjoin`'s JOIN_ANTI over
/// `compute_semi_anti_join_factors` (`eqjoinsel_semi` the outer match
/// fraction, `eqjoinsel_inner` over the inner rows the match count), its
/// rows the outer rows matching none (`calc_joinrel_size_estimate`).
/// Under a LIMIT of `limit`'s `(count, offset)` the path is the one
/// `get_cheapest_fractional_path` takes of those it weighs (RP-1466).
///
/// Over a nullable side whose key a B-tree leads with (a primary key,
/// RP-1133), `match_unsorted_outer` probes the index once an outer row, by
/// an index scan and by a bitmap heap scan
/// ([`joincost::nest_loop_anti_param`]). The index scan's loop is
/// [`JoinPick::NestParam`] where it is the cheapest path (RP-1295); the
/// bitmap one is not drawn, so nothing is priced where it is. The loop
/// over the nullable side's cheapest path, or a Material of it
/// ([`joincost::cheapest_nest_loop_anti`]), is [`JoinPick::Nest`].
///
/// PostgreSQL also weighs a Merge Anti Join, sorting both sides
/// (`sort_inner_and_outer`), priced where neither key leads an index and
/// the one clause is the join's only qual (RP-1389). Elsewhere a path is
/// answered only where it is cheaper than the inputs a merge must start
/// with, so no merge can beat it. A preserved side read through an index
/// for its own WHERE is not priced.
///
/// Its join filters are `filter` (RP-1237): one more of its quals each, so
/// `compute_semi_anti_join_factors` multiplies their JOIN_ANTI
/// selectivity into the clause's, and their inner one into its inner
/// selectivity (`clauselist_selectivity` over every joinqual), and
/// `final_cost_hashjoin` charges their operators on each outer row that
/// finds no match.
///
/// `more` holds the ON's further hash clauses (RP-1237), each as its two
/// sides' key columns (`a`'s, `b`'s), as [`hash_join_of`]'s does:
/// `compute_semi_anti_join_factors` multiplies their JOIN_ANTI
/// selectivities (`eqjoinsel_semi` each, clamped by its inner one, as
/// `eqjoinsel` clamps every clause) and their inner ones
/// (`clauselist_selectivity`), and `cost_hashjoin` pays every clause per
/// built and per probed row and buckets on the smallest of their
/// `estimate_hash_bucket_stats`. Over several clauses a side keyed by a
/// B-tree (an index probe or a presorted merge input) is not priced.
fn hash_anti_join_of(
    a: HashSide,
    b: HashSide,
    more: &[(HashSide, HashSide)],
    filter: JoinFilterCost,
    limit: Option<(f64, f64)>,
) -> Option<JoinEstimate> {
    use secantus_pgplan::joincost::{self, InPath, JoinSide, KeyStats};
    let (a, b) = under_clause_collation(a, b)?;
    if !hash_key_types_match(&a, &b) || a.index.is_some() {
        return None;
    }
    // Under a LIMIT (RP-1466), a preserved side whose key's B-tree
    // presorts it can start a merge at once, which is not weighed.
    if limit.is_some() && a.key_indexed {
        return None;
    }
    if more.len() > MORE_HASH_CLAUSES
        || more.iter().any(|(x, y)| {
            x.pg_type != y.pg_type || !hash_key_types_match(x, y) || x.key_indexed || y.key_indexed
        })
        || (!more.is_empty() && (a.key_indexed || b.key_indexed))
    {
        return None;
    }
    // A side keyed by a B-tree is priced where the model sizes that index
    // (RP-1133): the nullable one whatever scan its own quals choose,
    // its key's index weighed beside it (RP-1327).
    if [&a, &b]
        .iter()
        .any(|s| s.key_indexed && s.key_index.is_none())
    {
        return None;
    }
    fn key(s: &HashSide) -> KeyStats<'_> {
        KeyStats {
            ndistinct: s.stats.0,
            default_ndistinct: s.default_nd,
            null_frac: s.stats.1,
            mcv: &s.stats.2,
        }
    }
    // `cost_qual_eval` over every hash clause: each side's operators in
    // each, an expression key's beside a column pair's.
    let ops_a = a.key_ops + more.iter().map(|(x, _)| x.key_ops).sum::<f64>();
    let ops_b = b.key_ops + more.iter().map(|(_, y)| y.key_ops).sum::<f64>();
    let extra = joincost::ExtraKeys {
        n: more.len(),
        ..joincost::ExtraKeys::default()
    };
    let side = |s: &HashSide, key_ops: f64| JoinSide {
        rows: s.scan.2,
        tuples: s.tuples,
        scan: (s.scan.0, s.scan.1),
        startup_scan: (s.scan.0, s.scan.1),
        ordered: None,
        scan_ordered: false,
        unique: false,
        ndistinct: s.stats.0,
        default_ndistinct: s.default_nd,
        key_ops,
        rel_rows: s.scan.2,
        width: Some(s.scan.3),
        extra,
        null_frac: 0.0,
        mcv_freq: 0.0,
        markable: true,
    };
    let (outer, inner) = (side(&a, ops_a), side(&b, ops_b));
    // Each clause's inner and JOIN_ANTI selectivity, multiplied over the
    // clauses (`clauselist_selectivity`); `eqjoinsel` clamps each
    // clause's semi selectivity by its own inner one.
    let mut clause_nselec = 1.0;
    let mut clause_jselec = 1.0;
    for (x, y) in std::iter::once((&a, &b)).chain(more.iter().map(|(x, y)| (x, y))) {
        let (kx, ky) = (key(x), key(y));
        let n = joincost::eqjoinsel_inner(&kx, &ky);
        // Over two keys' MCV lists the matched outer values are certain;
        // an expression key has none, so its formula is the one without
        // lists whatever the other side has (RP-981).
        let j = joincost::clamp_semi_selec(
            joincost::eqjoinsel_semi(&kx, &ky, inner.rows),
            n,
            inner.rows,
        );
        clause_nselec *= n;
        clause_jselec *= j;
    }
    let inner_keys: Vec<KeyStats<'_>> = std::iter::once(key(&b))
        .chain(more.iter().map(|(_, y)| key(y)))
        .collect();
    let nselec = clause_nselec * filter.selectivity;
    let jselec = clause_jselec * filter.anti_selectivity?;
    let match_count = if jselec > 0.0 {
        (nselec * inner.rows / jselec).max(1.0)
    } else {
        1.0
    };
    let qp = filter.ops * costsize::CPU_OPERATOR_COST;
    let (startup, total) = joincost::hash_anti_join(
        &outer,
        &inner,
        nselec,
        (jselec, match_count),
        qp,
        &inner_keys,
    );
    // Over an expression key `mergejoinscansel` keeps its defaults, so a
    // merge reads both sorted inputs whole: their totals bound it (RP-981).
    let sort = |s: &HashSide| {
        let (startup, total) = joincost::cost_sort(s.scan.1, s.scan.2, s.scan.3, None);
        if a.key_expr || b.key_expr {
            total
        } else {
            startup
        }
    };
    // A preserved side whose key's B-tree presorts it (RP-1133) is read
    // through that index, or sorted, the cheaper; an anti join reads it
    // whole. The nullable side's index, read across `mergejoinscansel`'s
    // fraction of it (`initial_cost_mergejoin`), is a merge's input only
    // under an outer path already in the key's order:
    // `match_unsorted_outer` builds no merge over an unordered one, and
    // `sort_inner_and_outer` sorts both sides' cheapest paths. An anti
    // join is never run the other way round, so over a preserved side with
    // no such index every merge sorts the nullable one (RP-1295).
    let scansel = if a.key_expr || b.key_expr || a.no_stats || b.no_stats {
        None
    } else if a.key_indexed || b.key_indexed {
        joincost::mergejoinscansel(&merge_column(&a)?, &merge_column(&b)?)
    } else {
        None
    };
    let input = |s: &HashSide, frac: (f64, f64)| -> Option<f64> {
        if !s.key_indexed {
            return Some(sort(s));
        }
        let k = s.key_index.as_ref()?;
        let (st, tt) = costsize::ordered_index_scan_with(
            &k.rel,
            &k.index,
            &k.quals,
            costsize::ColSel::Ndistinct(k.ndistinct),
        );
        Some(sort(s).min(st + (tt - st) * (frac.1 - frac.0)))
    };
    let inner_frac = scansel.map_or((0.0, 1.0), |(_, _, rs, re)| (rs, re));
    let sorts = input(&a, (0.0, 1.0))?
        + if a.key_indexed {
            input(&b, inner_frac)?
        } else {
            sort(&b)
        };
    // The nested loops (`match_unsorted_outer`, the preserved side outer):
    // each pair pays every join clause, its `=` and each side's operators.
    let qual = costsize::CPU_OPERATOR_COST * (1.0 + more.len() as f64 + ops_a + ops_b) + qp;
    let plain = joincost::cheapest_nest_loop_anti(a.scan, b.scan, qual, (jselec, match_count));
    // `sort_inner_and_outer`'s Merge Anti Join (RP-1389), both sides'
    // cheapest paths sorted on the one clause, where no index on either
    // key offers a presorted input and every join clause is a merge clause
    // (`skip_mark_restore`). Over an expression key `mergejoinscansel`
    // keeps its defaults; over two columns it bounds the inner's read.
    // `approx_tuple_count` is the clause's JOIN_INNER selectivity over
    // both inputs' rows.
    let merge = if a.key_indexed || b.key_indexed || !more.is_empty() || filter.count != 0 {
        None
    } else if a.key_expr || b.key_expr || a.no_stats || b.no_stats {
        Some((0.0, 1.0))
    } else {
        merge_column(&a)
            .zip(merge_column(&b))
            .and_then(|(ca, cb)| joincost::mergejoinscansel(&ca, &cb))
            .map(|(_, _, rs, re)| (rs, re))
    }
    .map(|scansel| {
        let tuples = costsize::clamp_row_est(outer.rows * inner.rows * clause_nselec);
        joincost::merge_anti_join_sorted(&outer, &inner, scansel, tuples)
    });
    let rows = costsize::clamp_row_est(outer.rows * (1.0 - jselec));
    // The join's paths in the order `add_paths_to_joinrel` makes them: the
    // nested loops, the unparameterized one first (`set_cheapest` puts the
    // cheapest total path at the head of `cheapest_parameterized_paths`),
    // then the hash join.
    enum Path {
        /// `sort_inner_and_outer`'s, made first.
        Merge(joincost::MergePlan),
        Plain,
        /// The index scan a probe: its `(startup, total, rows)`.
        Index((f64, f64, f64)),
        Bitmap,
        Hash,
    }
    let mut paths = Vec::new();
    if let Some(m) = merge {
        paths.push((Path::Merge(m), (m.startup, m.total)));
    }
    paths.push((Path::Plain, (plain.startup, plain.total)));
    // A join filter reading the nullable side moves into its probe
    // (`join_clause_is_movable_into`, RP-1465): the scan's `Filter`,
    // checked on every row it fetches (`cost_index`'s qpquals), its
    // JOIN_INNER selectivity in the probe's rows
    // (`get_parameterized_baserel_size`). The loop then has no qual left,
    // but the clause is no index qual, so `has_indexed_join_quals` is
    // false: `final_cost_nestloop` reads the whole probe for an outer row
    // that finds no match. A filter over the preserved side alone stays
    // the loop's, which is not priced.
    let moved = filter.count != 0;
    if b.key_indexed && filter.nullable_reads != filter.count {
        return None;
    }
    if b.key_indexed {
        let k = b.key_index.as_ref()?;
        let loops = a.scan.2;
        let mut quals = k.quals.clone();
        if moved {
            quals.push((k.index.field.clone(), costsize::Qual::Filter(filter.ops)));
        }
        // `get_parameterized_baserel_size`, as `unique_key_other_paths`
        // sizes the probe.
        let ppi_rows = costsize::clamp_row_est(
            k.rel.tuples * k.where_sel / k.ndistinct.max(1.0) * filter.selectivity,
        )
        .min(b.scan.2);
        // The outer operand of the index qual, evaluated once a probe
        // (`genericcostestimate`'s `qual_arg_cost`, RP-1032).
        let arg_ops = a.key_ops;
        let probes = [
            costsize::param_index_scan(&k.rel, &k.index, &quals, k.ndistinct, arg_ops, loops)?,
            costsize::param_bitmap_heap_scan(
                &k.rel,
                &k.index,
                &quals,
                k.ndistinct,
                arg_ops,
                loops,
                ppi_rows,
            )?,
        ];
        // `set_cheapest` keeps the probes `add_path` kept, so the bitmap's
        // loop is a path only where its scan is one. The nullable side is
        // an anti join's one base relation, so `set_base_rel_consider_startup`
        // sets its `consider_param_startup`: `add_path` weighs the probes'
        // startup too, and keeps an index scan cheaper to start beside a
        // bitmap scan cheaper in total (RP-1467). The loop over the
        // index scan pays its startup on every outer row but only a
        // fraction of its run, so it can be the cheaper join.
        let scans = probes.map(|(s, t)| InPath::scan(s, t, ppi_rows, None));
        let (kept, ..) = joincost::base_pathlist(&scans, true)?;
        for i in kept {
            let probe = (probes[i].0, probes[i].1, ppi_rows);
            let nest = joincost::nest_loop_anti_param(
                (a.scan.0, a.scan.1, a.scan.2),
                probe,
                (jselec, match_count),
                !moved,
            );
            let path = if i == 0 {
                Path::Index(probe)
            } else {
                Path::Bitmap
            };
            paths.push((path, nest));
        }
    }
    paths.push((Path::Hash, (startup, total)));
    let costs: Vec<InPath> = paths
        .iter()
        .map(|&(_, (s, t))| InPath::scan(s, t, rows, None))
        .collect();
    // Under a LIMIT with no ORDER BY (RP-1466) `add_path` keeps a path
    // for its startup too (`consider_startup`), and the one run is the
    // cheapest under the Limit (`get_cheapest_fractional_path`); what a
    // merge must start with bounds what a path costs there.
    let (kept, cheapest, _) = joincost::base_pathlist(&costs, limit.is_some())?;
    let (pick, bound) = match limit {
        Some((count, offset)) => {
            let kept_costs: Vec<(f64, f64)> = kept.iter().map(|&i| paths[i].1).collect();
            let at = joincost::limit_choice_of(&kept_costs, rows, count, offset)?;
            let (_, under_limit, _) = joincost::limit_adjusted(kept_costs[at], rows, count, offset);
            (*kept.get(at)?, under_limit)
        }
        None => {
            let pick = *kept.get(cheapest)?;
            (pick, paths[pick].1 .1)
        }
    };
    let (path, (startup, total)) = &paths[pick];
    // Where no merge is priced, a path is answered only where it is
    // cheaper than the inputs a merge must start with.
    if merge.is_none() && bound >= sorts {
        return None;
    }
    let join = (*startup, *total, rows, a.above + b.above);
    match path {
        Path::Merge(plan) => Some((
            a.scan,
            b.scan,
            join,
            JoinPick::Merge {
                b_outer: false,
                plan: *plan,
                index_only: (false, false),
            },
            [a.index, b.index],
        )),
        Path::Hash => Some((
            a.scan,
            b.scan,
            join,
            JoinPick::Hash { swap: false },
            [a.index, b.index],
        )),
        // Index-only where the inner reads no column but its key
        // (`check_index_only`), as `unique_key_other_paths` has it.
        Path::Index((s, t, r)) if b.key_index.as_ref()?.index.columns.len() == 1 => Some((
            a.scan,
            (*s, *t, *r, b.scan.3),
            join,
            JoinPick::NestParam {
                b_outer: false,
                index_only: b.key_only_read,
                bitmap: None,
            },
            [a.index, b.key_index_name.map(ScanIndex::plain)],
        )),
        // Beside a join filter, the `Join Filter` would list its conjuncts
        // out of PostgreSQL's order, which puts an outer join's clause last.
        Path::Plain if filter.count == 0 => Some((
            a.scan,
            b.scan,
            join,
            JoinPick::Nest {
                plan: plain,
                filters_first: None,
            },
            [a.index, b.index],
        )),
        Path::Index(_) | Path::Bitmap | Path::Plain => None,
    }
}

/// Whether a nested loop costing `nest` is the path `set_cheapest` takes
/// beside the hash and merge paths `add_path` kept (`kept`, each
/// `(startup, total)`; RP-1138): `compare_path_costs_fuzzily` with the
/// 1.01 fuzz -- total first, the startup deciding between fuzzily equal
/// totals -- and between fuzzily equal paths the 1.0000000001 fuzz, as
/// [`hash_join_of`] weighs its own paths. The loop must displace every
/// kept path, or one of them is the cheaper or the equal of it.
fn nest_loop_kept(nest: (f64, f64), kept: &[(f64, f64)]) -> bool {
    kept.iter().all(|&old| path_replaces(nest, old))
}

/// Whether a join clause over keys of these two types is one PostgreSQL
/// hashes as priced here: one type, or two integer types (`e.a::bigint =
/// e2.a`, RP-1032; `e.a = g.a` over an `int4` and an `int8` column,
/// RP-411) -- `int84eq` and its kin are hashable members of the one
/// `integer_ops` family, so the clause hashes and merges as a same-type
/// one does, and `eqjoinsel` matches the two columns' MCVs by value, which
/// their shared `int_key` encoding does byte for byte. The `float4` and
/// `float8` of `float_ops` (`float48eq`) are such a pair too, a `float4`
/// kept and keyed as the `float8` it widens to.
///
/// An index serves a clause only under the clause's own collation
/// (`IndexCollMatchesExprColl`, RP-1070): a side still holding an index
/// on its key under another ([`under_clause_collation`] drops it) is not
/// priced, nor a clause whose collation is indeterminate.
fn hash_key_types_match(a: &HashSide, b: &HashSide) -> bool {
    let Ok(clause) = clause_collation(a, b) else {
        return false;
    };
    let foreign = |s: &HashSide| s.collation.is_some() && s.collation.as_deref() != clause;
    if (a.key_indexed && foreign(a)) || (b.key_indexed && foreign(b)) {
        return false;
    }
    let integer = |t: &str| matches!(t, "int2" | "int4" | "int8");
    let float = |t: &str| matches!(t, "float4" | "float8");
    // A `varchar` is relabelled as `text`, whose `texteq` hashes both
    // (RP-1595).
    let text = |t: &str| matches!(t, "text" | "varchar");
    let pair = |family: &dyn Fn(&str) -> bool| family(&a.pg_type) && family(&b.pg_type);
    a.pg_type == b.pg_type || pair(&integer) || pair(&float) || pair(&text)
}

/// The collation a join clause over these two keys compares under, as
/// `select_common_collation` derives it from two implicit collations
/// (`merge_collation_state`): the one they share, or else the one that is
/// not the database default, which yields to any other (RP-1502). `Err`
/// where two others conflict: the clause's collation is indeterminate.
/// `Ok(None)` for keys of a type with none.
fn clause_collation<'s>(a: &'s HashSide, b: &'s HashSide) -> Result<Option<&'s str>, ()> {
    match (a.collation.as_deref(), b.collation.as_deref()) {
        (Some(x), Some(y)) if x == y || y == "default" => Ok(Some(x)),
        (Some("default"), Some(y)) => Ok(Some(y)),
        (Some(_), Some(_)) => Err(()),
        (x, y) => Ok(x.or(y)),
    }
}

/// The two sides of a join clause as the clause compares (RP-1502): an
/// index serves a clause only under the clause's own collation
/// (`IndexCollMatchesExprColl`), so a side whose key is of another keeps
/// no index on its key -- no parameterized path probes it and no merge
/// reads it presorted -- while the other side's index is weighed as
/// over any join. `None` where the clause's collation is indeterminate.
fn under_clause_collation(mut a: HashSide, mut b: HashSide) -> Option<(HashSide, HashSide)> {
    let clause = clause_collation(&a, &b).ok()?.map(str::to_string);
    for s in [&mut a, &mut b] {
        if s.collation.is_some() && s.collation != clause {
            s.key_indexed = false;
            s.key_index = None;
            s.key_index_name = None;
        }
    }
    Some((a, b))
}

/// A two-table inner join's partial paths and the Gather over the cheapest
/// (RP-1706), offered to the parallel weighing running: `sides` the left
/// and right tables' sides, `whole` their join sides as the serial paths
/// price them, `keys` each one's key statistics, `selectivity` and `rows`
/// the join's. `scansel` is the merge's `mergejoinscansel` fractions, left
/// side first, and `None` where the join is not a shape this model prices
/// -- which offers `Unmodelled` wherever a side has a partial path.
///
/// `add_paths_to_joinrel` with each table outer in turn, the left first:
/// `sort_inner_and_outer`'s partial merge of the outer's partial path,
/// sorted, with the inner's whole one; `match_unsorted_outer`'s partial
/// nested loop over the inner's whole path (`consider_parallel_nestloop`;
/// its partial merge needs a presorted outer, which a Parallel Seq Scan is
/// not); and `hash_inner_and_outer`'s Parallel Hash over the inner's
/// partial path, then the hash each participant builds of its whole one.
/// Each partial path returns its share of the join's rows; `add_partial_path`
/// keeps them, and the Gather goes over the cheapest. A side whose own
/// Gather would be its cheapest path (`generate_useful_gather_paths` of a
/// base relation) makes serial joins over that Gather, not modelled.
fn offer_partial_paths(
    sides: [&HashSide; 2],
    whole: [&secantus_pgplan::joincost::JoinSide; 2],
    keys: [&[secantus_pgplan::joincost::KeyStats<'_>]; 2],
    selectivity: f64,
    rows: f64,
    scansel: Option<(f64, f64, f64, f64)>,
) {
    use crate::parallel_paths::{self as par, Offer, PartialKind, PartialRel};
    use secantus_pgplan::joincost::{self, JoinSide};
    let Some(gucs) = par::gucs() else {
        return;
    };
    let states = [sides[0].partial, sides[1].partial];
    let open = |p: &PartialRel| matches!(p, PartialRel::Some { .. } | PartialRel::Unknown);
    if !states.iter().any(open) {
        return;
    }
    // A side whose partial paths are not known, or a parallel-restricted
    // one beside a side with a partial path (whose own Gather a serial
    // join could read).
    if states.iter().any(|p| {
        matches!(
            p,
            PartialRel::Unknown | PartialRel::Restricted | PartialRel::NotWeighed
        )
    }) {
        par::offer(Offer::Unmodelled);
        return;
    }
    let partial = |s: &HashSide| match s.partial {
        PartialRel::Some { pages, workers } => {
            Some((gucs.partial_scan(s.scan, pages, workers), workers))
        }
        _ => None,
    };
    let (pa, pb) = (partial(sides[0]), partial(sides[1]));
    let Some((ls, le, rs, re)) = scansel else {
        par::offer(Offer::Unmodelled);
        return;
    };
    // A side whose Gather is its cheapest path.
    for (s, p) in [(sides[0], pa), (sides[1], pb)] {
        if let Some((est, _)) = p {
            let g = gucs.gather((est.0, est.1), s.scan.2);
            if par::gather_wins(g, s.scan.1) != Some(false) {
                par::offer(Offer::Unmodelled);
                return;
            }
        }
    }
    let as_partial = |whole: &JoinSide, est: Estimate| JoinSide {
        rows: est.2,
        scan: (est.0, est.1),
        startup_scan: (est.0, est.1),
        ..*whole
    };
    let mut list: Vec<par::Partial<par::ParallelJoin>> = Vec::new();
    let orders = [
        (0usize, 1usize, (ls, le, rs, re), pa, pb),
        (1, 0, (rs, re, ls, le), pb, pa),
    ];
    for (o, i, frac, po, pi) in orders {
        let Some((outer_est, workers)) = po else {
            continue;
        };
        let outer = as_partial(whole[o], outer_est);
        let inner = whole[i];
        let join_rows = costsize::clamp_row_est(rows / gucs.divisor(workers));
        let path = |kind, inner_est: Estimate, cost: (f64, f64)| par::ParallelJoin {
            kind,
            b_outer: o == 1,
            workers,
            outer: outer_est,
            inner: inner_est,
            join: (cost.0, cost.1, join_rows),
            gather: gucs.gather(cost, rows),
        };
        // `approx_tuple_count` over the participant's outer rows.
        let tuples = costsize::clamp_row_est(selectivity * outer.rows * inner.rows);
        let m = joincost::merge_join_sorted(&outer, inner, frac, tuples);
        par::add_partial_path(
            &mut list,
            par::Partial {
                cost: (m.startup, m.total),
                keyed: true,
                path: path(PartialKind::Merge, sides[i].scan, (m.startup, m.total)),
            },
        );
        let n = joincost::nest_loop(&outer, inner, false);
        par::add_partial_path(
            &mut list,
            par::Partial {
                cost: n,
                keyed: false,
                path: path(PartialKind::Nest, sides[i].scan, n),
            },
        );
        if let (true, Some((inner_est, inner_workers))) = (gucs.parallel_hash, pi) {
            let partial_inner = as_partial(inner, inner_est);
            let total_rows = inner_est.2 * gucs.divisor(inner_workers);
            let h = joincost::hash_join_partial(
                &outer,
                &partial_inner,
                selectivity,
                keys[i],
                Some((total_rows, workers)),
            );
            par::add_partial_path(
                &mut list,
                par::Partial {
                    cost: h,
                    keyed: false,
                    path: path(
                        PartialKind::Hash {
                            parallel_hash: true,
                        },
                        inner_est,
                        h,
                    ),
                },
            );
        }
        let h = joincost::hash_join_partial(&outer, inner, selectivity, keys[i], None);
        par::add_partial_path(
            &mut list,
            par::Partial {
                cost: h,
                keyed: false,
                path: path(
                    PartialKind::Hash {
                        parallel_hash: false,
                    },
                    sides[i].scan,
                    h,
                ),
            },
        );
    }
    if let Some(cheapest) = list.first() {
        par::offer(Offer::Priced(cheapest.path));
    }
}

/// `cost_hashjoin` over two priced sides, the hashed one PostgreSQL's
/// `add_path` keeps (RP-330, RP-359): the printed outer scan's, the hashed
/// scan's and the join's estimates, and whether the left table is hashed.
/// With `left_join`, `a` is the preserved side: the join keeps at least
/// its rows (`calc_joinrel_size_estimate`), and the swapped path is the
/// `Hash Right Join` PostgreSQL builds the other way round.
/// With `redundant`, the join clause is one an equivalence class with a
/// constant already enforces on both sides, so its selectivity is 1
/// (`clause_selectivity` of a clause whose `norm_selec` is above 1,
/// RP-364).
/// `more` holds the further equality clauses of a join on several (RP-374),
/// each as its two sides' key columns (`a`'s, `b`'s): `cost_hashjoin`
/// multiplies the clauses' selectivities (`clauselist_selectivity`), pays
/// each clause per built and per probed row, and buckets on the smallest
/// of their `estimate_hash_bucket_stats`; a side is `inner_unique` where
/// any one of its keys is unique.
fn hash_join_of(
    a: HashSide,
    b: HashSide,
    more: &[(HashSide, HashSide)],
    left_join: bool,
    redundant: bool,
    filter: JoinFilterCost,
) -> Option<JoinEstimate> {
    hash_join_of_with(a, b, more, left_join, redundant, filter, None)
}

/// [`hash_join_of`], also writing to `paths` the hash and merge paths it
/// weighed, once they are priced: what a nested loop over the same two
/// sides is weighed against (RP-1138).
fn hash_join_of_with(
    a: HashSide,
    b: HashSide,
    more: &[(HashSide, HashSide)],
    left_join: bool,
    redundant: bool,
    filter: JoinFilterCost,
    paths: Option<&mut KeyedPaths>,
) -> Option<JoinEstimate> {
    use secantus_pgplan::joincost::{self, JoinSide, KeyStats};
    let (a, b) = under_clause_collation(a, b)?;
    // Beside a redundant clause, a LEFT join's `IS NULL` tests of its
    // nullable side scale its rows; an ON's own filter is not modelled.
    // A further clause is typed as the first is: `e.a::bigint = e2.a`
    // beside `e.b = e2.b` is `int84eq`, hashed as any clause of one
    // family is (RP-1388). A LEFT join on several clauses is priced as an
    // inner one is (RP-1757): `calc_joinrel_size_estimate` multiplies the
    // clauses' JOIN_LEFT selectivities, which are `eqjoinsel_inner`'s, and
    // keeps at least the preserved side's rows.
    if (filter.ops != 0.0 && redundant)
        || !hash_key_types_match(&a, &b)
        || more.len() > MORE_HASH_CLAUSES
        || more.iter().any(|(x, y)| !hash_key_types_match(x, y))
        || (!more.is_empty() && redundant)
    {
        return None;
    }
    let multi = !more.is_empty();
    fn key(s: &HashSide) -> KeyStats<'_> {
        KeyStats {
            ndistinct: s.stats.0,
            default_ndistinct: s.default_nd,
            null_frac: s.stats.1,
            mcv: &s.stats.2,
        }
    }
    let expr_key = a.key_expr || b.key_expr;
    // `cost_qual_eval` over every hash clause: each side's operators in
    // each, an expression key's beside a column pair's (RP-1058).
    let ops_a = a.key_ops + more.iter().map(|(x, _)| x.key_ops).sum::<f64>();
    let ops_b = b.key_ops + more.iter().map(|(_, y)| y.key_ops).sum::<f64>();
    let (ka, kb) = (key(&a), key(&b));
    let mut selectivity = if redundant {
        1.0
    } else {
        joincost::eqjoinsel_inner(&ka, &kb)
    };
    for (x, y) in more {
        selectivity *= joincost::eqjoinsel_inner(&key(x), &key(y));
    }
    let keys_a: Vec<KeyStats<'_>> = std::iter::once(key(&a))
        .chain(more.iter().map(|(x, _)| key(x)))
        .collect();
    let keys_b: Vec<KeyStats<'_>> = std::iter::once(key(&b))
        .chain(more.iter().map(|(_, y)| key(y)))
        .collect();
    let extra = joincost::ExtraKeys {
        n: more.len(),
        ..joincost::ExtraKeys::default()
    };
    // `innerrel_is_unique` over the join's clauses: one of them on a
    // unique column of the side makes it `inner_unique` when hashed.
    let unique_a = a.unique || more.iter().any(|(x, _)| x.unique);
    let unique_b = b.unique || more.iter().any(|(_, y)| y.unique);
    let join_side = |s: &HashSide, key_ops: f64| JoinSide {
        rows: s.scan.2,
        tuples: s.tuples,
        scan: (s.scan.0, s.scan.1),
        startup_scan: (s.scan.0, s.scan.1),
        ordered: None,
        scan_ordered: false,
        unique: s.unique,
        ndistinct: s.stats.0,
        default_ndistinct: s.default_nd,
        key_ops,
        rel_rows: s.rel_rows,
        width: Some(s.scan.3),
        extra,
        null_frac: 0.0,
        mcv_freq: 0.0,
        markable: true,
    };
    // A side unique on its one key is `inner_unique` when hashed, and
    // PostgreSQL then weighs a merge join reading its index presorted and a
    // nested loop probing it (RP-377): priced below over each side's
    // pathlist. An outer join or a join filter there is not modelled.
    // So are they where the nullable side of a LEFT join is read through
    // an index and its key's B-tree is not unique (RP-1327): the probe
    // takes the side's own index quals beside the join's, and can cost
    // less than the side's scan. So does a nullable side read whole, its
    // index probed by an index scan or a bitmap heap scan (RP-1616).
    let unique_key =
        !multi && (a.unique || b.unique || (left_join && b.key_indexed && b.key_index.is_some()));
    // Over an expression key they are weighed too (RP-1032), the
    // column side's index probed by the expression.
    // A LEFT join whose nullable side is filtered by the constant the
    // outer key's class gave it is weighed below (RP-1103), whether that
    // constant fixes a unique key or not and whatever index the side has
    // (RP-1149); any other redundant clause is not modelled.
    if redundant && !left_join {
        return None;
    }
    let left_fixed = redundant;
    // A side its own WHERE cuts to one row is `inner_unique` as the inner
    // side of any path (RP-369): `unique` is read only on the inner one.
    let (outer, inner) = (
        JoinSide {
            unique: a.one_row || unique_a,
            ..join_side(&a, ops_a)
        },
        JoinSide {
            unique: b.one_row || unique_b,
            ..join_side(&b, ops_b)
        },
    );
    // The join filter (RP-375): `final_cost_hashjoin` charges its
    // `qp_qual_cost` on each tuple the hash clauses pass -- for a unique
    // inner side the outer rows that match, the filter's selectivity
    // among the semi-join factors (RP-381).
    let qp = filter.ops * costsize::CPU_OPERATOR_COST;
    let (startup, total) = joincost::hash_join_stats_filtered(
        &outer,
        &inner,
        selectivity,
        filter.selectivity,
        qp,
        &keys_b,
    );
    // PostgreSQL builds the path hashing the right relation first
    // (`add_paths_to_joinrel` with the left one outer) and then the
    // other way round; `add_path` keeps the second only when it is
    // cheaper beyond the fuzz factor (`compare_path_costs_fuzzily`,
    // 1.01), and `set_cheapest` then takes the cheaper total. The
    // plan printed follows it: with `swap`, the left table hashed
    // (RP-359).
    let (l_startup, l_total) = joincost::hash_join_stats_filtered(
        &inner,
        &outer,
        selectivity,
        filter.selectivity,
        qp,
        &keys_a,
    );
    // The join filter (RP-375): `final_cost_hashjoin` and
    // `final_cost_mergejoin` charge its `qp_qual_cost` on each pair the
    // join clauses match (`approx_tuple_count`), and each inequality
    // scales the join's rows by its selectivity (RP-379: a `<>` by
    // `neqjoinsel`'s).
    // `approx_tuple_count` multiplies the selectivity first, which can
    // round apart from the join's own size (`8064.500000000001`, RP-1019).
    let matched = costsize::clamp_row_est(selectivity * outer.rows * inner.rows);
    let filter_qual = qp * matched;
    let mut rows = outer.rows * inner.rows * selectivity * filter.selectivity;
    if left_join {
        rows = rows.max(outer.rows);
    }
    let rows = costsize::clamp_row_est(rows * filter.pushed_selectivity);
    let width = a.above + b.above;
    // The merge paths (RP-366): each side sorted from its scan, the
    // clause's tuples `approx_tuple_count`'s (the hash join's too). Not
    // where a redundant clause is the only one (its merge is not
    // modelled), nor where an index leads with a key (a presorted input).
    // A merge on several clauses (RP-1239) sorts each input on all their
    // keys, `cost_sort` the same over any number of them, and evaluates
    // every clause on each comparison; `initial_cost_mergejoin` takes the
    // `mergejoinscansel` of its FIRST clause, and `sort_inner_and_outer`
    // tries each clause first in turn (`all_pathkeys` in the ON's order).
    // Where every clause reads its inputs in the same fractions, each
    // order costs the same and the first is kept, drawn in the ON's order;
    // where they differ, or a clause's are not computed, the merges are
    // left out only where none can come near the hash path (their sorts'
    // startup alone beyond the fuzz factor of the cheaper hash total), and
    // otherwise the join is not priced.
    let indexed =
        a.key_indexed || b.key_indexed || more.iter().any(|(x, y)| x.key_indexed || y.key_indexed);
    let scansel_of = |x: &HashSide, y: &HashSide| -> Option<(f64, f64, f64, f64)> {
        // Over an expression key `mergejoinscansel` finds no range and
        // keeps its defaults: each side read whole (RP-981).
        if x.key_expr || y.key_expr || x.no_stats || y.no_stats {
            Some((0.0, 1.0, 0.0, 1.0))
        } else {
            joincost::mergejoinscansel(&merge_column(x)?, &merge_column(y)?)
        }
    };
    let multi_scansel = if multi && !redundant && !indexed {
        let fronts: Vec<Option<(f64, f64, f64, f64)>> = std::iter::once((&a, &b))
            .chain(more.iter().map(|(x, y)| (x, y)))
            .map(|(x, y)| scansel_of(x, y))
            .collect();
        match fronts[0] {
            Some(f) if fronts.iter().all(|g| *g == Some(f)) => Some(f),
            _ => {
                let sorts = joincost::cost_sort(outer.scan.1, outer.rows.max(1.0), a.scan.3, None)
                    .0
                    + joincost::cost_sort(inner.scan.1, inner.rows.max(1.0), b.scan.3, None).0;
                if total.min(l_total) * 1.01 >= sorts {
                    return None;
                }
                None
            }
        }
    } else {
        None
    };
    let mut merge_scansel = None;
    let merges = if redundant || indexed || (multi && multi_scansel.is_none()) {
        None
    } else {
        let (mut ls, mut le, rs, re) = match multi_scansel {
            Some(f) => f,
            None if expr_key || a.no_stats || b.no_stats => (0.0, 1.0, 0.0, 1.0),
            None => {
                let (ca, cb) = (merge_column(&a)?, merge_column(&b)?);
                joincost::mergejoinscansel(&ca, &cb)?
            }
        };
        // `initial_cost_mergejoin`: an outer join reads its preserved
        // input whole -- the LEFT join's left table, outer in the `JOIN_LEFT`
        // path and inner in the `JOIN_RIGHT` one.
        if left_join {
            ls = 0.0;
            le = 1.0;
        }
        merge_scansel = Some((ls, le, rs, re));
        let tuples = matched;
        let with_filter = |mut m: joincost::MergePlan| {
            m.total += filter_qual;
            m
        };
        Some((
            with_filter(joincost::merge_join_sorted(
                &outer,
                &inner,
                (ls, le, rs, re),
                tuples,
            )),
            with_filter(joincost::merge_join_sorted(
                &inner,
                &outer,
                (rs, re, ls, le),
                tuples,
            )),
        ))
    };
    // `add_paths_to_joinrel` with the left relation outer, then the other
    // way round: each time the merge path (`sort_inner_and_outer`) before
    // the hash path (`hash_inner_and_outer`), each through `add_path`
    // (`compare_path_costs_fuzzily` with the 1.01 fuzz -- total first, the
    // startup deciding only between fuzzily equal totals, startup costs not
    // being considered with no LIMIT -- and between fuzzily equal paths a
    // 1.0000000001 fuzz, RP-364); then `set_cheapest` takes the cheapest
    // total, a tie the cheaper startup.
    // The partial paths a parallel weighing offers (RP-1706): over the
    // sides' own scans, a plain inner join on one clause with no filter.
    if crate::parallel_paths::gucs().is_some() {
        let modelled = !left_join
            && !redundant
            && !multi
            && filter.count == 0
            && filter.ops == 0.0
            && filter.selectivity == 1.0
            && filter.pushed_selectivity == 1.0
            && !expr_key
            && !indexed
            && a.index.is_none()
            && b.index.is_none()
            && !(a.one_row || unique_a || b.one_row || unique_b);
        offer_partial_paths(
            [&a, &b],
            [&outer, &inner],
            [keys_a.as_slice(), keys_b.as_slice()],
            selectivity,
            rows,
            merge_scansel.filter(|_| modelled),
        );
    }
    let mut candidates: Vec<(JoinPick, (f64, f64))> = Vec::new();
    if let Some((m_a, _)) = merges {
        candidates.push((
            JoinPick::Merge {
                b_outer: false,
                plan: m_a,
                index_only: (false, false),
            },
            (m_a.startup, m_a.total),
        ));
    }
    candidates.push((JoinPick::Hash { swap: false }, (startup, total)));
    if let Some((_, m_b)) = merges {
        candidates.push((
            JoinPick::Merge {
                b_outer: true,
                plan: m_b,
                index_only: (false, false),
            },
            (m_b.startup, m_b.total),
        ));
    }
    candidates.push((JoinPick::Hash { swap: true }, (l_startup, l_total)));
    let better = |new: (f64, f64), old: (f64, f64), fuzz: f64| -> Option<bool> {
        if new.1 > old.1 * fuzz {
            Some(false)
        } else if old.1 > new.1 * fuzz {
            Some(true)
        } else if new.0 > old.0 * fuzz {
            Some(false)
        } else if old.0 > new.0 * fuzz {
            Some(true)
        } else {
            None
        }
    };
    // Every path, before `add_path` prunes them: under a LIMIT the
    // fractional choice weighs them with the nested loops (RP-1375).
    let all_paths = candidates.clone();
    let mut kept: Vec<(JoinPick, (f64, f64))> = Vec::new();
    for (pick, cost) in candidates {
        // Against each kept path in turn: a better new path removes it, a
        // worse one is rejected.
        let mut accept = true;
        while let Some(old) = kept.first() {
            let wins = match better(cost, old.1, 1.01) {
                Some(w) => w,
                None => better(cost, old.1, 1.000_000_000_1) == Some(true),
            };
            if wins {
                kept.remove(0);
            } else {
                accept = false;
                break;
            }
        }
        if accept {
            kept.push((pick, cost));
        }
    }
    let mut paths = paths;
    let ordered = paths.as_ref().is_some_and(|p| p.ordered);
    let limit = paths.as_ref().and_then(|p| p.limit);
    if let Some(out) = paths.as_deref_mut() {
        *out = KeyedPaths {
            kept: kept.iter().map(|(_, cost)| *cost).collect(),
            rows,
            merges,
            keyed: None,
            ordered,
            limit,
        };
    }
    // Which kept paths are hash paths, and their costs (RP-1171).
    let kept_costs: Vec<(bool, (f64, f64))> = kept
        .iter()
        .map(|(p, c)| (matches!(p, JoinPick::Hash { .. }), *c))
        .collect();
    let (pick, (s0, t0)) = kept.into_iter().reduce(|best, c| {
        if c.1 .1 < best.1 .1 || (c.1 .1 == best.1 .1 && c.1 .0 < best.1 .0) {
            c
        } else {
            best
        }
    })?;
    // A merge on an expression key sorts on the expression, drawn as the
    // scan's projected value, inner or LEFT (RP-1032).
    // `match_unsorted_outer`'s nested loops are paths too, each pair
    // paying the join clause (`cpu_operator_cost` for its `=`). Over two
    // whole sequential scans they never come near; a side an index scan
    // cuts to a few rows (RP-369) can. Where one wins, or comes within
    // the fuzz factor, the plan is not this one: not priced.
    // The semi-join factors of an `inner_unique` inner side, as the hash
    // path's (`compute_semi_anti_join_factors` over the join clause).
    let semi = |s: &HashSide, unique: bool| {
        (s.one_row || unique).then(|| (selectivity, s.scan.2.max(1.0)))
    };
    // A LEFT join whose outer key a WHERE constant fixes, its nullable
    // side filtered by the constant that class gives it (RP-1103; over a
    // non-unique or unindexed key, RP-1149): `match_unsorted_outer` builds
    // its nested loops -- the preserved side outer, the inner its cheapest
    // path and then a Material of it, the redundant ON each pair's join
    // filter -- before `hash_inner_and_outer` adds the hash paths, and
    // `add_path` lets a hash path replace it only where that is better
    // (`compare_path_costs_fuzzily`, then the 1.0000000001 fuzz). There is
    // no merge path: `select_mergejoin_clauses` skips a clause with a
    // constant in either key's class (`EC_MUST_BE_REDUNDANT`). The nested
    // loop into the inner's index parameterized by the outer key is not
    // weighed: the thrown-back ON has no selectivity (`norm_selec` 2.0 in
    // `reconsider_outer_join_clauses`), so it reads the same inner rows,
    // checking the ON as a second index qual where this one checks it as
    // the join filter, and does not come in under the plain nested loop.
    if left_fixed {
        let plan = joincost::cheapest_nest_loop_left_semi(
            a.scan,
            b.scan,
            costsize::CPU_OPERATOR_COST * (1.0 + filter.ops + a.key_ops + b.key_ops),
            semi(&b, unique_b),
        );
        let nest = (plan.startup, plan.total);
        let replaced =
            [(startup, total), (l_startup, l_total)]
                .into_iter()
                .any(|hash| match better(hash, nest, 1.01) {
                    Some(w) => w,
                    None => better(hash, nest, 1.000_000_000_1) == Some(true),
                });
        if !replaced {
            return Some((
                a.scan,
                b.scan,
                (plan.startup, plan.total, rows, width),
                JoinPick::Nest {
                    plan,
                    filters_first: None,
                },
                [a.index.clone(), b.index.clone()],
            ));
        }
    }
    // A LEFT join's nested loop has its preserved side outer only
    // (`match_unsorted_outer` builds none for JOIN_RIGHT).
    let nest_qual = costsize::CPU_OPERATOR_COST
        * (1.0 + more.len() as f64 + filter.ops + a.key_ops + b.key_ops);
    let nest = if left_join {
        joincost::cheapest_nest_loop_left_semi(a.scan, b.scan, nest_qual, semi(&b, unique_b))
    } else {
        joincost::cheapest_nest_loop_semi(
            a.scan,
            b.scan,
            nest_qual,
            [semi(&a, unique_a), semi(&b, unique_b)],
        )
    };
    // A nested loop's Join Filter: the ON's other conjuncts, then its
    // equalities (`build_joinrel_restrictlist`: the `joininfo` clauses
    // before `generate_join_implied_equalities`', and an outer join's
    // clause distributed again after `reconsider_outer_join_clauses`),
    // each its operators' cost, and `order_qual_clauses`' stable sort by
    // cost: `Some(true)` where the conjuncts come first. Drawn where the
    // conjuncts cost alike and every equality sorts on one side of them;
    // `Some(None)` where there are none, `None` where not drawn.
    let nest_filters_first = || -> Option<Option<bool>> {
        if filter.count == 0 {
            return Some(None);
        }
        let each = filter.ops / filter.count as f64;
        let alike = match filter.costly {
            Some(false) => filter.ops == filter.count as f64,
            Some(true) => true,
            None => false,
        };
        let clauses: Vec<f64> = std::iter::once(1.0 + a.key_ops + b.key_ops)
            .chain(more.iter().map(|(x, y)| 1.0 + x.key_ops + y.key_ops))
            .collect();
        if !alike {
            None
        } else if clauses.iter().all(|&c| c >= each) {
            Some(Some(true))
        } else if clauses.iter().all(|&c| c < each) {
            Some(Some(false))
        } else {
            None
        }
    };
    // The merges and nested loops over a unique key's index (RP-377).
    let other_paths = if unique_key && !left_fixed {
        Some(unique_key_other_paths(
            &a,
            &b,
            &outer,
            &inner,
            rows,
            left_join,
            filter,
            ordered,
            limit.is_some(),
        ))
    } else {
        None
    };
    // Under a LIMIT with no ORDER BY (RP-1375): `add_paths_to_joinrel`'s
    // paths, each direction's merge, then `match_unsorted_outer`'s nested
    // loop (its cheapest, the inner plain or materialised, which all start
    // as soon as their scans do), then its hash path; each under the
    // Limit (`adjust_limit_rows_costs`), and the cheapest of those
    // (`get_cheapest_fractional_path`). A key a B-tree leads with makes
    // paths presorted or parameterized by the other side, and a LEFT
    // join's redundant clause other loops, none weighed here: not priced.
    if let Some((count, offset)) = limit {
        // Over a unique key's index (RP-1615): the merges and nested loops
        // `unique_key_other_paths` kept, startup counting, beside the hash
        // paths, and the cheapest under the Limit. Drawn where that is a
        // hash path or the loop over the parameterized index scan.
        if let Some(paths) = &other_paths {
            let (.., kept) = paths.as_ref()?;
            let mut choices: Vec<((f64, f64), Result<JoinPick, KeptPath>)> = Vec::new();
            for &(p, c) in &all_paths {
                if matches!(p, JoinPick::Hash { .. }) {
                    choices.push((c, Ok(p)));
                }
            }
            choices.extend(kept.iter().map(|&k| (k.0, Err(k))));
            let costs: Vec<(f64, f64)> = choices.iter().map(|&(c, _)| c).collect();
            let ((s, t), pick) = choices[joincost::limit_choice_of(&costs, rows, count, offset)?];
            return match pick {
                Ok(pick @ JoinPick::Hash { swap }) => {
                    let (o, i, indexes) = if swap {
                        (b.scan, a.scan, [b.index.clone(), a.index.clone()])
                    } else {
                        (a.scan, b.scan, [a.index.clone(), b.index.clone()])
                    };
                    Some((o, i, (s, t, rows, width), pick, indexes))
                }
                Err((_, Some((b_outer, index_only, param, _, bitmap)), _)) if more.is_empty() => {
                    let (first, second) = if b_outer { (&b, &a) } else { (&a, &b) };
                    Some((
                        first.scan,
                        param,
                        (s, t, rows, width),
                        JoinPick::NestParam {
                            b_outer,
                            index_only,
                            bitmap,
                        },
                        [
                            first.index.clone(),
                            second.key_index_name.clone().map(ScanIndex::plain),
                        ],
                    ))
                }
                Err((_, _, Some((plan, b_outer)))) if !expr_key => {
                    merge_pick(&a, &b, plan, b_outer, (s, t, rows, width))
                }
                _ => None,
            };
        }
        if left_fixed || indexed {
            return None;
        }
        let b_outer = |p: &JoinPick| {
            matches!(
                p,
                JoinPick::Hash { swap: true } | JoinPick::Merge { b_outer: true, .. }
            )
        };
        let mut choices: Vec<(JoinPick, (f64, f64))> = Vec::with_capacity(all_paths.len() + 1);
        for &(p, c) in &all_paths {
            if matches!(p, JoinPick::Hash { .. }) && b_outer(&p) == nest.b_outer {
                let pick = JoinPick::Nest {
                    plan: nest,
                    filters_first: None,
                };
                choices.push((pick, (nest.startup, nest.total)));
            }
            choices.push((p, c));
        }
        let costs: Vec<(f64, f64)> = choices.iter().map(|&(_, c)| c).collect();
        let (pick, (s, t)) = choices[joincost::limit_choice_of(&costs, rows, count, offset)?];
        if let JoinPick::Nest { plan, .. } = pick {
            // Its Join Filter in `order_qual_clauses`' order.
            let filters_first = nest_filters_first()?;
            let (first, second) = if plan.b_outer { (&b, &a) } else { (&a, &b) };
            return Some((
                a.scan,
                b.scan,
                (plan.startup, plan.total, rows, width),
                JoinPick::Nest {
                    plan,
                    filters_first,
                },
                [first.index.clone(), second.index.clone()],
            ));
        }
        let (o, i, indexes) = if b_outer(&pick) {
            (b.scan, a.scan, [b.index.clone(), a.index.clone()])
        } else {
            (a.scan, b.scan, [a.index.clone(), b.index.clone()])
        };
        return Some((o, i, (s, t, rows, width), pick, indexes));
    }
    // The paths in the join clause's order (RP-1119): with no index on a
    // key, the merges over two Sorts -- an inner join's both, its class
    // holding both keys, a LEFT join's with its preserved side outer;
    // over a unique key's index, the cheapest keyed path of those
    // `unique_key_other_paths` weighs. Not known otherwise.
    if let Some(out) = paths {
        out.keyed = if !indexed {
            merges.map(|pair| {
                let m = if left_join {
                    pair.0
                } else {
                    cheaper_merge(&pair).1
                };
                Some((m.startup, m.total))
            })
        } else {
            match &other_paths {
                Some(Some((_, _, _, keyed, _))) => Some(*keyed),
                _ => None,
            }
        };
    }
    // A join whose outer side is cut to a few rows probes the other side's
    // index (RP-1317, a LEFT join's nullable side; RP-1615, an inner
    // join's either). `unique_key_other_paths` weighed the plain nested
    // loops beside it, so where it wins there and beats the hash and merge
    // paths beyond the fuzz factor it is the plan, however near the plain
    // loop comes to those.
    let param_wins =
        matches!(&other_paths, Some(Some((other, _, Some(_), _, _))) if other * 1.01 < t0);
    // So is a merge reading a side presorted through its key's index
    // (RP-1714) where it is still the cheapest path once the hash paths
    // join the ones `unique_key_other_paths` kept: `hash_inner_and_outer`
    // comes after the merges and nested loops of each direction, so each
    // hash path goes through `add_path` against those, and `set_cheapest`
    // then takes the cheapest total, a tie the cheaper startup. A LEFT
    // join's nullable side that its ON's constant restricts, the preserved
    // side cut to a row by its WHERE, is a `Merge Right Join` stopping
    // early in that index, where the plain loop and the hash join come
    // within the fuzz factor of each other; two filtered index scans can
    // make a `Merge Left Join` within the fuzz factor of the hash join,
    // its startup lower. Under an ORDER BY a merge's order keeps it
    // beside a cheaper path (`compare_pathkeys`), not modelled here.
    let merge_wins = match &other_paths {
        Some(Some((other, Some(_), _, _, kept_other))) if !ordered && limit.is_none() => {
            let mut held: Vec<(bool, (f64, f64))> =
                kept_other.iter().map(|k| (k.2.is_some(), k.0)).collect();
            for &(pick, cost) in &all_paths {
                if !matches!(pick, JoinPick::Hash { .. }) {
                    continue;
                }
                // With no LIMIT `compare_path_costs_fuzzily` never finds
                // them different: the new path removes an old one, or is
                // rejected.
                let mut accept = true;
                while let Some(old) = held.first() {
                    let wins = match better(cost, old.1, 1.01) {
                        Some(w) => w,
                        None => better(cost, old.1, 1.000_000_000_1) == Some(true),
                    };
                    if wins {
                        held.remove(0);
                    } else {
                        accept = false;
                        break;
                    }
                }
                if accept {
                    held.push((false, cost));
                }
            }
            held.into_iter()
                .reduce(|best, c| {
                    if c.1 .1 < best.1 .1 || (c.1 .1 == best.1 .1 && c.1 .0 < best.1 .0) {
                        c
                    } else {
                        best
                    }
                })
                .is_some_and(|(is_merge, (_, total))| is_merge && total == *other)
        }
        _ => false,
    };
    let param_wins = param_wins || merge_wins;
    if !left_fixed && !param_wins && nest.total <= t0 * 1.01 {
        // The nested loops are `match_unsorted_outer`'s, each direction's
        // (a LEFT join's one, RP-1613) added after its merge paths and
        // before its hash
        // paths: the nest is kept where it beats every merge `add_path`
        // already holds and no hash path then replaces it
        // (`compare_path_costs_fuzzily`, RP-1171). Over a unique key, its
        // index's merge and parameterized loop are weighed first. Beside
        // further clauses and a join filter (RP-1705) each pair checks
        // them all, its Join Filter in `order_qual_clauses`' order; over
        // an expression key, not modelled.
        if expr_key {
            return None;
        }
        let filters_first = nest_filters_first()?;
        let n = (nest.startup, nest.total);
        let wins = |new: (f64, f64), old: (f64, f64)| match better(new, old, 1.01) {
            Some(w) => w,
            None => better(new, old, 1.000_000_000_1) == Some(true),
        };
        let kept_nest = kept_costs
            .iter()
            .all(|&(hash, c)| if hash { !wins(c, n) } else { wins(n, c) });
        if !kept_nest {
            return None;
        }
        if let Some(paths) = other_paths {
            let (other, merge, nest_param, _, _) = paths?;
            if merge.is_some() || nest_param.is_some() || other * 1.01 < nest.total {
                return None;
            }
        }
        let (first, second) = if nest.b_outer { (&b, &a) } else { (&a, &b) };
        return Some((
            a.scan,
            b.scan,
            (nest.startup, nest.total, rows, width),
            JoinPick::Nest {
                plan: nest,
                filters_first,
            },
            [first.index.clone(), second.index.clone()],
        ));
    }
    if let Some(paths) = other_paths {
        let (other, merge, nest_param, _, _) = paths?;
        // The parameterized nested loop, cheaper beyond the fuzz factor and
        // with no join filter left to check on each pair, is the plan.
        if let Some((b_outer, index_only, param, startup, bitmap)) =
            nest_param.filter(|_| other * 1.01 < t0 && more.is_empty())
        {
            let (first, second) = if b_outer { (&b, &a) } else { (&a, &b) };
            return Some((
                first.scan,
                param,
                (startup, other, rows, width),
                JoinPick::NestParam {
                    b_outer,
                    index_only,
                    bitmap,
                },
                [
                    first.index.clone(),
                    second.key_index_name.clone().map(ScanIndex::plain),
                ],
            ));
        }
        if other <= t0 * 1.01 {
            // Over an expression key, a merge sorting the expression against
            // the presorted index is not drawn yet (RP-1032).
            if expr_key {
                return None;
            }
            // A merge reading a side presorted by its key's index, cheaper
            // beyond the fuzz factor, is the plan (RP-401); anything closer,
            // or another method, is not priced.
            let (plan, b_outer) = merge.filter(|_| other * 1.01 < t0 || merge_wins)?;
            return merge_pick(
                &a,
                &b,
                plan,
                b_outer,
                (plan.startup, plan.total, rows, width),
            );
        }
    }
    let b_first = matches!(
        pick,
        JoinPick::Hash { swap: true } | JoinPick::Merge { b_outer: true, .. }
    );
    let (o, i, indexes) = if b_first {
        (b.scan, a.scan, [b.index, a.index])
    } else {
        (a.scan, b.scan, [a.index, b.index])
    };
    Some((o, i, (s0, t0, rows, width), pick, indexes))
}

/// A LEFT join, or with `anti` the anti join it was reduced to, whose
/// WHERE fixes the outer key of its first clause (`a`'s and `b`'s keys),
/// beside further clauses `more` or a join filter (RP-1495): both sides
/// are filtered by the constant, and the clause is thrown back redundant,
/// its selectivity 1 for any join type (`norm_selec` above 1).
///
/// The paths, in the order `add_paths_to_joinrel` makes them: the nested
/// loop of the preserved side over the nullable side's cheapest path, or
/// a Material of it, every clause and filter checked on each pair; then
/// the hash join on every clause, and for a LEFT join the one hashing the
/// preserved side. An `inner_unique` side, and an anti join, take
/// `compute_semi_anti_join_factors` over every joinqual at JOIN_SEMI.
///
/// Two kinds of path are not weighed, and nothing is priced where one
/// could be the plan. A merge join on `more` (the redundant clause is
/// never a merge clause) costs at least both sides' sorts, so the plan
/// must come in under those. A scan of the nullable side parameterized by
/// the outer row applies the filter and `more` below the join, and an anti
/// join stops reading it at the first match: over an index on the key
/// that is no gain only where the constant leaves one row
/// ([`PgHandler::no_further_index`] excludes an index on another key).
///
/// The first `fixed - 1` clauses of `more` are fixed too (RP-1595), each
/// thrown back redundant as the first one is.
fn fixed_outer_join_of(
    a: HashSide,
    b: HashSide,
    more: &[(HashSide, HashSide)],
    fixed: usize,
    anti: bool,
    filter: JoinFilterCost,
) -> Option<JoinEstimate> {
    use secantus_pgplan::joincost::{self, InPath, JoinSide, KeyStats};
    filter.costly?;
    let (a, b) = under_clause_collation(a, b)?;
    let (redundant, further) = more.split_at(fixed.checked_sub(1)?.min(more.len()));
    if !hash_key_types_match(&a, &b)
        || more.iter().any(|(x, y)| !hash_key_types_match(x, y))
        || std::iter::once(&b)
            .chain(redundant.iter().map(|(_, y)| y))
            .any(|y| y.key_indexed && y.scan.2 > 1.0)
    {
        return None;
    }
    fn key(s: &HashSide) -> KeyStats<'_> {
        KeyStats {
            ndistinct: s.stats.0,
            default_ndistinct: s.default_nd,
            null_frac: s.stats.1,
            mcv: &s.stats.2,
        }
    }
    let side = |s: &HashSide, unique: bool| JoinSide {
        rows: s.scan.2,
        tuples: s.tuples,
        scan: (s.scan.0, s.scan.1),
        startup_scan: (s.scan.0, s.scan.1),
        ordered: None,
        scan_ordered: false,
        unique,
        ndistinct: s.stats.0,
        default_ndistinct: s.default_nd,
        key_ops: 0.0,
        rel_rows: s.rel_rows,
        width: Some(s.scan.3),
        extra: joincost::ExtraKeys {
            n: more.len(),
            ..joincost::ExtraKeys::default()
        },
        null_frac: 0.0,
        mcv_freq: 0.0,
        markable: true,
    };
    let (outer, inner) = (
        side(&a, a.one_row || a.unique),
        side(&b, b.one_row || b.unique),
    );
    let keys_a: Vec<KeyStats<'_>> = std::iter::once(key(&a))
        .chain(more.iter().map(|(x, _)| key(x)))
        .collect();
    let keys_b: Vec<KeyStats<'_>> = std::iter::once(key(&b))
        .chain(more.iter().map(|(_, y)| key(y)))
        .collect();
    // The join clauses' selectivity, a redundant one's 1.
    let selectivity: f64 = further
        .iter()
        .map(|(x, y)| joincost::eqjoinsel_inner(&key(x), &key(y)))
        .product();
    // `compute_semi_anti_join_factors` with `inner_rows` rows inside: each
    // clause's selectivity at JOIN_SEMI or JOIN_ANTI, the filter's too.
    let factors = |pairs: &mut dyn Iterator<Item = (KeyStats<'_>, KeyStats<'_>)>,
                   inner_rows: f64|
     -> Option<(f64, f64)> {
        let clauses: f64 = pairs
            .map(|(x, y)| {
                joincost::clamp_semi_selec(
                    joincost::eqjoinsel_semi(&x, &y, inner_rows),
                    joincost::eqjoinsel_inner(&x, &y),
                    inner_rows,
                )
            })
            .product();
        let semi = clauses * filter.anti_selectivity?;
        let inner = selectivity * filter.selectivity;
        let count = if semi > 0.0 {
            (inner * inner_rows / semi).max(1.0)
        } else {
            1.0
        };
        Some((semi, count))
    };
    let qp = filter.ops * costsize::CPU_OPERATOR_COST;
    let qual = costsize::CPU_OPERATOR_COST * (1.0 + more.len() as f64) + qp;
    let forward = || {
        factors(
            &mut further.iter().map(|(x, y)| (key(x), key(y))),
            inner.rows,
        )
    };
    let (rows, plan, mut costs);
    if anti {
        let f = forward()?;
        rows = outer.rows * (1.0 - f.0);
        plan = joincost::cheapest_nest_loop_anti(a.scan, b.scan, qual, f);
        costs = vec![(plan.startup, plan.total)];
        costs.push(joincost::hash_anti_join(
            &outer,
            &inner,
            selectivity * filter.selectivity,
            f,
            qp,
            &keys_b,
        ));
    } else {
        let f = if inner.unique { Some(forward()?) } else { None };
        rows = (outer.rows * inner.rows * selectivity * filter.selectivity).max(outer.rows);
        plan = joincost::cheapest_nest_loop_left_semi(a.scan, b.scan, qual, f);
        costs = vec![(plan.startup, plan.total)];
        let hash =
            |o: &JoinSide, i: &JoinSide, f: Option<(f64, f64)>, keys: &[KeyStats<'_>]| match f {
                Some(f) => joincost::hash_join_inner_unique(o, i, selectivity, f, qp, keys),
                None => joincost::hash_join_stats_filtered(
                    o,
                    i,
                    selectivity,
                    filter.selectivity,
                    qp,
                    keys,
                ),
            };
        costs.push(hash(&outer, &inner, f, &keys_b));
        let back = if outer.unique {
            Some(factors(
                &mut further.iter().map(|(x, y)| (key(y), key(x))),
                outer.rows,
            )?)
        } else {
            None
        };
        costs.push(hash(&inner, &outer, back, &keys_a));
    }
    let rows = costsize::clamp_row_est(rows * filter.pushed_selectivity);
    let paths: Vec<InPath> = costs
        .iter()
        .map(|&(s, t)| InPath::scan(s, t, rows, None))
        .collect();
    let (kept, cheapest, _) = joincost::base_pathlist(&paths, false)?;
    let won = *kept.get(cheapest)?;
    let (startup, total) = costs[won];
    if !further.is_empty() {
        let sort =
            |s: &HashSide| joincost::cost_sort(s.scan.1, s.scan.2.max(1.0), s.scan.3, None).0;
        let sorts = sort(&a) + sort(&b);
        // The nested loop, fuzzily as cheap as the merge added before it,
        // is kept for its startup; a hash join must cost less.
        let beaten = if won == 0 {
            total <= sorts * 1.01 && startup * 1.01 < sorts
        } else {
            total * 1.01 < sorts
        };
        if !beaten {
            return None;
        }
    }
    let join = (startup, total, rows, a.above + b.above);
    Some(match won {
        0 => (
            a.scan,
            b.scan,
            join,
            JoinPick::Nest {
                plan,
                filters_first: None,
            },
            [a.index, b.index],
        ),
        1 => (
            a.scan,
            b.scan,
            join,
            JoinPick::Hash { swap: false },
            [a.index, b.index],
        ),
        _ => (
            b.scan,
            a.scan,
            join,
            JoinPick::Hash { swap: true },
            [b.index, a.index],
        ),
    })
}

/// A join key's column as `mergejoinscansel` reads it.
fn merge_column(s: &HashSide) -> Option<secantus_pgplan::colstats::Column<'_>> {
    let (stats, slots) = s.column.as_ref()?;
    Some(secantus_pgplan::colstats::Column {
        stats: Some((*stats, slots)),
        unique: s.unique,
        boolean: false,
        numeric: s.numeric,
        scalar: crate::PgHandler::type_key_scalar(&s.pg_type),
        ordered: s.ordered,
        // A string key's place in a bin (`convert_string_to_scalar`) is not
        // read for a merge's scan fractions yet: such a merge stays
        // unpriced, as it was.
        string: false,
        c_collation: false,
        foreign_collation: false,
        collation: None,
        actual: None,
        pad: 0,
        tuples: s.tuples,
    })
}

/// What [`unique_key_other_paths`] finds: the cheapest path's total, a
/// merge over a presorted side where that is it, and a parameterized nested
/// loop where that is it (`b_outer`, whether the inner reads index-only,
/// the inner scan's estimate, the join's startup), the cheapest path in
/// the clause's order, and every unparameterized path `add_path` kept
/// (RP-1615: under a LIMIT the fractional choice weighs them all).
type UniqueKeyPaths = (
    f64,
    Option<(secantus_pgplan::joincost::MergePlan, bool)>,
    Option<ParamLoop>,
    Option<(f64, f64)>,
    Vec<KeptPath>,
);

/// One unparameterized path [`unique_key_other_paths`] kept: `(startup,
/// total)`, and the parameterized loop or the presorted merge it is,
/// where it is one.
type KeptPath = (
    (f64, f64),
    Option<ParamLoop>,
    Option<(secantus_pgplan::joincost::MergePlan, bool)>,
);

/// A nested loop over a parameterized index scan, as
/// [`unique_key_other_paths`] finds it: `b_outer`, whether the inner reads
/// index-only, the inner scan's estimate, the join's startup, and for a
/// bitmap heap scan its Bitmap Index Scan's `(total, rows)` (RP-1616).
type ParamLoop = (bool, bool, Estimate, f64, Option<(f64, f64)>);

/// What [`nested_search`] finds: the pair's cheapest path alone
/// (`(startup, total, rows)`), and the plan over it.
struct NestedSearch {
    pair: (f64, f64, f64),
    plan: NestedPlan,
}

/// [`NestedPairPlan`] before it is drawn, each cost `(startup, total,
/// rows)`.
enum NestedPlan {
    Hash {
        total: f64,
    },
    Param {
        top: (f64, f64, f64),
        pair: (f64, f64, f64),
        key: (f64, f64, f64),
    },
}

/// [`PgHandler::nested_pair_plan`]'s search, which the executor's
/// (`three_table_plan`) asks too: `ha` and `hb` the pair's sides under its
/// clause, `hs` the preserved table, `hk` the key table under the LEFT
/// join's clause; `key_first` where that is the pair's left table, and
/// `same_key` where both clauses read one column of it.
fn nested_search(
    ha: &HashSide,
    hb: &HashSide,
    hs: &HashSide,
    hk: &HashSide,
    (key_first, same_key): (bool, bool),
    pair_width: i64,
) -> Option<NestedSearch> {
    use secantus_pgplan::joincost::{
        self, base_pathlist, InPath, JoinMethod, JoinRel, JoinSide, KeyStats, RelPaths,
    };
    // The equivalence classes of the top join's key and, where it is
    // another column of the key table, of the pair's clause.
    const TOP: usize = 2;
    const PAIR: usize = 3;
    // Each table's bit: the pair's left and right, then `s`.
    const S: u32 = 4;
    // A key that repeats would also be probed by both other tables'
    // keys at once, for fewer rows than either probe returns.
    if !hk.unique
        || hk
            .key_index
            .as_ref()
            .is_none_or(|ix| ix.index.columns.len() != 1)
    {
        return None;
    }
    let pair_class = if same_key { TOP } else { PAIR };
    if !same_key && (if key_first { ha } else { hb }).key_indexed {
        return None;
    }
    fn key(h: &HashSide) -> KeyStats<'_> {
        KeyStats {
            ndistinct: h.stats.0,
            default_ndistinct: h.default_nd,
            null_frac: h.stats.1,
            mcv: &h.stats.2,
        }
    }
    let join_side = |h: &HashSide| JoinSide {
        rows: h.scan.2,
        tuples: h.tuples,
        scan: (h.scan.0, h.scan.1),
        startup_scan: (h.scan.0, h.scan.1),
        ordered: None,
        scan_ordered: false,
        unique: h.unique,
        ndistinct: h.stats.0,
        default_ndistinct: h.default_nd,
        key_ops: 0.0,
        rel_rows: h.rel_rows,
        width: Some(h.scan.3),
        extra: joincost::ExtraKeys::default(),
        null_frac: h.stats.1,
        mcv_freq: h.stats.2.first().map_or(0.0, |m| f64::from(m.1)),
        markable: true,
    };
    // `mergejoinscansel`, and the clause's selectivity where the keys'
    // distinct counts and NULLs give it.
    let clause = |x: &HashSide, y: &HashSide| -> Option<(f64, f64, f64, f64)> {
        let counted = (1.0 - x.stats.1) * (1.0 - y.stats.1) / x.stats.0.max(y.stats.0).max(1.0);
        let sel = joincost::eqjoinsel_inner(&key(x), &key(y));
        if !hash_key_types_match(x, y) || (sel - counted).abs() > counted * 1e-9 {
            return None;
        }
        joincost::mergejoinscansel(&merge_column(x)?, &merge_column(y)?)
    };
    fn rel_paths<'p>(
        side: JoinSide,
        paths: &'p [InPath],
        (cheapest_total, cheapest_startup): (usize, usize),
        set: u32,
        key_table: u32,
    ) -> RelPaths<'p> {
        RelPaths {
            side,
            paths,
            cheapest_total,
            cheapest_startup,
            set,
            width: side.width.unwrap_or(0),
            unique: side.unique,
            key_table,
        }
    }
    let keep = |cands: Vec<InPath>| -> Option<(Vec<InPath>, (usize, usize))> {
        let (kept, total, startup) = base_pathlist(&cands, false)?;
        Some((kept.iter().map(|&i| cands[i]).collect(), (total, startup)))
    };

    // The pair: `param_source_rels` is `s`, the LEFT join's other side.
    let candidates = |h: &HashSide, other: &HashSide, bit: u32, is_key: bool| {
        let mut out = if is_key {
            whole_paths(hk, TOP)?
        } else {
            whole_paths(h, pair_class)?
        };
        out.extend(probe_paths(h, other, bit, None)?);
        if is_key {
            out.extend(probe_paths(hk, hs, S, None)?);
        }
        Some(out)
    };
    let (pa, ca) = keep(candidates(ha, hb, 2, key_first)?)?;
    let (pb, cb) = keep(candidates(hb, ha, 1, !key_first)?)?;
    let ra = rel_paths(join_side(ha), &pa, ca, 1, 1);
    let rb = rel_paths(join_side(hb), &pb, cb, 2, 2);
    let pair_rows = joincost::join_rows(&ra.side, &rb.side, false);
    let mut pair_rel = JoinRel::new(false);
    pair_rel.set_merge_scansel(clause(ha, hb)?);
    pair_rel.add_paths_general(
        0,
        Some(pair_class),
        Some(pair_class),
        (false, false),
        &|c| c == TOP,
        &ra,
        &rb,
        false,
        pair_rows,
        S,
    );
    let choices = pair_rel.pathlist();
    let cheapest = pair_rel.set_cheapest()?;
    let best = choices[cheapest.0];
    let pair_cost = (best.startup, best.total, pair_rows);
    // A merge join sorting a side whose key an index leads with starts
    // later in PostgreSQL than it is priced here.
    if let JoinMethod::MergeOuterA {
        a_by_index,
        b_by_index,
    }
    | JoinMethod::MergeOuterB {
        a_by_index,
        b_by_index,
    } = best.method
    {
        if (ha.key_indexed && !a_by_index) || (hb.key_indexed && !b_by_index) {
            return None;
        }
    }

    // The LEFT join over every path of it.
    let paths: Vec<InPath> = choices
        .iter()
        .map(|c| InPath {
            req_outer: c.req_outer,
            rescan: c.rescan,
            ..InPath::scan(c.startup, c.total, c.rows, c.class)
        })
        .collect();
    let (ps, cs) = keep(whole_paths(hs, TOP)?)?;
    let rs = rel_paths(join_side(hs), &ps, cs, S, S);
    // Never unique, its key's statistics its base table's
    // (`examine_variable`).
    let pair_side = JoinSide {
        rows: pair_rows,
        scan: (best.startup, best.total),
        startup_scan: (choices[cheapest.1].startup, choices[cheapest.1].total),
        unique: false,
        width: Some(pair_width),
        markable: false,
        ..join_side(hk)
    };
    let key_bit = if key_first { 1 } else { 2 };
    let rp = rel_paths(pair_side, &paths, cheapest, 3, key_bit);
    let rows = joincost::join_rows(&rs.side, &rp.side, true);
    let mut top_rel = JoinRel::new(false);
    top_rel.set_merge_scansel(clause(hs, hk)?);
    top_rel.add_paths_general(
        0,
        Some(TOP),
        Some(TOP),
        (false, false),
        &|_| false,
        &rs,
        &rp,
        true,
        rows,
        0,
    );
    let (won, _) = top_rel.set_cheapest()?;
    let won = top_rel.pathlist()[won];
    let inner = choices[won.b_path];
    if won.hash && won.b_path == cheapest.0 {
        return Some(NestedSearch {
            pair: pair_cost,
            plan: NestedPlan::Hash { total: won.total },
        });
    }
    // The nested loop of `s` into a hash join of the pair whose key
    // table is probed by `s`'s key.
    if won.hash
        || won.memoized
        || !matches!(won.method, JoinMethod::Other)
        || inner.req_outer != S
        || !inner.hash
    {
        return None;
    }
    let (key_path, other_path) = if key_first {
        (pa[inner.a_path], pb[inner.b_path])
    } else {
        (pb[inner.b_path], pa[inner.a_path])
    };
    let (h_other, key_hashed) = if key_first {
        (hb, inner.method == JoinMethod::HashOuterB)
    } else {
        (ha, inner.method != JoinMethod::HashOuterB)
    };
    // Drawn over `s`'s sequential scan, the key table's index scan
    // under the Hash and the other table's sequential scan probing it.
    let probe = probe_paths(hk, hs, S, None)?;
    if !key_hashed
        || key_path != probe[0]
        || other_path != InPath::scan(h_other.scan.0, h_other.scan.1, h_other.scan.2, None)
        || ps[won.a_path] != InPath::scan(hs.scan.0, hs.scan.1, hs.scan.2, None)
    {
        return None;
    }
    Some(NestedSearch {
        pair: pair_cost,
        plan: NestedPlan::Param {
            top: (won.startup, won.total, rows),
            pair: (inner.startup, inner.total, inner.rows),
            key: (key_path.startup, key_path.total, key_path.rows),
        },
    })
}

/// `s`'s unparameterized paths: its cheapest scan, and where a B-tree leads
/// with its key that index read whole, in the order of the key's class
/// `class`. `None` where that index is not modelled.
fn whole_paths(s: &HashSide, class: usize) -> Option<Vec<secantus_pgplan::joincost::InPath>> {
    use secantus_pgplan::joincost::InPath;
    let mut out = vec![InPath::scan(s.scan.0, s.scan.1, s.scan.2, None)];
    if !s.key_indexed {
        return Some(out);
    }
    let k = s.key_index.as_ref()?;
    // A side read through its key's index already scans it in the key's
    // order: no whole-index scan beside it (RP-978).
    if s.reads_key_index() {
        out[0] = InPath::scan(s.scan.0, s.scan.1, s.scan.2, Some(class));
    } else {
        let (st, tt) = costsize::ordered_index_scan_with(
            &k.rel,
            &k.index,
            &k.quals,
            costsize::ColSel::Ndistinct(k.ndistinct),
        );
        out.push(InPath::scan(st, tt, s.scan.2, Some(class)));
    }
    Some(out)
}

/// `s`'s paths probed by `other`'s key, its table's bit `other_bit`: the
/// index scan and the bitmap heap scan of the B-tree leading with `s`'s
/// key, none where there is no such index. `None` where one is not
/// modelled.
fn probe_paths(
    s: &HashSide,
    other: &HashSide,
    other_bit: u32,
    moved: Option<(f64, f64, Option<Option<secantus_pgplan::joincost::MemoKey>>)>,
) -> Option<Vec<secantus_pgplan::joincost::InPath>> {
    probe_paths_with(s, other, other_bit, moved).map(|(paths, _)| paths)
}

/// [`probe_paths`], and where there are any, the bitmap heap scan's Bitmap
/// Index Scan, `(total, rows)` as `create_bitmap_subplan` prints it: what
/// a nested loop over that probe draws under it (RP-1616).
type ProbePaths = (Vec<secantus_pgplan::joincost::InPath>, Option<(f64, f64)>);

fn probe_paths_with(
    s: &HashSide,
    other: &HashSide,
    other_bit: u32,
    moved: Option<(f64, f64, Option<Option<secantus_pgplan::joincost::MemoKey>>)>,
) -> Option<ProbePaths> {
    use secantus_pgplan::joincost::{InPath, MemoKey};
    if !s.key_indexed {
        return Some((Vec::new(), None));
    }
    let k = s.key_index.as_ref()?;
    // The Memoize over it is keyed on the other side's column: its
    // statistics, or a table never analysed's defaults (RP-1019); over an
    // expression the column it reads (RP-1032).
    if !other.no_stats && !other.key_expr {
        other.column.as_ref()?;
    }
    // `get_parameterized_baserel_size`: the WHERE's selectivity and the
    // clause's (`var_eq_non_const`), at most the rows.
    // A join filter reading the side moves into the probe too
    // (`join_clause_is_movable_into`, RP-1615): its `Filter`, checked on
    // every row the scan fetches (`cost_index`'s qpquals), its selectivity
    // among the probe's rows' (`moved`: its operators, its selectivity).
    let (moved_ops, moved_sel) = moved.map_or((0.0, 1.0), |(o, s, _)| (o, s));
    let ppi_rows =
        costsize::clamp_row_est(k.rel.tuples * k.where_sel / k.ndistinct.max(1.0) * moved_sel)
            .min(s.scan.2);
    let mut quals = k.quals.clone();
    if moved_ops != 0.0 {
        quals.push((k.index.field.clone(), costsize::Qual::Filter(moved_ops)));
    }
    let memo_key = MemoKey::column(
        other.group_nd.0,
        other.group_nd.1,
        other.tuples,
        other.scan.2,
    );
    // Beside moved filters the cache key holds their operands over the
    // other side too (RP-1615): none where PostgreSQL makes no Memoize, or
    // where that key is not known (no Memoize is then weighed, and
    // `unique_key_other_paths` draws no loop over the probe).
    let memo_key = match moved {
        None => Some(memo_key),
        Some((.., Some(Some(k)))) => Some(MemoKey {
            rel_rows: other.scan.2,
            ..k
        }),
        Some(_) => None,
    };
    // `genericcostestimate`'s `qual_arg_cost`: the index qual's other
    // operand, an expression over the outer row, evaluated once a scan to
    // make its runtime key -- on the index's startup and total, and so on
    // a bitmap heap scan's (RP-1032).
    let arg_ops = other.key_ops;
    let param = |(startup, total): (f64, f64)| InPath {
        startup,
        total,
        class: None,
        rows: ppi_rows,
        req_outer: other_bit,
        rescan: (startup, total),
        indexed: true,
        memo_key,
    };
    let loops = other.scan.2;
    let (heap, bitmap_index) = costsize::param_bitmap_scan_parts(
        &k.rel,
        &k.index,
        &quals,
        k.ndistinct,
        arg_ops,
        loops,
        ppi_rows,
    )?;
    Some((
        vec![
            param(costsize::param_index_scan(
                &k.rel,
                &k.index,
                &quals,
                k.ndistinct,
                arg_ops,
                loops,
            )?),
            param(heap),
        ],
        Some(bitmap_index),
    ))
}

/// A two-table join as the merge join `plan` over a side read presorted
/// through its key's index (RP-401), the right table outer with
/// `b_outer`, `join` its estimate.
fn merge_pick(
    a: &HashSide,
    b: &HashSide,
    plan: secantus_pgplan::joincost::MergePlan,
    b_outer: bool,
    join: Estimate,
) -> Option<JoinEstimate> {
    let index_of = |s: &HashSide, presorted: bool| -> Option<Option<ScanIndex>> {
        if presorted {
            s.key_index_name.clone().map(|n| Some(ScanIndex::plain(n)))
        } else {
            Some(s.index.clone())
        }
    };
    let (first, second) = if b_outer { (b, a) } else { (a, b) };
    let indexes = [
        index_of(first, plan.presorted.0)?,
        index_of(second, plan.presorted.1)?,
    ];
    Some((
        first.scan,
        second.scan,
        join,
        JoinPick::Merge {
            b_outer,
            plan,
            index_only: (
                plan.presorted.0 && first.key_only_read,
                plan.presorted.1 && second.key_only_read,
            ),
        },
        indexes,
    ))
}

/// The cheapest total of the merge joins and nested loops PostgreSQL's
/// `add_paths_to_joinrel` builds for `a` joined to `b` on one key, unique
/// on a side (RP-377): each side's pathlist as `set_base_rel_pathlists`
/// makes it -- its cheapest unparameterized scan, and for a side whose key
/// a B-tree leads with, that index read whole in the key's order and probed
/// by the other side's key (an index scan and a bitmap heap scan,
/// `get_loop_count` the other side's rows) -- through
/// `JoinRel::add_paths_general` with no hash path. `None` where a side's
/// key index is not modelled, or no such path is built. With `ordered`,
/// the query is ordered by the key, so the paths in its order are kept
/// beside cheaper ones (`truncate_useless_pathkeys` keeps them, RP-1119).
#[allow(clippy::too_many_arguments)]
fn unique_key_other_paths(
    a: &HashSide,
    b: &HashSide,
    side_a: &secantus_pgplan::joincost::JoinSide,
    side_b: &secantus_pgplan::joincost::JoinSide,
    rows: f64,
    left_join: bool,
    filter: JoinFilterCost,
    ordered: bool,
    limit: bool,
) -> Option<UniqueKeyPaths> {
    use secantus_pgplan::joincost::{base_pathlist, InPath, JoinMethod, JoinRel, RelPaths};
    // The join clause's own class (an edge's, `Search`'s numbering).
    const CLASS: usize = 2;
    // The join filters a probe of the other side takes into itself
    // (`join_clause_is_movable_into`, RP-1615): each one reading the
    // probed side -- an inner join's every one, a LEFT join's over its
    // nullable side, which alone it probes. The rest, and a LEFT join's
    // `IS NULL` tests, stay the loop's own quals. Where only some of a
    // LEFT join's filters move, their own selectivity is not known, so
    // neither are the probe's rows: its loop is not drawn.
    let filters = filter.count - filter.null_tests;
    let moves_all = filter.nullable_reads == filters;
    let moved = (moves_all && filter.nullable_reads != 0)
        .then_some((filter.nullable_ops, filter.selectivity));
    // A Memoize over a probe beside them is keyed on their operands too;
    // where that key is not known no loop over the probe is drawn.
    let probe_rows_known = (moves_all || filter.nullable_reads == 0)
        && (moved.is_none() || filter.probe_memo.iter().all(Option::is_some));
    // Each side's paths, and its probe by a bitmap heap scan with that
    // scan's Bitmap Index Scan (RP-1616).
    type Bitmap = Option<(secantus_pgplan::joincost::InPath, (f64, f64))>;
    let paths = |s: &HashSide, other: &HashSide, other_bit: u32, memo| {
        let mut out = whole_paths(s, CLASS)?;
        let (probes, bitmap_index) =
            probe_paths_with(s, other, other_bit, moved.map(|(o, sel)| (o, sel, memo)))?;
        let bitmap: Bitmap = probes.get(1).copied().zip(bitmap_index);
        out.extend(probes);
        Some((out, bitmap))
    };
    let ((pa, bitmap_a), (pb, bitmap_b)) = (
        paths(a, b, 2, filter.probe_memo[1])?,
        paths(b, a, 1, filter.probe_memo[0])?,
    );
    // Under a LIMIT every relation weighs its paths' startup too
    // (`consider_startup`, RP-1615).
    let (ka, ta, sa) = base_pathlist(&pa, limit)?;
    let (kb, tb, sb) = base_pathlist(&pb, limit)?;
    let pa: Vec<InPath> = ka.iter().map(|&i| pa[i]).collect();
    let pb: Vec<InPath> = kb.iter().map(|&i| pb[i]).collect();
    fn rel_paths<'p>(
        side: &secantus_pgplan::joincost::JoinSide,
        paths: &'p [InPath],
        (cheapest_total, cheapest_startup): (usize, usize),
        s: &HashSide,
        bit: u32,
    ) -> RelPaths<'p> {
        RelPaths {
            // `approx_tuple_count` takes the clause's selectivity, the
            // keys' NULLs among it (RP-978).
            side: secantus_pgplan::joincost::JoinSide {
                null_frac: s.stats.1,
                ..*side
            },
            paths,
            cheapest_total,
            cheapest_startup,
            set: bit,
            width: s.scan.3,
            unique: side.unique,
            key_table: bit,
        }
    }
    let ra = rel_paths(side_a, &pa, (ta, sa), a, 1);
    let rb = rel_paths(side_b, &pb, (tb, sb), b, 2);
    let mut rel = JoinRel::without_hash(limit);
    // The join filter, evaluated on each pair a path's clause passes (a
    // nested loop's every pair), RP-381.
    rel.set_filter_cost(filter.ops * costsize::CPU_OPERATOR_COST);
    rel.set_param_filter(
        moved.map_or(0.0, |(ops, _)| ops * costsize::CPU_OPERATOR_COST),
        filter.null_tests != 0 || filter.nullable_reads != filters,
    );
    // `initial_cost_mergejoin`'s scan fractions (RP-401): a merge stops
    // reading an input past the other's largest key.
    if let (Some(ca), Some(cb)) = (merge_column(a), merge_column(b)) {
        if let Some(f) = secantus_pgplan::joincost::mergejoinscansel(&ca, &cb) {
            rel.set_merge_scansel(f);
        }
    }
    rel.add_paths_general(
        0,
        Some(CLASS),
        Some(CLASS),
        (false, false),
        &|_| ordered,
        &ra,
        &rb,
        left_join,
        rows,
        0,
    );
    let best = rel
        .pathlist()
        .into_iter()
        .filter(|p| p.req_outer == 0)
        .reduce(|x, y| if y.total < x.total { y } else { x })?;
    // A merge with a side read presorted through its index: the plan
    // `explain::price_merge_join` draws.
    let merge_of = |best: &secantus_pgplan::joincost::JoinChoice| match best.method {
        JoinMethod::MergeOuterA {
            a_by_index,
            b_by_index,
        }
        | JoinMethod::MergeOuterB {
            a_by_index,
            b_by_index,
        }
        | JoinMethod::MergeRightB {
            a_by_index,
            b_by_index,
        } if a_by_index || b_by_index => rel
            .merge_plan(best, &ra, &rb, left_join)
            .map(|p| (p, !matches!(best.method, JoinMethod::MergeOuterA { .. }))),
        _ => None,
    };
    let merge = merge_of(&best);
    // A nested loop whose inner is the parameterized index scan, with no
    // Memoize over it: the plan `explain::price_param_nest_loop` draws,
    // index-only where the inner reads no column but its key
    // (`check_index_only`). A LEFT join's has the preserved side, `a`,
    // outer (RP-1317).
    let param_loop = |p: &secantus_pgplan::joincost::JoinChoice| -> Option<ParamLoop> {
        match p.method {
            JoinMethod::Other | JoinMethod::NestOuterB if !p.memoized && probe_rows_known => {
                let b_outer = matches!(p.method, JoinMethod::NestOuterB);
                let (inner, paths, side, bitmap) = if b_outer {
                    (a, &pa, p.a_path, bitmap_a)
                } else {
                    (b, &pb, p.b_path, bitmap_b)
                };
                paths
                    .get(side)
                    .filter(|ip| ip.req_outer != 0 && ip.indexed)
                    .filter(|_| {
                        inner
                            .key_index
                            .as_ref()
                            .is_some_and(|k| k.index.columns.len() == 1)
                    })
                    .and_then(|ip| {
                        // The bitmap heap scan probe (RP-1616): drawn over
                        // its Bitmap Index Scan where the side has no
                        // restriction of its own and no filter moves into
                        // the probe, whose quals it would recheck.
                        let bitmap = bitmap.filter(|(b, _)| b == ip).map(|(_, ix)| ix);
                        if bitmap.is_some() && (inner.index.is_some() || moved.is_some()) {
                            return None;
                        }
                        Some((
                            b_outer,
                            inner.key_only_read && bitmap.is_none(),
                            (ip.startup, ip.total, ip.rows, inner.scan.3),
                            p.startup,
                            bitmap,
                        ))
                    })
            }
            _ => None,
        }
    };
    let nest_param = param_loop(&best);
    // The cheapest path in the clause's order (RP-1119), `(startup,
    // total)`: a merge join, or a nested loop over an outer read through
    // its key's index. A merge right join's rows are in no order.
    let keyed = rel
        .cheapest_keyed_on(CLASS)
        .filter(|c| c.req_outer == 0)
        .map(|c| (c.startup, c.total));
    let kept = rel
        .pathlist()
        .into_iter()
        .filter(|p| p.req_outer == 0)
        .map(|p| ((p.startup, p.total), param_loop(&p), merge_of(&p)))
        .collect();
    Some((best.total, merge, nest_param, keyed, kept))
}

/// A priced two-table join: the printed outer scan's, the inner scan's and
/// the join's estimates, the path, and the index each scan reads (outer,
/// inner), `None` for a Seq Scan (RP-369).
/// An ON's conjuncts beside its join clauses, each an inequality or a
/// `<>` between the two tables (RP-375, RP-379): how many, the operators
/// they evaluate on each matched pair (`cost_qual_eval`), and their
/// selectivity (`clauselist_selectivity`).
#[derive(Debug, Clone, Copy)]
/// `pushed_selectivity` is a LEFT join's WHERE quals delayed to it
/// (RP-1130): `calc_joinrel_size_estimate`'s `pselec`, scaling the rows
/// after the outer join's clamp to its preserved side.
pub(crate) struct JoinFilterCost {
    pub(crate) count: usize,
    pub(crate) ops: f64,
    pub(crate) selectivity: f64,
    pub(crate) pushed_selectivity: f64,
    /// Their selectivity at JOIN_ANTI, as `compute_semi_anti_join_factors`
    /// takes it (RP-1237); `None` where one is not modelled there.
    pub(crate) anti_selectivity: Option<f64>,
    /// Whether they cost more than an equality's one operator, so that
    /// `order_qual_clauses` puts them after the join clauses: `None` where
    /// only some do, or they cost differently (RP-1495).
    pub(crate) costly: Option<bool>,
    /// How many of them read the join's right side, a LEFT join's
    /// nullable one: a clause `join_clause_is_movable_into` an index scan
    /// of that side parameterized by the other (RP-1465). The rest read
    /// the left side alone and stay the join's.
    pub(crate) nullable_reads: usize,
    /// Their operators' cost (`cost_qual_eval`), the share of `ops` a
    /// probe of the right side takes into itself (RP-1615).
    pub(crate) nullable_ops: f64,
    /// How many of `count` are a LEFT join's `IS NULL` tests of its
    /// nullable side, quals delayed to the join (RP-1130).
    pub(crate) null_tests: usize,
    /// The cache key of a Memoize over a scan of the right side probed by
    /// the left (`[0]`) and of the left probed by the right (`[1]`), where
    /// the filters reading the probed side move into it (RP-1615): the
    /// join key's operand over the probing side and each moved filter's
    /// (`paraminfo_get_equal_hashops`), as [`PgHandler::memo_key`] gives
    /// it -- `Some(None)` where PostgreSQL makes no Memoize, `None` where
    /// this cannot tell.
    pub(crate) probe_memo: [Option<Option<secantus_pgplan::joincost::MemoKey>>; 2],
}

impl Default for JoinFilterCost {
    fn default() -> Self {
        Self {
            count: 0,
            ops: 0.0,
            selectivity: 1.0,
            pushed_selectivity: 1.0,
            anti_selectivity: Some(1.0),
            costly: Some(false),
            nullable_reads: 0,
            nullable_ops: 0.0,
            null_tests: 0,
            probe_memo: [None, None],
        }
    }
}

pub(crate) type JoinEstimate = (
    Estimate,
    Estimate,
    Estimate,
    JoinPick,
    [Option<ScanIndex>; 2],
);

/// The path a priced two-table join takes (RP-330 to RP-366): a hash join,
/// the left table hashed with `swap`; or a merge join of both sorted
/// inputs, the right table outer with `b_outer`.
#[derive(Debug, Clone, Copy)]
pub(crate) enum JoinPick {
    Hash {
        swap: bool,
    },
    Merge {
        b_outer: bool,
        plan: secantus_pgplan::joincost::MergePlan,
        /// Whether the outer and the inner, read presorted through its
        /// key's index, reads it index-only (`check_index_only`).
        index_only: (bool, bool),
    },
    /// A nested loop over the outer side's scan, its inner the index scan
    /// on the inner side's unique key parameterized by the outer row
    /// (`match_unsorted_outer` over `build_index_paths`' parameterized
    /// path; RP-978): the right table outer with `b_outer`. The inner
    /// estimate is one scan's, as PostgreSQL prints it.
    NestParam {
        b_outer: bool,
        index_only: bool,
        /// The inner read as a Bitmap Heap Scan (RP-1616): its Bitmap
        /// Index Scan's `(total, rows)`; `None` for an index scan.
        bitmap: Option<(f64, f64)>,
    },
    /// A LEFT join's nested loop over the two scans, the preserved side
    /// outer and the ON its join filter (RP-1103): the plain inner, or a
    /// Material of it.
    Nest {
        plan: secantus_pgplan::joincost::NestLoopPlan,
        /// Its Join Filter's order where the ON holds other conjuncts
        /// beside its equalities (RP-1375): `Some(true)` those first,
        /// `Some(false)` the equalities first (`order_qual_clauses`, they
        /// costing less); `None` for the order drawn before.
        filters_first: Option<bool>,
    },
}

/// The filters an equivalence class adds to a LEFT join whose WHERE fixes
/// its outer key, `(alias, column)` each, and that outer key `(alias,
/// column)` (RP-364).
pub(crate) type LeftImplied = (Vec<(String, String)>, (String, String));

/// `filter` is one bound of one column against a constant -- `{a: {$gt:
/// 990}}` -- the shape `clauselist_selectivity` defers as a range clause.
fn single_bound(filter: &Document) -> bool {
    match filter.iter().collect::<Vec<_>>().as_slice() {
        [(k, bson::Bson::Document(d))] if !k.starts_with('$') && d.len() == 1 => {
            bounds_only(filter, k)
        }
        _ => false,
    }
}

/// Does `filter` name `field` only to bound it -- `>`, `>=`, `<`, `<=`
/// against a constant, at its top or under `$and`? Such a qual is a
/// restriction of its scan (`distribute_restrictinfo_to_rels`) and leaves
/// the column's join clause in place, as an equality would not: that one
/// joins the key's equivalence class (RP-363).
fn bounds_only(filter: &Document, field: &str) -> bool {
    filter.iter().all(|(k, v)| match (k.as_str(), v) {
        ("$and", bson::Bson::Array(items)) => items.iter().all(|x| match x {
            bson::Bson::Document(d) => bounds_only(d, field),
            _ => false,
        }),
        (k, bson::Bson::Document(d)) if k == field => {
            !d.is_empty()
                && d.iter().all(|(op, c)| {
                    matches!(op.as_str(), "$gt" | "$gte" | "$lt" | "$lte")
                        && !matches!(c, bson::Bson::Document(_) | bson::Bson::Array(_))
                })
        }
        (k, _) if k == field => false,
        (k, v) if k.starts_with('$') => !filter_names(&bson::doc! { "x": v.clone() }, field),
        (_, bson::Bson::Document(d)) => !filter_names(d, field),
        _ => true,
    })
}

/// Does `filter` leave the join clause on `field` in place? Only a
/// top-level equality of the key with a constant joins its equivalence
/// class (`distribute_qual_to_rels` makes one only of a mergejoinable
/// `=`, RP-363). A bound ([`bounds_only`]), a `<>` or a NOT IN, an OR --
/// even of equalities -- and an IN list of two or more items (a
/// `ScalarArrayOpExpr`, while `a IN (1)` is `a = 1`) are restrictions of
/// the key's scan, which price there (RP-1134).
fn keeps_join_clause(filter: &Document, field: &str) -> bool {
    filter.iter().all(|(k, v)| match (k.as_str(), v) {
        ("$and", bson::Bson::Array(items)) => items.iter().all(|x| match x {
            bson::Bson::Document(d) => keeps_join_clause(d, field),
            _ => false,
        }),
        // An `=` lowered to its storage forms (a numeric's narrow and wide)
        // is the equality, not an OR (RP-1416).
        ("$or", bson::Bson::Array(items)) => {
            match secantus_pgplan::storage_comparison(&bson::doc! { "$or": items.clone() }) {
                Some((f, op, _)) if f == field => op != "$eq",
                _ => items.len() >= 2,
            }
        }
        // `a IS NULL`: a `NullTest`, which `distribute_qual_to_rels` makes
        // no equivalence of (RP-1364).
        (k, bson::Bson::Null) if k == field => true,
        (k, bson::Bson::Document(d)) if k == field => {
            !d.is_empty()
                && d.iter().all(|(op, c)| match (op.as_str(), c) {
                    ("$gt" | "$gte" | "$lt" | "$lte" | "$ne", c) => {
                        !matches!(c, bson::Bson::Document(_) | bson::Bson::Array(_))
                    }
                    ("$in", bson::Bson::Array(items)) => items.len() >= 2,
                    ("$nin", bson::Bson::Array(_)) => true,
                    _ => false,
                })
        }
        _ => bounds_only(&bson::doc! { k: v.clone() }, field),
    })
}

/// A WHERE conjunct over a LEFT join's preserved side alone that the
/// planner pushed, whole, into that side's scan `left` (RP-1027): its
/// restriction (`distribute_qual_to_rels`), priced in the scan.
fn held_by_leaf(left: &secantus_pgplan::joins::JoinNode, c: &Document) -> bool {
    use secantus_pgplan::joins::JoinNode;
    use secantus_pgplan::Statement;
    let JoinNode::Leaf { plan, columns, .. } = left else {
        return false;
    };
    let Statement::Select(leaf) = plan.as_ref() else {
        return false;
    };
    let field = |k: &str| {
        let (_, out) = columns.iter().find(|(ck, _)| ck == k)?;
        let (_, f) = leaf.columns.iter().find(|(o, _)| o == out)?;
        Some(f.clone())
    };
    let Some(c) = scan_fields(c, &field) else {
        return false;
    };
    leaf.filter == c
        || leaf
            .filter
            .get_array("$and")
            .is_ok_and(|items| items.iter().any(|i| i.as_document() == Some(&c)))
        || matches!(c.iter().collect::<Vec<_>>().as_slice(), [(f, v)]
                if PushedConjuncts::new(&leaf.filter).holds(f, v))
}

/// Whether a stored filter reads `field` anywhere (under `$and`, `$or`
/// and operators alike).
fn filter_names(filter: &Document, field: &str) -> bool {
    filter.iter().any(|(k, v)| {
        k == field
            || match v {
                bson::Bson::Document(d) => filter_names(d, field),
                bson::Bson::Array(items) => items.iter().any(|x| match x {
                    bson::Bson::Document(d) => filter_names(d, field),
                    _ => false,
                }),
                _ => false,
            }
    })
}

/// How many top-level conjuncts a select's residual holds: its AND's
/// arguments, or one. `None` for a residual that is not an expression
/// over the joined row.
fn residual_conjuncts(residual: &secantus_pgplan::ColumnExpr) -> Option<usize> {
    use pg_query::protobuf::node::Node as N;
    let secantus_pgplan::ColumnExpr::Row { expr, .. } = residual else {
        return None;
    };
    Some(match expr.node.as_ref() {
        Some(N::BoolExpr(b)) if b.boolop == pg_query::protobuf::BoolExprType::AndExpr as i32 => {
            b.args.len()
        }
        _ => 1,
    })
}

/// `residual` is the equality `left = right` of two joined keys, either
/// way round, and nothing else: the select-level re-check of a comma
/// join's clause (RP-372).
/// `extra`: how many of the residual's conjuncts are the join's filter
/// (RP-375), which may read further keys.
/// Is `e`, a WHERE conjunct over joined keys, an `=` operator expression,
/// whatever its operands? Such a clause between two tables is one an
/// equivalence class can take (`process_equivalence`); any other is not.
fn is_equality_operator(e: &secantus_pgplan::ColumnExpr) -> bool {
    use pg_query::protobuf::node::Node as N;
    let secantus_pgplan::ColumnExpr::Row { expr, .. } = e else {
        return false;
    };
    matches!(expr.node.as_ref(), Some(N::AExpr(a))
        if a.kind == pg_query::protobuf::AExprKind::AexprOp as i32
            && matches!(a.name.as_slice(), [.., op]
                if matches!(op.node.as_ref(), Some(N::String(s)) if s.sval == "=")))
}

/// The stored field of the joined-row key `key`, of one of `leaves`.
fn stored_key(leaves: &[&secantus_pgplan::joins::JoinNode], key: &str) -> Option<String> {
    use secantus_pgplan::joins::JoinNode;
    leaves.iter().find_map(|leaf| {
        let JoinNode::Leaf { plan, columns, .. } = leaf else {
            return None;
        };
        let secantus_pgplan::Statement::Select(scan) = plan.as_ref() else {
            return None;
        };
        let (_, out) = columns.iter().find(|(k, _)| k == key)?;
        let (_, field) = scan.columns.iter().find(|(o, _)| o == out)?;
        Some(field.clone())
    })
}

/// Whether each operand of `e`, an operator expression, is a cast or a
/// COLLATE, which can be a relabelled column: an index on the column
/// matches it (`match_index_to_operand`).
fn relabelled_operands(e: &secantus_pgplan::ColumnExpr) -> [bool; 2] {
    use pg_query::protobuf::node::Node as N;
    let secantus_pgplan::ColumnExpr::Row { expr, .. } = e else {
        return [true; 2];
    };
    let Some(N::AExpr(a)) = expr.node.as_ref() else {
        return [true; 2];
    };
    [&a.lexpr, &a.rexpr].map(|x| {
        matches!(
            x.as_ref().and_then(|x| x.node.as_ref()),
            None | Some(N::TypeCast(_) | N::CollateClause(_))
        )
    })
}

/// What PostgreSQL makes of `f`, a conjunct over several tables of a
/// left-deep chain that joins `order`'s tables on the class `members`
/// ([`ChainQualKind`]). `None` where that is not modelled: an equality of
/// a member with anything but another, of types whose `=` is not known to
/// be mergejoinable, of a boolean constant (`simplify_boolean_equality`),
/// or over a volatile or correlated call.
fn chain_qual_kind(
    f: &secantus_pgplan::joins::JoinFilter,
    members: &[String],
    order: &[&str],
) -> Option<ChainQualKind> {
    use secantus_pgplan::correlated::{has_correlated, is_volatile};
    if !is_equality_operator(&f.expr) {
        return Some(ChainQualKind::Clause);
    }
    let [l, r] = f.operands.as_ref()?;
    let member = |o: &secantus_pgplan::joins::Operand| {
        o.bare && o.keys.first().is_some_and(|k| members.contains(k))
    };
    match (member(l), member(r)) {
        (true, true) => return Some(ChainQualKind::Class),
        (false, false) => {}
        _ => return None,
    }
    if is_volatile(&f.expr) || has_correlated(&f.expr) {
        return None;
    }
    let constant = l.keys.is_empty() || r.keys.is_empty();
    if constant {
        let of = if l.keys.is_empty() { r } else { l };
        let ty = of.type_oid?;
        if ty == 16 || !mergejoinable_pair(ty, ty) {
            return None;
        }
    } else if !mergejoinable_pair(l.type_oid?, r.type_oid?) {
        return None;
    }
    Some(ChainQualKind::Equality {
        swap: swaps_members(&l.keys, &r.keys, order)?,
        constant,
    })
}

/// Whether the `=` of these two types (by oid) is one PostgreSQL 15 marks
/// mergejoinable and a class can take: one built-in scalar type's, or the
/// integers' or floats' across types.
fn mergejoinable_pair(l: i64, r: i64) -> bool {
    // int2, int4, int8; float4, float8.
    let within = |family: &[i64]| family.contains(&l) && family.contains(&r);
    within(&[21, 23, 20])
        || within(&[700, 701])
        || (l == r
            // bool, bytea, "char", name, text, oid, bpchar, varchar, date,
            // time, timestamp, timestamptz, interval, timetz, numeric, uuid.
            && matches!(
                l,
                16 | 17 | 18 | 19 | 25 | 26 | 1042 | 1043 | 1082 | 1083 | 1114 | 1184 | 1186
                    | 1266 | 1700 | 2950
            ))
}

/// Whether a class of two members, over the joined keys `l` and `r` as
/// written, gives the lowest join over both the clause `(r = l)`. At that
/// join, of a left-deep chain over `order`'s tables,
/// `generate_join_implied_equalities_normal` writes the member its outer
/// side computes before its inner side's, and one that needs both sides
/// before either; two such stay as they were added. A constant is always
/// second. `None` for a key of no table in `order`.
fn swaps_members(l: &[String], r: &[String], order: &[&str]) -> Option<bool> {
    let tables = |keys: &[String]| -> Option<Vec<usize>> {
        keys.iter()
            .map(|k| {
                let alias = crate::join_search::alias_of(k);
                order.iter().position(|o| *o == alias)
            })
            .collect()
    };
    let (l, r) = (tables(l)?, tables(r)?);
    let inner = *l.iter().chain(&r).max()?;
    let rank = |m: &[usize]| match (m.iter().any(|t| *t < inner), m.contains(&inner)) {
        (true, true) => 0,
        (true, false) => 1,
        (false, true) => 2,
        (false, false) => 3,
    };
    Some(rank(&r) < rank(&l))
}

pub(crate) fn is_key_equality(
    residual: &secantus_pgplan::ColumnExpr,
    pairs: &[(String, String)],
    extra: usize,
) -> bool {
    use pg_query::protobuf::node::Node as N;
    let secantus_pgplan::ColumnExpr::Row {
        expr,
        fields,
        params,
        ..
    } = residual
    else {
        return false;
    };
    let param = |x: Option<&pg_query::protobuf::Node>| match x.and_then(|x| x.node.as_ref()) {
        Some(N::ParamRef(p)) => usize::try_from(p.number).ok(),
        _ => None,
    };
    let key = |n: usize| {
        n.checked_sub(1)
            .and_then(|i| fields.get(i))
            .map(|f| f.0.as_str())
    };
    // One `=` of two joined keys: the pair it names.
    let equality = |node: &pg_query::protobuf::Node| -> Option<(&str, &str)> {
        let Some(N::AExpr(e)) = node.node.as_ref() else {
            return None;
        };
        let op_is_eq = matches!(e.name.as_slice(), [one]
            if matches!(one.node.as_ref(), Some(N::String(s)) if s.sval == "="));
        if e.kind != pg_query::protobuf::AExprKind::AexprOp as i32 || !op_is_eq {
            return None;
        }
        Some((
            key(param(e.lexpr.as_deref())?)?,
            key(param(e.rexpr.as_deref())?)?,
        ))
    };
    // The residual is the one equality, or an AND of one per pair (RP-374).
    let conjuncts: Vec<Option<(&str, &str)>> = match expr.node.as_ref() {
        Some(N::BoolExpr(b)) if b.boolop == pg_query::protobuf::BoolExprType::AndExpr as i32 => {
            b.args.iter().map(equality).collect()
        }
        _ => vec![equality(expr)],
    };
    if conjuncts.iter().filter(|c| c.is_none()).count() != extra {
        return false;
    }
    let found: Vec<(&str, &str)> = conjuncts.into_iter().flatten().collect();
    let mut keys: Vec<&str> = pairs
        .iter()
        .flat_map(|(l, r)| [l.as_str(), r.as_str()])
        .collect();
    keys.sort_unstable();
    keys.dedup();
    params.is_empty()
        && (fields.len() == keys.len() || (extra > 0 && fields.len() > keys.len()))
        && found.len() == pairs.len()
        && pairs.iter().all(|(l, r)| {
            found.iter().any(|&(x, y)| {
                (x, y) == (l.as_str(), r.as_str()) || (x, y) == (r.as_str(), l.as_str())
            })
        })
}

/// A joined rows' filter as its top-level conjuncts, each one joined-row
/// key against a value or an operator document (`{k: v}`, `{k: {$lt:
/// v}}`), flattening `$and`. Every key names one table, so each conjunct
/// can be pushed to that table's scan (RP-365). `None` for anything else
/// (an `$or`, an expression).
/// Is `e` one operator expression (no AND or OR) reading the columns of
/// two or more tables: a join clause, filtering no single scan?
fn joins_tables(e: &secantus_pgplan::ColumnExpr) -> bool {
    use secantus_pgplan::joins::SEP;
    let secantus_pgplan::ColumnExpr::Row { expr, fields, .. } = e else {
        return false;
    };
    if !matches!(expr.node, Some(pg_query::NodeEnum::AExpr(_))) {
        return false;
    }
    let mut aliases: Vec<&str> = Vec::new();
    for (key, _, _) in fields {
        let Some((alias, _)) = key.split_once(SEP) else {
            return false;
        };
        if !aliases.contains(&alias) {
            aliases.push(alias);
        }
    }
    aliases.len() >= 2
}

/// A filter's top-level conjuncts, each whole: its `$and`'s items and
/// each of its other fields as a one-field document. `None` where an
/// `$and` holds anything but documents.
fn top_conjuncts(filter: &Document) -> Option<Vec<Document>> {
    // One clause under another collation, its mark beside it (RP-1971).
    if secantus_pgplan::collate_mark(filter) {
        return Some(vec![filter.clone()]);
    }
    let mut out = Vec::new();
    for (k, v) in filter {
        if k == "$and" {
            let bson::Bson::Array(items) = v else {
                return None;
            };
            for item in items {
                out.push(item.as_document()?.clone());
            }
        } else {
            let mut d = Document::new();
            d.insert(k.clone(), v.clone());
            out.push(d);
        }
    }
    Some(out)
}

/// Whether an `OR` of a filter's conjunction could be a BitmapOr over the
/// `indexed` stored fields: every arm reads one of them
/// (`generate_bitmap_or_paths` gives up on the whole `OR` when an arm has
/// no index path, RP-1445), so an `OR` with an arm reading none is only a
/// filter of each row a scan fetches. Any other operator reading an
/// indexed field counts as one that could. `None` where one is not of
/// plain comparisons.
fn may_be_bitmap_or(filter: &Document, indexed: &[String]) -> Option<bool> {
    let reads_index = |d: &Document| -> Option<bool> {
        let mut reads = Vec::new();
        crate::filter_fields(d, &mut reads)?;
        Some(reads.iter().any(|f| indexed.contains(f)))
    };
    let mut may = false;
    for (k, v) in filter {
        match (k.as_str(), v) {
            ("$and", bson::Bson::Array(items)) => {
                for item in items {
                    may |= may_be_bitmap_or(item.as_document()?, indexed)?;
                }
            }
            ("$or", bson::Bson::Array(arms)) => {
                let mut every = true;
                for arm in arms {
                    every &= reads_index(arm.as_document()?)?;
                }
                may |= every;
            }
            (op, _) if op.starts_with('$') => {
                let mut d = Document::new();
                d.insert(op, v.clone());
                may |= reads_index(&d)?;
            }
            _ => {}
        }
    }
    Some(may)
}

/// A filter over joined keys as its scan's filter reads it, each key the
/// stored field `field` names, through `$and` / `$or` / `$nor`. `None`
/// where a key names no field of the scan, or for any other operator at a
/// field's place.
fn scan_fields(filter: &Document, field: &dyn Fn(&str) -> Option<String>) -> Option<Document> {
    let mut out = Document::new();
    for (k, v) in filter {
        if matches!(k.as_str(), "$and" | "$or" | "$nor") {
            let bson::Bson::Array(items) = v else {
                return None;
            };
            let items: Vec<bson::Bson> = items
                .iter()
                .map(|i| Some(bson::Bson::Document(scan_fields(i.as_document()?, field)?)))
                .collect::<Option<_>>()?;
            out.insert(k.clone(), items);
        } else if k == "$comment" && secantus_pgplan::collate_mark(filter) {
            // A clause's collation mark (RP-1971).
            out.insert(k.clone(), v.clone());
        } else if k.starts_with('$') {
            return None;
        } else {
            out.insert(field(k)?, v.clone());
        }
    }
    Some(out)
}

/// [`joined_conjuncts`], less each conjunct of another shape -- an OR --
/// that one of `leaves` holds whole in its scan's filter
/// ([`held_by_leaf`]): that relation's restriction
/// (`distribute_qual_to_rels`), priced there (RP-1242). And whether there
/// was one. `None` where no leaf holds it.
fn conjuncts_above(
    filter: &Document,
    leaves: &[&secantus_pgplan::joins::JoinNode],
) -> Option<(Vec<(String, bson::Bson)>, bool)> {
    conjuncts_above_with(filter, leaves, 0)
}

/// [`conjuncts_above`], less `join_ors` conjuncts that are each an OR
/// reading two or more of the joined tables: the join's filter
/// ([`secantus_pgplan::joins::JoinFilter::or_arms`], RP-1432); one the
/// filter does not lower is in the residual instead. `None` where there
/// are more than that.
fn conjuncts_above_with(
    filter: &Document,
    leaves: &[&secantus_pgplan::joins::JoinNode],
    join_ors: usize,
) -> Option<(Vec<(String, bson::Bson)>, bool)> {
    fn aliases(v: &bson::Bson, out: &mut Vec<String>) {
        match v {
            bson::Bson::Document(d) => {
                for (k, v) in d {
                    if let Some((a, _)) = k.split_once(secantus_pgplan::joins::SEP) {
                        if !out.iter().any(|x| x == a) {
                            out.push(a.to_string());
                        }
                    }
                    aliases(v, out);
                }
            }
            bson::Bson::Array(items) => items.iter().for_each(|i| aliases(i, out)),
            _ => {}
        }
    }
    let mut out = Vec::new();
    let mut held = false;
    let mut ors = 0;
    for c in top_conjuncts(filter)? {
        if let Some(plain) = joined_conjuncts(&c) {
            out.extend(plain);
        } else if leaves.iter().any(|l| held_by_leaf(l, &c)) {
            held = true;
        } else if ors < join_ors && c.len() == 1 && c.contains_key("$or") && {
            let mut read = Vec::new();
            aliases(&bson::Bson::Document(c.clone()), &mut read);
            read.len() >= 2
        } {
            ors += 1;
        } else {
            return None;
        }
    }
    (ors <= join_ors).then_some((out, held))
}

fn joined_conjuncts(filter: &Document) -> Option<Vec<(String, bson::Bson)>> {
    let mut out = Vec::new();
    for (k, v) in filter {
        if k == "$and" {
            let bson::Bson::Array(items) = v else {
                return None;
            };
            for item in items {
                let bson::Bson::Document(d) = item else {
                    return None;
                };
                out.extend(joined_conjuncts(d)?);
            }
        } else if k.starts_with('$') || !k.contains(secantus_pgplan::joins::SEP) {
            return None;
        } else {
            out.push((k.clone(), v.clone()));
        }
    }
    Some(out)
}

#[cfg(test)]
mod pushed_conjuncts_tests {
    use super::*;

    #[test]
    fn a_pushed_conjunct_is_found_by_the_values_bson_calls_equal() {
        // RP-388: the lookup that replaced a scan of the `$and` per
        // conjunct must answer as `==` did.
        let filter = bson::doc! { "$and": [
            { "y": 1 },
            { "y": { "$ne": 3 } },
            { "z": -0.0 },
            { "w": { "a": 1, "b": "x" } },
            { "y": 2, "z": 2 },
        ] };
        let pushed = PushedConjuncts::new(&filter);
        assert!(pushed.holds("y", &bson::Bson::Int32(1)));
        assert!(!pushed.holds("y", &bson::Bson::Int64(1)));
        assert!(!pushed.holds("z", &bson::Bson::Int32(1)));
        assert!(pushed.holds("y", &bson::Bson::Document(bson::doc! { "$ne": 3 })));
        assert!(!pushed.holds("y", &bson::Bson::Document(bson::doc! { "$ne": 4 })));
        // `==` calls 0.0 and -0.0 equal, and fields in any order.
        assert!(pushed.holds("z", &bson::Bson::Double(0.0)));
        assert!(pushed.holds("w", &bson::Bson::Document(bson::doc! { "b": "x", "a": 1 })));
        // A conjunct over two fields is not a single-field one.
        assert!(!pushed.holds("y", &bson::Bson::Int32(2)));
        // The filter itself, when it is the one conjunct.
        let one = bson::doc! { "y": 5 };
        assert!(PushedConjuncts::new(&one).holds("y", &bson::Bson::Int32(5)));
        assert!(!PushedConjuncts::new(&one).holds("y", &bson::Bson::Int32(6)));
    }

    #[test]
    fn a_conjunct_of_a_nested_and_is_pushed() {
        // RP-1139: `b <> 'x' and a = 3` pushed to a scan nests the `<>`'s
        // own `$and` (`$ne: null` beside it); each of its conjuncts is
        // one the scan already holds.
        let filter = bson::doc! { "$and": [
            { "$and": [ { "b": { "$ne": "x" } }, { "b": { "$ne": null } } ] },
            { "a": 3 },
        ] };
        let pushed = PushedConjuncts::new(&filter);
        assert!(pushed.holds("b", &bson::Bson::Document(bson::doc! { "$ne": "x" })));
        assert!(pushed.holds("b", &bson::Bson::Document(bson::doc! { "$ne": null })));
        assert!(pushed.holds("a", &bson::Bson::Int32(3)));
        assert!(!pushed.holds("b", &bson::Bson::Document(bson::doc! { "$ne": "y" })));
    }
}

#[cfg(test)]
mod key_bound_tests {
    use super::bounds_only;
    use bson::doc;

    #[test]
    fn a_range_bounds_its_key_and_an_equality_does_not() {
        // A range on the key, alone or beside another column's filter,
        // restricts its scan and keeps the join clause (RP-403).
        assert!(bounds_only(&doc! { "a": { "$gt": 5 } }, "a"));
        assert!(bounds_only(
            &doc! { "$and": [{ "a": { "$gte": 3, "$lt": 20 } }, { "b": "v1" }] },
            "a"
        ));
        // An equality joins the key's equivalence class (RP-363).
        assert!(!bounds_only(&doc! { "a": 5 }, "a"));
        assert!(!bounds_only(&doc! { "a": { "$eq": 5 } }, "a"));
        assert!(!bounds_only(&doc! { "a": { "$in": [1, 2] } }, "a"));
        // The key under an OR is not a bound of the scan.
        assert!(!bounds_only(
            &doc! { "$or": [{ "a": { "$gt": 5 } }, { "b": "v1" }] },
            "a"
        ));
    }

    #[test]
    fn only_an_equality_on_the_key_replaces_its_join_clause() {
        use super::keeps_join_clause;
        // A bound, an OR (of equalities too) and an IN list of two or more
        // restrict the key's scan (RP-1134).
        assert!(keeps_join_clause(&doc! { "a": { "$gt": 5 } }, "a"));
        assert!(keeps_join_clause(
            &doc! { "$or": [{ "a": { "$gt": 900 } }, { "a": { "$lt": 10 } }] },
            "a"
        ));
        assert!(keeps_join_clause(
            &doc! { "$or": [{ "a": 1 }, { "a": 2 }] },
            "a"
        ));
        assert!(keeps_join_clause(&doc! { "a": { "$in": [1, 2, 3] } }, "a"));
        // So do a `<>` and a NOT IN, each with its `$ne: null`.
        assert!(keeps_join_clause(
            &doc! { "$and": [{ "a": { "$ne": 3 } }, { "a": { "$ne": null } }] },
            "a"
        ));
        assert!(keeps_join_clause(
            &doc! { "$and": [{ "a": { "$nin": [3, 4] } }, { "a": { "$ne": null } }] },
            "a"
        ));
        assert!(keeps_join_clause(
            &doc! { "$and": [{ "a": { "$in": [1, 2] } }, { "b": "v1" }] },
            "a"
        ));
        // An equality joins the key's equivalence class (RP-363), and
        // `a IN (1)` is `a = 1`.
        assert!(!keeps_join_clause(&doc! { "a": 5 }, "a"));
        assert!(!keeps_join_clause(&doc! { "a": { "$eq": 5 } }, "a"));
        assert!(!keeps_join_clause(&doc! { "a": { "$in": [1] } }, "a"));
        assert!(!keeps_join_clause(
            &doc! { "$and": [{ "a": 5 }, { "b": "v1" }] },
            "a"
        ));
    }

    #[test]
    fn a_null_test_of_the_key_is_a_restriction_and_no_constant() {
        use super::{keeps_join_clause, key_constant};
        // `a IS NULL` is a `NullTest`, no member of the key's class: the
        // join clause stays, and the key has no constant (RP-1364).
        assert!(keeps_join_clause(&doc! { "a": null }, "a"));
        assert!(keeps_join_clause(
            &doc! { "$and": [{ "a": null }, { "b": "v1" }] },
            "a"
        ));
        assert_eq!(key_constant(&doc! { "a": null }, "a"), None);
        // Beside an equality the equality is still the class's constant.
        assert_eq!(
            key_constant(&doc! { "$and": [{ "a": null }, { "a": 5 }] }, "a"),
            Some(Some(bson::Bson::Int32(5)))
        );
        // `a = NULL` is no null test.
        assert_eq!(
            key_constant(&doc! { "a": { "$eq": null } }, "a"),
            Some(None)
        );
    }
}

#[cfg(test)]
mod bounded_sort_tests {
    use super::{bounded_sort_estimate, SortGucs};

    #[test]
    fn a_limit_bounds_the_sort_to_a_heap() {
        // PostgreSQL 15.19: a Sort under `limit 5` over a Seq Scan of
        // (0.00..17.50 rows=100 width=4) is (19.16..19.41 rows=100).
        let (s, t, r, _) = bounded_sort_estimate((0.0, 17.5, 100.0, 4), SortGucs::new(4096), 5.0);
        assert_eq!(
            (format!("{s:.2}"), format!("{t:.2}"), r),
            ("19.16".into(), "19.41".into(), 100.0)
        );
    }
}

#[cfg(test)]
mod chain_qual_tests {
    use super::{swaps_members, ChainConstant, ChainQual, ChainQualKind};

    /// Each order printed by PostgreSQL 15.20 over `e, k, k2` (RP-1316).
    #[test]
    fn a_chain_s_equality_names_the_member_of_both_sides_then_the_outer_one() {
        let key = |a: &str, c: &str| format!("{a}{}{c}", secantus_pgplan::joins::SEP);
        let (e, k, k2) = (key("e", "b"), key("k", "b"), key("k2", "b"));
        let order = ["e", "k", "k2"];
        let swaps = |l: &[&String], r: &[&String]| {
            let own = |m: &[&String]| m.iter().map(|k| (*k).clone()).collect::<Vec<_>>();
            swaps_members(&own(l), &own(r), &order)
        };
        // `e.b = lower(k.b)`, and written the other way.
        assert_eq!(swaps(&[&e], &[&k]), Some(false));
        assert_eq!(swaps(&[&k], &[&e]), Some(true));
        // `e.b = k.b || k2.b` prints `((k.b || k2.b) = e.b)`.
        assert_eq!(swaps(&[&e], &[&k, &k2]), Some(true));
        // `k.b = e.b || k.b` prints `((e.b || k.b) = k.b)`.
        assert_eq!(swaps(&[&k], &[&e, &k]), Some(true));
        // Two members over both sides stay as written.
        assert_eq!(swaps(&[&e, &k2], &[&k, &k2]), Some(false));
        // `6 = e.a + k.a` prints `((e.a + k.a) = 6)`.
        assert_eq!(swaps(&[], &[&e, &k]), Some(true));
        assert_eq!(swaps(&[&key("x", "b")], &[&e]), None);
    }

    /// The class's equalities go, the rest are sorted by cost, a class's
    /// clause after the others, and a member two equalities share is
    /// declined (RP-1316, RP-1650).
    #[test]
    fn a_chain_s_where_is_what_its_joins_list() {
        let chain = |spanning: Vec<ChainQual>| ChainConstant {
            implied: Vec::new(),
            from: ("e".into(), "a".into()),
            indexes: Vec::new(),
            spanning,
            scans: Vec::new(),
        };
        let rels = || vec!["e".to_string(), "k".to_string()];
        let span = |ops: f64, kind| ChainQual {
            rels: rels(),
            ops,
            kind,
        };
        let qual = |text: &str| (text.to_string(), None, None, rels(), None);
        let equality = |swap| ChainQualKind::Equality {
            swap,
            constant: false,
        };
        let texts = |c: &ChainConstant, q: &[&str]| {
            let quals: Vec<_> = q.iter().map(|t| qual(t)).collect();
            c.join_where(&quals)
                .map(|o| o.into_iter().map(|q| q.0).collect::<Vec<_>>())
        };
        let c = chain(vec![
            span(1.0, ChainQualKind::Class),
            span(2.0, equality(true)),
            span(2.0, ChainQualKind::Clause),
            span(1.0, ChainQualKind::Clause),
        ]);
        assert_eq!(
            texts(
                &c,
                &[
                    "(e.a = k.a)",
                    "(lower(k.\"x = y\") = e.b)",
                    "(lower(e.b) <> k.b)",
                    "(e.b <> k.b)",
                ]
            ),
            Some(vec![
                "(e.b <> k.b)".to_string(),
                "(lower(e.b) <> k.b)".to_string(),
                "(e.b = lower(k.\"x = y\"))".to_string(),
            ])
        );
        let shared = chain(vec![span(2.0, equality(false)), span(2.0, equality(false))]);
        assert_eq!(
            texts(&shared, &["(lower(e.b) = k.b)", "(upper(e.b) = k.b)"]),
            None
        );
        // Not the conjuncts the chain was built from.
        assert_eq!(texts(&shared, &["(lower(e.b) = k.b)"]), None);
    }
}

#[cfg(test)]
mod nest_loop_kept_tests {
    use super::nest_loop_kept;

    /// The nested loop is the path kept where it is cheaper beyond the
    /// 1.01 fuzz, or fuzzily as cheap and cheaper to start; a hash path
    /// within the fuzz and cheaper to start keeps its place (RP-1138).
    #[test]
    fn fuzzy_total_then_startup() {
        // Fuzzily equal totals, the loop far cheaper to start.
        assert!(nest_loop_kept((0.28, 25.805), &[(8.3, 25.8076)]));
        // Clearly cheaper in total.
        assert!(nest_loop_kept((0.28, 20.0), &[(0.0, 25.0)]));
        // Clearly dearer in total.
        assert!(!nest_loop_kept((0.28, 30.0), &[(8.3, 25.0)]));
        // Fuzzily equal totals, the hash path cheaper to start.
        assert!(!nest_loop_kept((8.3, 25.805), &[(0.28, 25.8076)]));
        // It must displace every kept path.
        assert!(!nest_loop_kept((0.28, 25.0), &[(8.3, 25.1), (0.0, 20.0)]));
    }
}

#[cfg(test)]
mod constant_in_class_tests {
    use super::constant_in_class;
    use bson::Bson;

    /// A constant of the column type's operator family is in the column's
    /// equivalence class; one the column is cast to compare with is not
    /// (`a = 5.0` over an integer is `(a)::numeric = 5.0`), nor NULL (RP-1172).
    #[test]
    fn family_not_cast() {
        assert!(constant_in_class("int4", &Bson::Int32(5)));
        assert!(constant_in_class("int4", &Bson::Int64(5)));
        assert!(!constant_in_class(
            "int4",
            &Bson::Decimal128("5.0".parse().expect("decimal"))
        ));
        assert!(!constant_in_class("int4", &Bson::Double(5.0)));
        assert!(!constant_in_class("numeric", &Bson::Double(5.0)));
        assert!(constant_in_class("text", &Bson::String("v1".into())));
        assert!(!constant_in_class("text", &Bson::Null));
        assert!(!constant_in_class(
            "date",
            &Bson::String("2026-01-01".into())
        ));
    }
}

/// Whether an index keying `columns` returns stored field `f` to an
/// index-only scan (`check_index_only`): a column it keys, never an
/// expression index's hidden field, which holds an expression of columns
/// the index does not return -- PostgreSQL pulls the expression's own
/// columns from the query, and finds them in no index column (RP-1797).
pub(crate) fn index_returns(columns: &[String], f: &str) -> bool {
    !secantus_pgplan::is_expression_field(f) && columns.iter().any(|c| c == f)
}
