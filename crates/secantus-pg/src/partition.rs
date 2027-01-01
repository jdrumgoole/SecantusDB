//! Declarative partitioning, the executor half (the planner half and the
//! storage model are described in `secantus_pgplan::partitions`).
//!
//! A partition tree's rows live in its ROOT table. Each partition is a
//! catalog table that the planner sees as a view over its parent restricted
//! to its bound, checked `CASCADED`, so reads and writes through it need no
//! code here. What does: validating a new bound (its type, its arity, overlap
//! with its siblings), routing a row written to a partitioned table
//! (`23514 no partition of relation ... found for row`), moving rows on
//! `ATTACH` / `DETACH`, and taking a partition's rows with it on `DROP` /
//! `TRUNCATE`.
//!
//! Messages and SQLSTATEs measured on PostgreSQL 14.

use std::cmp::Ordering;

use bson::{Bson, Document};
use pgwire::error::{ErrorInfo, PgWireError, PgWireResult};
use secantus_pgcatalog::TableDef;
use secantus_pgplan::partitions::{self, Key, KeyColumn};

use crate::{PgHandler, PlHost};

fn user_err(code: &str, message: impl Into<String>) -> PgWireError {
    PgWireError::UserError(Box::new(ErrorInfo::new(
        "ERROR".into(),
        code.into(),
        message.into(),
    )))
}

/// The table this one is a partition of.
pub(crate) fn parent_of(def: &TableDef) -> Option<&str> {
    def.extra.get_str("partition_of").ok()
}

/// `pg_get_partkeydef`: the strategy and the key, `LIST (k)`. A column
/// key prints through `quote_identifier`, `LIST ("X")` (RP-1229). An
/// expression key prints as ruleutils prints it, `RANGE (((x + 1)))`; one
/// its printer does not reproduce keeps the SQL it was declared with.
pub(crate) fn partkey_text(def: &TableDef) -> Option<String> {
    let strategy = match strategy(def) {
        "range" => "RANGE",
        "list" => "LIST",
        "hash" => "HASH",
        _ => return None,
    };
    let keys: Vec<String> = partitions::table_key_entries(def)
        .into_iter()
        .enumerate()
        .map(|(i, (k, expression))| {
            // Then the key's COLLATE and operator class, where they are not
            // its own (RP-1091).
            let decoration = secantus_pgplan::partitions::key_decoration(def, i, &k);
            let shown = if expression {
                secantus_pgplan::ruleutils::partkey_expr_def(&k, def).unwrap_or(k)
            } else {
                secantus_pgplan::scalar::quote_identifier(&k)
            };
            format!("{shown}{decoration}")
        })
        .collect();
    Some(format!("{strategy} ({})", keys.join(", ")))
}

/// Is `def` a partitioned table (`PARTITION BY`)?
pub(crate) fn is_partitioned(def: &TableDef) -> bool {
    def.extra.get_document("partition_by").is_ok()
}

fn strategy(def: &TableDef) -> &str {
    def.extra
        .get_document("partition_by")
        .ok()
        .and_then(|p| p.get_str("strategy").ok())
        .unwrap_or_default()
}

/// The key in DECLARED order -- a range bound compares its values
/// position by position, so table-column order would pair the wrong ones --
/// each a column or a parenthesised expression, with its type.
fn key_of(parent: &TableDef) -> Key<'_> {
    let by = parent.extra.get_document("partition_by").ok();
    let strs = |k: &str| -> Vec<&str> {
        by.and_then(|b| b.get_array(k).ok())
            .map(|a| a.iter().filter_map(|v| v.as_str()).collect())
            .unwrap_or_default()
    };
    let (names, types) = (strs("columns"), strs("key_types"));
    let expressions = partitions::key_expressions(by);
    Key {
        columns: names
            .iter()
            .enumerate()
            .filter_map(|(i, n)| {
                let expression = expressions.get(i).copied().unwrap_or(false);
                let ty = types.get(i).copied().or_else(|| {
                    parent
                        .column(n)
                        .filter(|_| !expression)
                        .map(|c| c.pg_type.as_str())
                })?;
                Some(KeyColumn {
                    name: n,
                    expression,
                    ty,
                    collation: partitions::key_comparison(parent, i, n, expression, ty),
                    typmod: partitions::key_typmod(parent, n, expression),
                })
            })
            .collect(),
    }
}

/// The key in DECLARED order, with its types and which keys are
/// expressions.
fn ordered_key(parent: &TableDef) -> Vec<(String, String, bool)> {
    key_of(parent)
        .columns
        .into_iter()
        .map(|c| (c.name.to_string(), c.ty.to_string(), c.expression))
        .collect()
}

fn bound_of(def: &TableDef) -> Document {
    def.extra
        .get_document("partition_bound")
        .cloned()
        .unwrap_or_default()
}

fn texts(bound: &Document, field: &str) -> Vec<Option<String>> {
    bound
        .get_array(field)
        .map(|a| a.iter().map(|v| v.as_str().map(str::to_string)).collect())
        .unwrap_or_default()
}

/// One end of a range bound, for ordering: MINVALUE below everything,
/// MAXVALUE above.
#[derive(Clone)]
enum End {
    Min,
    Value(Bson),
    Max,
}

fn cmp_end(a: &End, b: &End) -> Ordering {
    match (a, b) {
        (End::Min, End::Min) | (End::Max, End::Max) => Ordering::Equal,
        (End::Min, _) | (_, End::Max) => Ordering::Less,
        (_, End::Min) | (End::Max, _) => Ordering::Greater,
        (End::Value(x), End::Value(y)) => cmp_datum(x, y).unwrap_or(Ordering::Equal),
    }
}

thread_local! {
    /// The first error a bound comparison met: the collation's comparator
    /// raising (RP-2116). `cmp_end` answers an `Ordering`, so
    /// `prepare_partition` raises it once its checks end, before anything
    /// they concluded.
    static BOUND_COMPARE_ERROR: std::cell::RefCell<Option<secantus_pgplan::Error>> =
        const { std::cell::RefCell::new(None) };
}

/// Two bound datums of one key as `partsupfunc` compares them under the
/// key's collation. An error is kept for `prepare_partition`.
fn cmp_datum(x: &Bson, y: &Bson) -> Option<Ordering> {
    partitions::compare_bound_datums(x, y).unwrap_or_else(|e| {
        BOUND_COMPARE_ERROR.with(|slot| {
            slot.borrow_mut().get_or_insert(e);
        });
        None
    })
}

/// `partition_rbound_cmp`: two range bounds compared column by column, a
/// lower bound above an upper one over the same datums. The magnitude is
/// the 1-based column that decided, which is the datum an error points at.
fn rbound_cmp(a: &[End], a_lower: bool, b: &[End], b_lower: bool) -> i32 {
    let (mut column, mut order) = (0i32, Ordering::Equal);
    for (x, y) in a.iter().zip(b) {
        column += 1;
        order = cmp_end(x, y);
        // Both MINVALUE or both MAXVALUE: equal, whatever follows.
        if order != Ordering::Equal || !matches!(x, End::Value(_)) {
            break;
        }
    }
    if order == Ordering::Equal && a_lower != b_lower {
        order = if a_lower {
            Ordering::Greater
        } else {
            Ordering::Less
        };
    }
    match order {
        Ordering::Equal => 0,
        Ordering::Less => -column,
        Ordering::Greater => column,
    }
}

/// A range-partitioned table's bounds as `create_range_bounds` keeps them:
/// every partition's two bounds in order, one entry for bounds that are
/// equal, and beside each the partition holding the values just below it
/// (`indexes`: none below a lower bound, and none past the last bound).
struct RangeBounds {
    datums: Vec<Vec<End>>,
    indexes: Vec<Option<usize>>,
}

impl RangeBounds {
    fn new(partitions: Vec<(Vec<End>, Vec<End>)>) -> Self {
        let mut all: Vec<(Vec<End>, bool, usize)> = Vec::new();
        for (i, (lo, hi)) in partitions.into_iter().enumerate() {
            all.push((lo, true, i));
            all.push((hi, false, i));
        }
        all.sort_by(|a, b| rbound_cmp(&a.0, a.1, &b.0, b.1).cmp(&0));
        let (mut datums, mut indexes) = (Vec::new(), Vec::new());
        for i in 0..all.len() {
            if i > 0 && rbound_cmp(&all[i].0, true, &all[i - 1].0, true) == 0 {
                continue;
            }
            datums.push(all[i].0.clone());
            indexes.push((!all[i].1).then_some(all[i].2));
        }
        indexes.push(None);
        RangeBounds { datums, indexes }
    }

    /// `partition_range_bsearch`: the greatest bound at or below `probe`
    /// (none: -1), and the result of the last comparison made.
    fn search(&self, probe: &[End], probe_lower: bool) -> (isize, i32) {
        let (mut lo, mut hi) = (-1isize, self.datums.len() as isize - 1);
        let mut cmpval = 0;
        while lo < hi {
            let mid = (lo + hi + 1) / 2;
            let at = mid as usize;
            cmpval = rbound_cmp(
                &self.datums[at],
                self.indexes[at].is_none(),
                probe,
                probe_lower,
            );
            if cmpval <= 0 {
                lo = mid;
                if cmpval == 0 {
                    break;
                }
            } else {
                hi = mid - 1;
            }
        }
        (lo, cmpval)
    }
}

/// An error at parse location `at` of the statement (`parser_errposition`).
fn located(e: PgWireError, at: Option<i32>) -> PgWireError {
    if let Some(at) = at {
        secantus_pgplan::set_error_location(at);
    }
    e
}

impl PgHandler {
    /// The partitions of `parent`, in name order.
    pub(crate) fn partitions_of(&self, parent: &str) -> PgWireResult<Vec<TableDef>> {
        let mut out: Vec<TableDef> = self
            .shared_table_defs()?
            .iter()
            .filter(|d| parent_of(d) == Some(parent))
            .map(|d| TableDef::clone(d))
            .collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    /// Is `table` a partition whose tree's root is one of `tables`?
    pub(crate) fn partition_root_is_among(&self, table: &str, tables: &[String]) -> bool {
        self.lookup(table)
            .filter(|def| parent_of(def).is_some())
            .is_some_and(|def| tables.contains(&self.partition_root(&def).name))
    }

    /// The root of the partition tree `def` belongs to.
    pub(crate) fn partition_root(&self, def: &TableDef) -> TableDef {
        let mut cur = def.clone();
        for _ in 0..64 {
            match parent_of(&cur).and_then(|p| self.lookup(p)) {
                Some(p) => cur = p,
                None => break,
            }
        }
        cur
    }

    /// The condition a row of `part` satisfies, over its parent's columns.
    pub(crate) fn partition_condition(&self, part: &TableDef) -> PgWireResult<Option<String>> {
        let Some(parent) = parent_of(part).and_then(|p| self.lookup(p)) else {
            return Ok(None);
        };
        let siblings: Vec<Document> = self
            .partitions_of(&parent.name)?
            .iter()
            .filter(|s| s.name != part.name)
            .map(bound_of)
            .collect();
        Ok(Some(partitions::bound_condition(
            &key_of(&parent),
            &bound_of(part),
            &siblings,
        )))
    }

    /// The condition over the ROOT's rows selecting exactly `part`'s: its
    /// own bound AND every ancestor's.
    pub(crate) fn partition_path_condition(&self, part: &TableDef) -> PgWireResult<String> {
        let mut conds = Vec::new();
        let mut cur = part.clone();
        for _ in 0..64 {
            let Some(c) = self.partition_condition(&cur)? else {
                break;
            };
            conds.push(c);
            match parent_of(&cur).and_then(|p| self.lookup(p)) {
                Some(p) => cur = p,
                None => break,
            }
        }
        Ok(if conds.is_empty() {
            "true".into()
        } else {
            conds.join(" AND ")
        })
    }

    /// [`Self::partition_path_condition`] among `tables`, an earlier state of
    /// the catalog, with the root of `part`'s tree there.
    pub(crate) fn root_and_condition_among(
        part: &TableDef,
        tables: &std::collections::HashMap<String, TableDef>,
    ) -> (TableDef, Option<String>) {
        let mut conds = Vec::new();
        let mut cur = part;
        for _ in 0..64 {
            let Some(parent) = parent_of(cur).and_then(|p| tables.get(p)) else {
                break;
            };
            let siblings: Vec<Document> = tables
                .values()
                .filter(|s| s.name != cur.name && parent_of(s) == Some(&parent.name))
                .map(bound_of)
                .collect();
            conds.push(partitions::bound_condition(
                &key_of(parent),
                &bound_of(cur),
                &siblings,
            ));
            cur = parent;
        }
        (
            cur.clone(),
            (!conds.is_empty()).then(|| conds.join(" AND ")),
        )
    }

    /// Every partition as the planner reads it: a view over its parent.
    pub(crate) fn partition_views(&self) -> Vec<(String, String)> {
        let Ok(defs) = self.shared_table_defs() else {
            return Vec::new();
        };
        // The partitions alone, not every table (RP-1073).
        self.special_tables(&defs)
            .partitions
            .iter()
            .filter_map(|d| {
                let parent = parent_of(d)?;
                let cond = self.partition_condition(d).ok()??;
                Some((
                    d.name.clone(),
                    format!(
                        "SELECT * FROM {} WHERE {cond}",
                        secantus_pgplan::schemas::key_sql(parent)
                    ),
                ))
            })
            .collect()
    }

    /// Each partition's own column DEFAULTs (those differing from its
    /// parent's), which an INSERT written directly into the partition --
    /// served as a view -- gives a column it omits.
    pub(crate) fn partition_defaults(&self) -> Vec<(String, Vec<(String, String)>)> {
        let Ok(defs) = self.shared_table_defs() else {
            return Vec::new();
        };
        self.special_tables(&defs)
            .partitions
            .iter()
            .filter_map(|d| {
                let parent = self.lookup(parent_of(d)?)?;
                let cols: Vec<(String, String)> = d
                    .columns
                    .iter()
                    .filter_map(|c| {
                        let own = Self::default_expression(c);
                        let inherited = parent
                            .column(&c.name)
                            .map(Self::default_expression)
                            .unwrap_or(Bson::Null);
                        match own {
                            Bson::String(sql) if Bson::String(sql.clone()) != inherited => {
                                Some((c.name.clone(), sql))
                            }
                            _ => None,
                        }
                    })
                    .collect();
                (!cols.is_empty()).then(|| (d.name.clone(), cols))
            })
            .collect()
    }

    /// Publish [`Self::tableoid_expressions`] for the planner. With no
    /// partitioned table each is the table's own oid, a function of the
    /// catalog documents read now, so the planner lists them when a
    /// statement first names the column (RP-911). A partitioned table's
    /// CASE evaluates its partitions' bounds, which is done here.
    pub(crate) fn publish_tableoids(&self) {
        let defs = self.shared_table_defs();
        let comps = self.type_catalog_docs(Self::COMPOSITE_COLLECTION);
        let views = self.type_catalog_docs(Self::VIEW_COLLECTION);
        match (defs, comps, views) {
            // The partitioned tables alone, not every table (RP-1073).
            (Ok(defs), Ok(comps), Ok(views))
                if self.special_tables(&defs).partitioned.is_empty() =>
            {
                secantus_pgplan::partitions::defer_tableoids(move || {
                    let oids = Self::relation_oids_of(comps, views);
                    defs.iter()
                        .map(|d| {
                            let oid = Self::oid_in(&oids, &d.name).unwrap_or(0);
                            (d.name.clone(), format!("{oid}::oid"))
                        })
                        .collect()
                });
            }
            _ => secantus_pgplan::partitions::set_tableoids(self.tableoid_expressions()),
        }
    }

    /// Every table's `tableoid`: its own oid, or -- for a partitioned one --
    /// the oid of the leaf partition each row falls in.
    pub(crate) fn tableoid_expressions(&self) -> Vec<(String, String)> {
        let Ok(defs) = self.shared_table_defs() else {
            return Vec::new();
        };
        let oids = self.relation_oids().unwrap_or_default();
        let oid = |n: &str| Self::oid_in(&oids, n).unwrap_or(0);
        let leaves = |root: &TableDef| -> Vec<(String, String)> {
            // (leaf, its condition over `root`'s rows)
            let mut out = Vec::new();
            let mut stack = vec![root.name.clone()];
            while let Some(level) = stack.pop() {
                for p in defs.iter().filter(|d| parent_of(d) == Some(level.as_str())) {
                    if is_partitioned(p) {
                        stack.push(p.name.clone());
                    } else if let Ok(c) = self.partition_path_condition(p) {
                        out.push((p.name.clone(), c));
                    }
                }
            }
            out
        };
        defs.iter()
            .map(|d| {
                let sql = if is_partitioned(d) {
                    let arms: Vec<String> = leaves(d)
                        .into_iter()
                        .map(|(leaf, cond)| format!("WHEN {cond} THEN {}", oid(&leaf)))
                        .collect();
                    if arms.is_empty() {
                        "NULL::oid".to_string()
                    } else {
                        format!("(CASE {} END)::oid", arms.join(" "))
                    }
                } else {
                    format!("{}::oid", oid(&d.name))
                };
                (d.name.clone(), sql)
            })
            .collect()
    }

    /// Is `name` a partition?
    pub(crate) fn is_partition(&self, name: &str) -> bool {
        self.lookup(name).is_some_and(|d| parent_of(&d).is_some())
    }

    /// A datum's value as the key column's type.
    fn datum_value(&self, text: &str, ty: &str) -> PgWireResult<Bson> {
        let lit = format!("'{}'", text.replace('\'', "''"));
        self.eval_constant_sql(&format!("SELECT {lit}::{ty}"))
    }

    /// A bound datum of `key`, as the key's comparisons see it.
    fn bound_datum(&self, text: &str, key: &KeyColumn<'_>) -> PgWireResult<Bson> {
        key.comparable(self.datum_value(text, key.ty)?)
            .map_err(|e| Self::err(&e))
    }

    fn range_ends(&self, texts: &[Option<String>], key: &Key<'_>) -> PgWireResult<Vec<End>> {
        texts
            .iter()
            .zip(&key.columns)
            .map(|(t, col)| {
                Ok(match t.as_deref() {
                    Some("MINVALUE") => End::Min,
                    Some("MAXVALUE") => End::Max,
                    Some(v) => End::Value(self.bound_datum(v, col)?),
                    None => End::Value(Bson::Null),
                })
            })
            .collect()
    }

    /// Check a new partition's bound against its parent and siblings, and
    /// rewrite its datums to their canonical text (`'2023-1-1'` is stored as
    /// `2023-01-01`, as `pg_get_expr` prints it).
    pub(crate) fn prepare_partition(
        &self,
        name: &str,
        parent_name: &str,
        bound: &mut Document,
    ) -> PgWireResult<()> {
        BOUND_COMPARE_ERROR.with(|slot| slot.borrow_mut().take());
        let checked = self.prepare_partition_compared(name, parent_name, bound);
        // A comparison that raised decided nothing: its error is the answer.
        match BOUND_COMPARE_ERROR.with(|slot| slot.borrow_mut().take()) {
            Some(e) => Err(Self::err(&e)),
            None => checked,
        }
    }

    fn prepare_partition_compared(
        &self,
        name: &str,
        parent_name: &str,
        bound: &mut Document,
    ) -> PgWireResult<()> {
        let parent = self.lookup(parent_name).ok_or_else(|| {
            user_err(
                "42P01",
                format!("relation \"{parent_name}\" does not exist"),
            )
        })?;
        if !is_partitioned(&parent) {
            return Err(user_err(
                "42P17",
                format!("\"{parent_name}\" is not partitioned"),
            ));
        }
        let key = ordered_key(&parent);
        let compared = key_of(&parent);
        // Where the clause and its datums were written, for the errors
        // below; it is not part of the bound the catalog keeps.
        let written = match bound.remove(partitions::BOUND_LOCATIONS) {
            Some(Bson::Document(d)) => d,
            _ => Document::new(),
        };
        let spec_at = written.get_i32("spec").ok();
        let datum_at = |field: &str, i: usize| -> Option<i32> {
            written.get_array(field).ok()?.get(i)?.as_i32()
        };
        let kind = bound.get_str("kind").unwrap_or_default().to_string();
        let strat = strategy(&parent);
        if kind == "default" && strat == "hash" {
            return Err(user_err(
                "42P16",
                "a hash-partitioned table may not have a default partition",
            ));
        }
        if kind != "default" && kind != strat {
            return Err(located(
                user_err(
                    "42P16",
                    format!("invalid bound specification for a {strat} partition"),
                ),
                spec_at,
            ));
        }
        let canonical = |field: &str, bound: &mut Document| -> PgWireResult<()> {
            let mut out = Vec::new();
            for (i, t) in texts(bound, field).into_iter().enumerate() {
                let ty = &key[i.min(key.len() - 1)].1;
                let typmod = compared
                    .columns
                    .get(i.min(key.len() - 1))
                    .map_or(-1, |k| k.typmod);
                out.push(match t.as_deref() {
                    None | Some("MINVALUE") | Some("MAXVALUE") => {
                        t.map(Bson::String).unwrap_or(Bson::Null)
                    }
                    Some(v) if v.eq_ignore_ascii_case("NULL") => {
                        if kind == "range" {
                            return Err(user_err("42P17", "cannot specify NULL in range bound"));
                        }
                        Bson::Null
                    }
                    Some(v) => {
                        let text =
                            self.eval_constant_sql(&format!("SELECT (({v})::{ty})::text"))?;
                        // `transformPartitionBoundValue` coerces to the key's
                        // type AND typmod as an assignment
                        // (`COERCION_ASSIGNMENT`): an over-long
                        // `varchar(n)` / `char(n)` datum is 22001, where an
                        // explicit cast would truncate, and `numeric(p,s)` /
                        // `timestamp(p)` round as an explicit cast does.
                        match text {
                            Bson::String(s) if typmod >= 0 => {
                                if matches!(ty.as_str(), "varchar" | "bpchar")
                                    || secantus_pgplan::bits::is_bit_type(ty)
                                {
                                    secantus_pgplan::fit_assigned_length(
                                        Bson::String(s.clone()),
                                        ty,
                                        typmod,
                                    )
                                    .map_err(|e| Self::err(&e))?;
                                }
                                let full = secantus_pgplan::scalar::format_type_text_public(
                                    ty,
                                    Some(typmod),
                                );
                                match self.eval_constant_sql(&format!(
                                    "SELECT (({v})::{ty}::{full})::text"
                                ))? {
                                    Bson::String(s) => Bson::String(s),
                                    _ => Bson::Null,
                                }
                            }
                            Bson::String(s) => Bson::String(s),
                            _ => Bson::Null,
                        }
                    }
                });
            }
            bound.insert(field, out);
            Ok(())
        };
        match kind.as_str() {
            "range" => {
                for (field, word) in [("from", "FROM"), ("to", "TO")] {
                    if texts(bound, field).len() != key.len() {
                        return Err(user_err(
                            "42P16",
                            format!(
                                "{word} must specify exactly one value per partitioning column"
                            ),
                        ));
                    }
                    canonical(field, bound)?;
                }
            }
            "list" => canonical("values", bound)?,
            "hash" => {
                let modulus = bound.get_i32("modulus").unwrap_or(0);
                let remainder = bound.get_i32("remainder").unwrap_or(0);
                if modulus < 1 {
                    return Err(user_err(
                        "42P16",
                        "modulus for hash partition must be an integer value greater than zero",
                    ));
                }
                if remainder < 0 {
                    return Err(user_err(
                        "42P16",
                        "remainder for hash partition must be an integer value greater than or equal to zero",
                    ));
                }
                if remainder >= modulus {
                    return Err(user_err(
                        "42P16",
                        "remainder for hash partition must be less than modulus",
                    ));
                }
            }
            _ => {}
        }
        let siblings: Vec<TableDef> = self
            .partitions_of(parent_name)?
            .into_iter()
            .filter(|s| s.name != name)
            .collect();
        match kind.as_str() {
            "default" => {
                if let Some(d) = siblings
                    .iter()
                    .find(|s| bound_of(s).get_str("kind") == Ok("default"))
                {
                    return Err(located(
                        user_err(
                            "42P17",
                            format!(
                                "partition \"{name}\" conflicts with existing default partition \"{}\"",
                                d.name
                            ),
                        ),
                        spec_at,
                    ));
                }
            }
            "range" => {
                let lo = self.range_ends(&texts(bound, "from"), &compared)?;
                let hi = self.range_ends(&texts(bound, "to"), &compared)?;
                // `check_new_partition_bound`, in its order and pointing
                // where it points: the datum that decided each comparison.
                let empty = rbound_cmp(&lo, true, &hi, false);
                if empty > 0 {
                    let typed = partitions::qual_keys(&parent);
                    let render = |field: &str| {
                        texts(bound, field)
                            .iter()
                            .zip(&typed)
                            .map(|(t, k)| {
                                partitions::render_datum(
                                    t.as_deref().unwrap_or("NULL"),
                                    &k.ty,
                                    k.typmod,
                                )
                            })
                            .collect::<Vec<_>>()
                            .join(", ")
                    };
                    let mut info = ErrorInfo::new(
                        "ERROR".into(),
                        "42P17".into(),
                        format!("empty range bound specified for partition \"{name}\""),
                    );
                    info.detail = Some(format!(
                        "Specified lower bound ({}) is greater than or equal to upper bound ({}).",
                        render("from"),
                        render("to")
                    ));
                    return Err(located(
                        PgWireError::UserError(Box::new(info)),
                        datum_at("from", empty as usize - 1),
                    ));
                }
                let mut ranged = Vec::new();
                let mut ends = Vec::new();
                for s in &siblings {
                    let b = bound_of(s);
                    if b.get_str("kind") != Ok("range") {
                        continue;
                    }
                    ends.push((
                        self.range_ends(&texts(&b, "from"), &compared)?,
                        self.range_ends(&texts(&b, "to"), &compared)?,
                    ));
                    ranged.push(s);
                }
                let existing = RangeBounds::new(ends);
                // The new lower bound is inside a partition, or in a gap
                // the new upper bound must not reach out of.
                let (offset, cmpval) = existing.search(&lo, true);
                let next = (offset + 1) as usize;
                // The datum the deciding comparison stopped at; the first
                // when it found the bounds equal.
                let column = |cmpval: i32| (cmpval.unsigned_abs() as usize).saturating_sub(1);
                let overlap = match existing.indexes[next] {
                    Some(with) => Some((with, datum_at("from", column(cmpval)))),
                    None if next < existing.datums.len() => {
                        let cmpval = rbound_cmp(&existing.datums[next], true, &hi, false);
                        match existing.indexes[next + 1] {
                            Some(with) if cmpval < 0 => {
                                Some((with, datum_at("to", column(cmpval))))
                            }
                            _ => None,
                        }
                    }
                    None => None,
                };
                if let Some((with, at)) = overlap {
                    return Err(located(
                        user_err(
                            "42P17",
                            format!(
                                "partition \"{name}\" would overlap partition \"{}\"",
                                ranged[with].name
                            ),
                        ),
                        at,
                    ));
                }
            }
            // Every modulus a factor of the next larger, and no two
            // partitions claiming one remainder class (PostgreSQL's rules).
            "hash" => {
                let m = bound.get_i32("modulus").unwrap_or(1);
                let r = bound.get_i32("remainder").unwrap_or(0);
                for s in &siblings {
                    let b = bound_of(s);
                    if b.get_str("kind") != Ok("hash") {
                        continue;
                    }
                    let (m2, r2) = (
                        b.get_i32("modulus").unwrap_or(1),
                        b.get_i32("remainder").unwrap_or(0),
                    );
                    let (small, big) = if m <= m2 { (m, m2) } else { (m2, m) };
                    if big % small != 0 {
                        let mut info = ErrorInfo::new(
                            "ERROR".into(),
                            "42P17".into(),
                            "every hash partition modulus must be a factor of the next larger modulus"
                                .into(),
                        );
                        info.detail = Some(format!(
                            "The new modulus {m} is not {} {m2}, the modulus of existing partition \"{}\".",
                            if m < m2 { "a factor of" } else { "divisible by" },
                            s.name
                        ));
                        return Err(PgWireError::UserError(Box::new(info)));
                    }
                    let (rs, rb) = if m <= m2 { (r, r2) } else { (r2, r) };
                    if rb % small == rs {
                        return Err(located(
                            user_err(
                                "42P17",
                                format!(
                                    "partition \"{name}\" would overlap partition \"{}\"",
                                    s.name
                                ),
                            ),
                            spec_at,
                        ));
                    }
                }
            }
            "list" => {
                let col = &compared.columns[0];
                let mine: Vec<Bson> = texts(bound, "values")
                    .iter()
                    .map(|t| match t {
                        Some(v) => self.bound_datum(v, col),
                        None => Ok(Bson::Null),
                    })
                    .collect::<PgWireResult<_>>()?;
                // Each sibling's values, then the new values in the order
                // written: the first one a sibling holds is the error, at
                // that value.
                let mut held: Vec<(&TableDef, Vec<Bson>)> = Vec::new();
                for s in &siblings {
                    let b = bound_of(s);
                    if b.get_str("kind") != Ok("list") {
                        continue;
                    }
                    let values = texts(&b, "values")
                        .iter()
                        .map(|t| match t {
                            Some(v) => self.bound_datum(v, col),
                            None => Ok(Bson::Null),
                        })
                        .collect::<PgWireResult<Vec<Bson>>>()?;
                    held.push((s, values));
                }
                for (i, m) in mine.iter().enumerate() {
                    let holder = held.iter().find(|(_, values)| {
                        values.iter().any(|v| match (m, v) {
                            (Bson::Null, Bson::Null) => true,
                            (Bson::Null, _) | (_, Bson::Null) => false,
                            _ => cmp_datum(m, v) == Some(Ordering::Equal),
                        })
                    });
                    if let Some((s, _)) = holder {
                        return Err(located(
                            user_err(
                                "42P17",
                                format!(
                                    "partition \"{name}\" would overlap partition \"{}\"",
                                    s.name
                                ),
                            ),
                            datum_at("values", i),
                        ));
                    }
                }
            }
            _ => {}
        }
        // A DEFAULT partition may already hold rows the new bound claims.
        if kind != "default" {
            if let Some(d) = siblings
                .iter()
                .find(|s| bound_of(s).get_str("kind") == Ok("default"))
            {
                let root = self.partition_root(&parent);
                let default_cond = self.partition_path_condition(d)?;
                let new_cond = partitions::bound_condition(&key_of(&parent), bound, &[]);
                for row in self.table_docs(&root.name)? {
                    if self.row_satisfies(&root, &default_cond, &row)?
                        && self.row_satisfies(&root, &new_cond, &row)?
                    {
                        return Err(user_err(
                            "23514",
                            format!(
                                "updated partition constraint for default partition \"{}\" would be violated by some row",
                                d.name
                            ),
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    pub(crate) fn row_satisfies(
        &self,
        def: &TableDef,
        cond: &str,
        row: &Document,
    ) -> PgWireResult<bool> {
        let expr = secantus_pgplan::plan_check_expression(cond, def).map_err(|e| Self::err(&e))?;
        Ok(
            secantus_pgplan::apply_row_expr(&expr, row).map_err(|e| Self::err(&e))?
                == Bson::Boolean(true),
        )
    }

    /// A row written to the partitioned table `def` must land in a partition:
    /// walk down from `def` to a leaf, or fail naming the level that had none.
    pub(crate) fn check_partition_route(&self, def: &TableDef, row: &Document) -> PgWireResult<()> {
        if !is_partitioned(def) {
            return Ok(());
        }
        let mut level = def.clone();
        // The partitioned levels' NOT NULLs and CHECKs, which a partition
        // inherits: `ExecConstraints` checks them on the leaf the row is
        // routed to, and names the leaf (RP-975).
        let mut inherited_checks = def.check_constraints.clone();
        let mut not_null: Vec<String> = def
            .columns
            .iter()
            .filter(|c| !c.nullable || c.pk)
            .map(|c| c.name.clone())
            .collect();
        for _ in 0..64 {
            if !is_partitioned(&level) {
                return Ok(());
            }
            let mut found = None;
            for p in self.partitions_of(&level.name)? {
                if let Some(cond) = self.partition_condition(&p)? {
                    if self.row_satisfies(def, &cond, row)? {
                        found = Some(p);
                        break;
                    }
                }
            }
            match found {
                // The partition's OWN NOT NULLs and CHECKs hold for the rows
                // it takes, whichever table they were written through.
                Some(p) => {
                    if is_partitioned(&p) {
                        for c in &p.check_constraints {
                            if !inherited_checks.iter().any(|k| k.name == c.name) {
                                inherited_checks.push(c.clone());
                            }
                        }
                        not_null.extend(
                            p.columns
                                .iter()
                                .filter(|c| !c.nullable || c.pk)
                                .map(|c| c.name.clone()),
                        );
                    } else {
                        let shaped = Self::reshape_rows(def, &p, std::slice::from_ref(row))?;
                        if let Some(r) = shaped.first() {
                            let mut leaf = p.clone();
                            for c in &mut leaf.columns {
                                if not_null.contains(&c.name) {
                                    c.nullable = false;
                                }
                            }
                            let own = std::mem::take(&mut leaf.check_constraints);
                            leaf.check_constraints = inherited_checks.clone();
                            for c in own {
                                if !leaf.check_constraints.iter().any(|k| k.name == c.name) {
                                    leaf.check_constraints.push(c);
                                }
                            }
                            // `ExecRelCheck` runs them in name order.
                            leaf.check_constraints.sort_by(|a, b| a.name.cmp(&b.name));
                            // A partition's columns are of the parent's types,
                            // whose domains the write has checked already.
                            self.check_row_constraints_with(
                                &leaf,
                                r,
                                crate::DomainChecks::Only(&[]),
                            )?;
                        }
                    }
                    level = p;
                }
                None => {
                    // `ExecBuildSlotPartitionKeyDescription`: each key as
                    // `pg_get_partkeydef_columns` prints it, and its value,
                    // an expression's computed over the row.
                    let (mut names, mut values) = (Vec::new(), Vec::new());
                    for (n, _, expression) in ordered_key(&level) {
                        // Each value by its type's output function (RP-1438).
                        values.push(if expression {
                            let expr = secantus_pgplan::plan_check_expression(&n, def)
                                .map_err(|e| Self::err(&e))?;
                            let v = secantus_pgplan::apply_row_expr(&expr, row)
                                .map_err(|e| Self::err(&e))?;
                            crate::detail_value_text(None, Some(&v))
                        } else {
                            let column = def.column(&n);
                            crate::detail_value_text(
                                column,
                                column.and_then(|c| row.get(c.field())),
                            )
                        });
                        names.push(if expression {
                            // Pretty-printed: no parentheses of its own.
                            secantus_pgplan::ruleutils::expr_def(&n, &level).unwrap_or(n)
                        } else {
                            secantus_pgplan::scalar::quote_identifier(&n)
                        });
                    }
                    // `errtable(rel)`: the level that has no partition for it.
                    return Err(Self::constraint_error(
                        "23514",
                        format!("no partition of relation \"{}\" found for row", level.name),
                        format!(
                            "Partition key of the failing row contains ({}) = ({}).",
                            names.join(", "),
                            values.join(", ")
                        ),
                        &level,
                        None,
                        None,
                    ));
                }
            }
        }
        Ok(())
    }

    /// The partitions a row of `def` passes through, top level first.
    pub(crate) fn route_path(&self, def: &TableDef, row: &Document) -> PgWireResult<Vec<TableDef>> {
        let mut path = Vec::new();
        let mut level = def.clone();
        for _ in 0..64 {
            if !is_partitioned(&level) {
                break;
            }
            let mut next = None;
            for p in self.partitions_of(&level.name)? {
                if let Some(cond) = self.partition_condition(&p)? {
                    if self.row_satisfies(def, &cond, row)? {
                        next = Some(p);
                        break;
                    }
                }
            }
            match next {
                Some(p) => {
                    path.push(p.clone());
                    level = p;
                }
                None => break,
            }
        }
        Ok(path)
    }

    /// A partition's own PRIMARY KEY and UNIQUE constraints, over the rows
    /// the partition holds: `rows` (under the root `def`'s fields) against
    /// its stored rows other than `replacing`, and against one another.
    pub(crate) fn check_partition_unique(
        &self,
        def: &TableDef,
        rows: &[Document],
        replacing: &[Bson],
    ) -> PgWireResult<()> {
        if !is_partitioned(def) {
            return Ok(());
        }
        // (partition, constraint name, columns) -> keys already taken.
        let mut taken: Vec<(String, String, Vec<Vec<Bson>>)> = Vec::new();
        for row in rows {
            for p in self.route_path(def, row)? {
                let mut keys: Vec<(String, Vec<String>)> = Vec::new();
                let pk: Vec<String> = p
                    .columns
                    .iter()
                    .filter(|c| c.pk)
                    .map(|c| c.name.clone())
                    .collect();
                if !pk.is_empty() {
                    keys.push((crate::pk_constraint_name(&p), pk));
                }
                for u in p.unique_constraints.iter().filter(|u| !u.exclusion) {
                    keys.push((u.name.clone(), u.columns.clone()));
                }
                for (name, columns) in keys {
                    let key_of = |d: &Document| -> Option<Vec<Bson>> {
                        columns
                            .iter()
                            .map(|c| {
                                let field = def.column(c).map(|col| col.key_field())?;
                                match secantus_pgplan::field_value(d, &field) {
                                    Bson::Null => None,
                                    v => Some(v),
                                }
                            })
                            .collect()
                    };
                    let Some(key) = key_of(row) else {
                        continue;
                    };
                    let slot = match taken
                        .iter()
                        .position(|(t, n, _)| *t == p.name && *n == name)
                    {
                        Some(i) => i,
                        None => {
                            let stored = match self.partition_rows(&p)? {
                                Some((_, docs)) => docs,
                                None => Vec::new(),
                            };
                            let existing: Vec<Vec<Bson>> = stored
                                .iter()
                                .filter(|d| {
                                    !crate::stored_row_id(d)
                                        .is_some_and(|id| replacing.contains(&id))
                                })
                                .filter_map(key_of)
                                .collect();
                            taken.push((p.name.clone(), name.clone(), existing));
                            taken.len() - 1
                        }
                    };
                    if taken[slot].2.contains(&key) {
                        // As written: a `bpchar` is compared trimmed. Each by
                        // its type's output function (RP-1438).
                        let text: Vec<String> = columns
                            .iter()
                            .zip(&key)
                            .map(|(c, k)| {
                                let column = def.column(c);
                                let v = column.and_then(|col| row.get(col.field()));
                                crate::detail_value_text(column, Some(v.unwrap_or(k)))
                            })
                            .collect();
                        return Err(Self::constraint_error(
                            "23505",
                            format!("duplicate key value violates unique constraint \"{name}\""),
                            format!(
                                "Key ({})=({}) already exists.",
                                columns.join(", "),
                                text.join(", ")
                            ),
                            &p,
                            Some(&name),
                            None,
                        ));
                    }
                    taken[slot].2.push(key);
                }
            }
        }
        Ok(())
    }

    /// The leaf partition a row of the partitioned table `def` lands in.
    pub(crate) fn leaf_for(&self, def: &TableDef, row: &Document) -> PgWireResult<Option<String>> {
        let mut level = def.clone();
        for _ in 0..64 {
            if !is_partitioned(&level) {
                return Ok(Some(level.name));
            }
            let mut next = None;
            for p in self.partitions_of(&level.name)? {
                if let Some(cond) = self.partition_condition(&p)? {
                    if self.row_satisfies(def, &cond, row)? {
                        next = Some(p);
                        break;
                    }
                }
            }
            match next {
                Some(p) => level = p,
                None => return Ok(None),
            }
        }
        Ok(None)
    }

    /// A unique violation in a partitioned table is reported against the
    /// LEAF partition's constraint (`m_lo_pkey`, not `m_pkey`), which is
    /// where PostgreSQL's index lives.
    pub(crate) fn relabel_partition_error(
        &self,
        def: &TableDef,
        rows: &[Document],
        err: PgWireError,
    ) -> PgWireError {
        if parent_of(def).is_some() {
            // A write to a partition (UPDATE or COPY naming it) is stored
            // in its tree's root; the violated index is still the leaf's
            // (RP-1558).
            let root = self.partition_root(def);
            return match Self::reshape_rows(def, &root, rows) {
                Ok(shaped) => self.relabel_partition_error(&root, &shaped, err),
                Err(_) => err,
            };
        }
        if !is_partitioned(def) {
            return err;
        }
        let PgWireError::UserError(mut info) = err else {
            return err;
        };
        if info.code != "23505" {
            return PgWireError::UserError(info);
        }
        let leaves: Vec<Option<String>> = rows
            .iter()
            .map(|r| self.leaf_for(def, r).ok().flatten())
            .collect();
        // Named for the violating row's partition already (`leaf_violation`),
        // its constraint too: a COPY that names the partition has the table
        // right while the constraint is still the root's.
        let bare = |t: &str| secantus_pgplan::schemas::split_key(t).1;
        if leaves
            .iter()
            .flatten()
            .any(|l| info.table.as_deref() == Some(bare(l).as_str()))
            && !info
                .constraint
                .as_deref()
                .is_some_and(|c| self.has_index_named(def, c))
        {
            return PgWireError::UserError(info);
        }
        if let Some(Some(leaf)) = leaves.first() {
            if leaves.iter().all(|l| l.as_deref() == Some(leaf.as_str())) {
                info.message = info
                    .message
                    .replace(&format!("\"{}_", def.name), &format!("\"{leaf}_"));
                // The relation is the leaf too.
                info.table = Some(leaf.clone());
                if let Some(c) = info.constraint.as_mut() {
                    if let Some(rest) = c.strip_prefix(&format!("{}_", def.name)) {
                        *c = format!("{leaf}_{rest}");
                    }
                }
            }
        }
        PgWireError::UserError(info)
    }

    /// Is `name` the primary key, a UNIQUE constraint or an index of `def`
    /// itself?
    fn has_index_named(&self, def: &TableDef, name: &str) -> bool {
        crate::pk_constraint_name(def) == name
            || def.unique_constraints.iter().any(|u| u.name == name)
            || self
                .storage
                .list_indexes_shared(self.db(), &def.name)
                .is_ok_and(|all| all.iter().any(|d| d.get_str("name") == Ok(name)))
    }

    /// Where `COPY ... FROM` into `def` writes: a partition's rows go to its
    /// tree's root (held to the partition's bound), a partitioned table's are
    /// routed. `(table, its def, rows shaped for it)`.
    pub(crate) fn copy_target(
        &self,
        def: &TableDef,
        rows: Vec<Document>,
    ) -> PgWireResult<(String, TableDef, Vec<Document>)> {
        if parent_of(def).is_none() {
            for row in &rows {
                self.check_partition_route(def, row)?;
            }
            return Ok((def.name.clone(), def.clone(), rows));
        }
        let root = self.partition_root(def);
        let cond = self.partition_path_condition(def)?;
        let shaped = Self::reshape_rows(def, &root, &rows)?;
        for row in &shaped {
            if !self.row_satisfies(&root, &cond, row)? {
                let mut info = ErrorInfo::new(
                    "ERROR".into(),
                    "23514".into(),
                    format!(
                        "new row for relation \"{}\" violates partition constraint",
                        def.name
                    ),
                );
                info.detail = Some(Self::failing_row_detail(&root, row));
                return Err(PgWireError::UserError(Box::new(info)));
            }
            self.check_partition_route(&root, row)?;
        }
        Ok((root.name.clone(), root, shaped))
    }

    /// A partition's rows, read from its tree's root, with the root's def
    /// (whose fields they are stored under). `None` for any other table.
    pub(crate) fn partition_rows(
        &self,
        def: &TableDef,
    ) -> PgWireResult<Option<(TableDef, Vec<Document>)>> {
        self.partition_rows_of(def, |root| self.table_docs(root))
    }

    /// [`Self::partition_rows`] with the rows committed since the
    /// transaction's snapshot: the ones a new constraint is checked on.
    pub(crate) fn partition_rows_to_check(
        &self,
        def: &TableDef,
    ) -> PgWireResult<Option<(TableDef, Vec<Document>)>> {
        self.partition_rows_of(def, |root| self.docs_to_index(root))
    }

    fn partition_rows_of(
        &self,
        def: &TableDef,
        docs: impl Fn(&str) -> PgWireResult<Vec<Document>>,
    ) -> PgWireResult<Option<(TableDef, Vec<Document>)>> {
        if parent_of(def).is_none() {
            return Ok(None);
        }
        let root = self.partition_root(def);
        let cond = self.partition_path_condition(def)?;
        let mut rows = Vec::new();
        for row in docs(&root.name)? {
            if self.row_satisfies(&root, &cond, &row)? {
                rows.push(row);
            }
        }
        Ok(Some((root, rows)))
    }

    pub(crate) fn internal_sql(&self, sql: &str) -> PgWireResult<()> {
        let host = PlHost { h: self };
        crate::plpgsql_fn::Host::execute(&host, sql, &[], &[])
            .map(|_| ())
            .map_err(|e| {
                let mut info = ErrorInfo::new("ERROR".into(), e.sqlstate, e.message);
                info.detail = e.detail.map(String::from);
                crate::set_pl_fields(&mut info, e.fields);
                info.hint = e.hint.map(String::from);
                PgWireError::UserError(Box::new(info))
            })
    }

    /// Remove `part`'s rows from its tree's root: its `DROP` and `TRUNCATE`.
    pub(crate) fn delete_partition_rows(&self, part: &TableDef) -> PgWireResult<()> {
        let root = self.partition_root(part);
        let cond = self.partition_path_condition(part)?;
        if self.behind_partition(&root, &cond)? {
            return self.keep_rows_outside(&root, &cond);
        }
        // A step of the DROP or TRUNCATE, not a command of its own.
        crate::command_counter::held(|| {
            self.internal_sql(&format!(
                "DELETE FROM {} WHERE {cond}",
                secantus_pgplan::schemas::key_sql(&root.name)
            ))
        })
    }

    /// Does the running transaction's snapshot see other rows of the
    /// partition of `root` that `cond` accepts than it holds now?
    fn behind_partition(&self, root: &TableDef, cond: &str) -> PgWireResult<bool> {
        let rows = self
            .storage
            .latest_rows(self.db(), &root.name)
            .map_err(|e| Self::storage_err("could not read", e))?;
        for raw in rows.iter().flat_map(|r| r.unseen.iter().chain(&r.deleted)) {
            let row =
                crate::decode_doc(raw).map_err(|e| Self::storage_err("could not read a row", e))?;
            if self.row_satisfies(root, cond, &row)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Take the rows `cond` accepts out of the tree stored in `root` when
    /// the transaction cannot delete some of them: the others are written to
    /// a new file (`clear_table`).
    fn keep_rows_outside(&self, root: &TableDef, cond: &str) -> PgWireResult<()> {
        let mut rows = Vec::new();
        for row in self.docs_to_index(&root.name)? {
            if !self.row_satisfies(root, cond, &row)? {
                rows.push(
                    crate::encode_doc(&row)
                        .map_err(|e| Self::storage_err("could not encode a row", e))?,
                );
            }
        }
        self.replace_table_rows(&root.name, rows)
    }

    /// `docs` (stored under `from`'s fields) as rows of `to`: the values
    /// column by column, shaped as an INSERT into `to` stores them.
    pub(crate) fn reshape_rows(
        from: &TableDef,
        to: &TableDef,
        docs: &[Document],
    ) -> PgWireResult<Vec<Document>> {
        let names: Vec<String> = to.columns.iter().map(|c| c.name.clone()).collect();
        docs.iter()
            .map(|d| {
                let values: Vec<Bson> = to
                    .columns
                    .iter()
                    .map(|c| {
                        from.column(&c.name)
                            .and_then(|fc| d.get(fc.field()).cloned())
                            .unwrap_or(Bson::Null)
                    })
                    .collect();
                secantus_pgplan::insert_row(to, &names, true, values).map_err(|e| Self::err(&e))
            })
            .collect()
    }

    /// Insert already-shaped rows into `table` through the ordinary INSERT
    /// path, so constraints, uniqueness and routing all apply.
    pub(crate) fn insert_shaped(&self, table: &str, rows: Vec<Document>) -> PgWireResult<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let tz = self.session_timezone();
        let sql = format!(
            "INSERT INTO {} DEFAULT VALUES",
            secantus_pgplan::schemas::key_sql(table)
        );
        let stmt = secantus_pgplan::plan_with_session_types_and_subqueries(
            &sql,
            &|n| self.lookup(n),
            &[],
            &[],
            &tz,
            None,
        )
        .map_err(|e| Self::err(&e))?;
        let secantus_pgplan::Statement::Insert(mut ins) = stmt else {
            return Err(user_err("XX000", "could not plan the partition move"));
        };
        ins.rows = rows;
        ins.view_checks.clear();
        self.execute(secantus_pgplan::Statement::Insert(ins), 0)
            .map(|_| ())
    }

    /// `ALTER TABLE parent ATTACH PARTITION name FOR VALUES ...`: the
    /// table's rows move into the tree, each checked against the bound.
    pub(crate) fn attach_partition(
        &self,
        parent: &str,
        name: &str,
        bound: &Document,
    ) -> PgWireResult<()> {
        let parent_def = self
            .lookup(parent)
            .ok_or_else(|| user_err("42P01", format!("relation \"{parent}\" does not exist")))?;
        let mut def = self
            .lookup(name)
            .ok_or_else(|| user_err("42P01", format!("relation \"{name}\" does not exist")))?;
        if parent_of(&def).is_some() {
            return Err(user_err(
                "42P17",
                format!("\"{name}\" is already a partition"),
            ));
        }
        for c in &def.columns {
            if parent_def.column(&c.name).is_none() {
                return Err(user_err(
                    "42804",
                    format!(
                        "table \"{name}\" contains column \"{}\" not found in parent \"{parent}\"",
                        c.name
                    ),
                ));
            }
        }
        for c in &parent_def.columns {
            match def.column(&c.name) {
                None => {
                    return Err(user_err(
                        "42804",
                        format!("child table is missing column \"{}\"", c.name),
                    ))
                }
                Some(own) if own.pg_type != c.pg_type => {
                    return Err(user_err(
                        "42804",
                        format!(
                            "child table \"{name}\" has different type for column \"{}\"",
                            c.name
                        ),
                    ))
                }
                _ => {}
            }
        }
        let mut bound = bound.clone();
        self.prepare_partition(name, parent, &mut bound)?;
        let siblings: Vec<Document> = self.partitions_of(parent)?.iter().map(bound_of).collect();
        let cond = partitions::bound_condition(&key_of(&parent_def), &bound, &siblings);
        let docs = self.docs_to_index(name)?;
        for row in &docs {
            if !self.row_satisfies(&def, &cond, row)? {
                return Err(user_err(
                    "23514",
                    format!("partition constraint of relation \"{name}\" is violated by some row"),
                ));
            }
        }
        let root = self.partition_root(&parent_def);
        let rows = Self::reshape_rows(&def, &root, &docs)?;
        // The catalog first, so the rows route into the new partition; then
        // the rows leave the table's own storage for the tree's.
        def.extra.insert("partition_of", parent);
        def.extra.insert("partition_bound", bound);
        self.rewrite_catalog(name, &def)?;
        self.clear_table(name, "could not attach the partition")?;
        self.insert_shaped(&root.name, rows)?;
        self.publish_user_types();
        Ok(())
    }

    /// `ALTER TABLE parent DETACH PARTITION name`: the partition becomes a
    /// table of its own and takes its rows with it.
    pub(crate) fn detach_partition(&self, parent: &str, name: &str) -> PgWireResult<()> {
        let mut def = self
            .lookup(name)
            .ok_or_else(|| user_err("42P01", format!("relation \"{name}\" does not exist")))?;
        if parent_of(&def) != Some(parent) {
            return Err(user_err(
                "42P01",
                format!("relation \"{name}\" is not a partition of relation \"{parent}\""),
            ));
        }
        let root = self.partition_root(&def);
        let cond = self.partition_path_condition(&def)?;
        let mut docs = Vec::new();
        for row in self.docs_to_index(&root.name)? {
            if self.row_satisfies(&root, &cond, &row)? {
                docs.push(row);
            }
        }
        def.extra.remove("partition_of");
        def.extra.remove("partition_bound");
        let rows = Self::reshape_rows(&root, &def, &docs)?;
        self.rewrite_catalog(name, &def)?;
        if self.behind_partition(&root, &cond)? {
            self.keep_rows_outside(&root, &cond)?;
        } else {
            self.internal_sql(&format!(
                "DELETE FROM {} WHERE {cond}",
                secantus_pgplan::schemas::key_sql(&root.name)
            ))?;
        }
        // The planner must see the table as a table again before its rows
        // are written back to it.
        self.publish_user_types();
        self.insert_shaped(name, rows)
    }

    /// `has_partition_attrs`: a column of the partitioned table `def`'s key,
    /// named or inside a key expression, can be neither dropped nor
    /// retyped (`verb`: "drop" or "alter").
    pub(crate) fn refuse_partition_key_change(
        def: &TableDef,
        column: &str,
        verb: &str,
    ) -> PgWireResult<()> {
        if !partitions::key_uses_column(def, column) {
            return Ok(());
        }
        Err(user_err(
            "42P16",
            format!(
                "cannot {verb} column \"{column}\" because it is part of the partition key of relation \"{}\"",
                secantus_pgplan::schemas::split_key(&def.name).1
            ),
        ))
    }

    /// A partition's columns are its parent's: the structural ALTERs are
    /// refused on it, as PostgreSQL does.
    pub(crate) fn refuse_partition_shape_change(
        action: &secantus_pgplan::AlterTableAction,
    ) -> PgWireResult<()> {
        use secantus_pgplan::AlterTableAction as A;
        let (code, message) = match action {
            // `ATPrepAddColumn`: ERRCODE_WRONG_OBJECT_TYPE.
            A::AddColumn { .. } => ("42809", "cannot add column to a partition".to_string()),
            A::DropColumn { name, .. } => {
                ("42P16", format!("cannot drop inherited column \"{name}\""))
            }
            A::AlterType { column, .. } => (
                "42P16",
                format!("cannot alter inherited column \"{column}\""),
            ),
            _ => return Ok(()),
        };
        Err(user_err(code, message))
    }

    /// RENAME COLUMN on a partitioned table: PostgreSQL's key holds the
    /// column's attnum, so it follows the rename; the stored key here names
    /// the column (or holds an expression's text), so each entry is renamed
    /// (RP-1024). Called with the table's definition before the rename.
    pub(crate) fn rename_partition_key_column(
        def: &mut TableDef,
        old: &str,
        new: &str,
    ) -> PgWireResult<()> {
        let before = def.clone();
        let Ok(by) = def.extra.get_document_mut("partition_by") else {
            return Ok(());
        };
        let expressions = partitions::key_expressions(Some(by));
        let Ok(columns) = by.get_array_mut("columns") else {
            return Ok(());
        };
        for (i, c) in columns.iter_mut().enumerate() {
            let Some(text) = c.as_str() else { continue };
            let expression = expressions.get(i).copied().unwrap_or(false);
            let renamed = if !expression && text == old {
                new.to_string()
            } else if expression {
                let inner = secantus_pgplan::rename_column_in_expression(text, &before, old, new)
                    .map_err(|e| user_err("XX000", e.to_string()))?;
                if inner == text {
                    continue;
                }
                format!("({inner})")
            } else {
                continue;
            };
            *c = Bson::String(renamed);
        }
        Ok(())
    }

    /// After a partitioned table's columns change, its partitions' columns
    /// follow: they are the same columns.
    pub(crate) fn sync_partition_columns(
        &self,
        parent: &TableDef,
        renamed: Option<(&str, &str)>,
    ) -> PgWireResult<()> {
        for mut child in self.partitions_of(&parent.name)? {
            child.columns = parent.columns.clone();
            if let Some((old, new)) = renamed {
                Self::rename_partition_key_column(&mut child, old, new)?;
                Self::rename_column_in_constraints(&mut child, old, new);
                self.rename_column_in_indexes(&child.name, old, new, None)?;
            }
            self.rewrite_catalog(&child.name.clone(), &child)?;
            if is_partitioned(&child) {
                self.sync_partition_columns(&child, renamed)?;
            }
        }
        Ok(())
    }

    /// `relpartbound` as `pg_get_expr` prints it.
    pub(crate) fn partition_bound_text(&self, part: &TableDef) -> Option<String> {
        let parent = self.lookup(parent_of(part)?)?;
        let key = partitions::qual_keys(&parent);
        let bound = bound_of(part);
        let render = |field: &str| -> String {
            texts(&bound, field)
                .iter()
                .enumerate()
                .map(|(i, t)| match t {
                    None => "NULL".to_string(),
                    Some(v) => match key.get(i.min(key.len().saturating_sub(1))) {
                        Some(k) => partitions::render_datum(v, &k.ty, k.typmod),
                        None => partitions::render_datum(v, "text", -1),
                    },
                })
                .collect::<Vec<_>>()
                .join(", ")
        };
        Some(match bound.get_str("kind").unwrap_or_default() {
            "default" => "DEFAULT".into(),
            "list" => format!("FOR VALUES IN ({})", render("values")),
            "hash" => format!(
                "FOR VALUES WITH (modulus {}, remainder {})",
                bound.get_i32("modulus").unwrap_or(0),
                bound.get_i32("remainder").unwrap_or(0)
            ),
            _ => format!("FOR VALUES FROM ({}) TO ({})", render("from"), render("to")),
        })
    }

    /// `pg_partitioned_table.partstrat`, `partattrs`.
    pub(crate) fn partition_strategy(def: &TableDef) -> Option<(&'static str, Vec<i16>)> {
        let strat = match strategy(def) {
            "range" => "r",
            "list" => "l",
            "hash" => "h",
            _ => return None,
        };
        // An expression key is attribute 0, as in `pg_partitioned_table`.
        let attrs = partitions::table_key_entries(def)
            .iter()
            .map(|(n, expression)| {
                def.columns
                    .iter()
                    .position(|c| !expression && c.name == *n)
                    .map_or(0, |i| (i + 1) as i16)
            })
            .collect();
        Some((strat, attrs))
    }
}

#[cfg(test)]
mod bound_tests {
    use super::*;

    fn ends(values: &[i32]) -> Vec<End> {
        values.iter().map(|v| End::Value(Bson::Int32(*v))).collect()
    }

    /// `partition_rbound_cmp`: the sign orders, the magnitude is the column
    /// that decided, and over equal datums an upper bound is the smaller.
    #[test]
    fn rbound_cmp_reports_the_deciding_column() {
        assert_eq!(rbound_cmp(&ends(&[1, 5]), true, &ends(&[1, 9]), true), -2);
        assert_eq!(rbound_cmp(&ends(&[2, 5]), true, &ends(&[1, 9]), true), 1);
        assert_eq!(rbound_cmp(&ends(&[1, 5]), true, &ends(&[1, 5]), true), 0);
        assert_eq!(rbound_cmp(&ends(&[1, 5]), true, &ends(&[1, 5]), false), 2);
        assert_eq!(rbound_cmp(&ends(&[1, 5]), false, &ends(&[1, 5]), true), -2);
        // MINVALUE ends the comparison at its column.
        let min = vec![End::Min, End::Min];
        assert_eq!(rbound_cmp(&min, true, &ends(&[1, 5]), true), -1);
        assert_eq!(rbound_cmp(&min, true, &min, true), 0);
    }

    /// `create_range_bounds` and `partition_range_bsearch` over [1, 5) and
    /// [5, 9): three distinct bounds, the shared one an upper bound.
    #[test]
    fn range_bounds_search_finds_the_bound_at_or_below() {
        let bounds = RangeBounds::new(vec![(ends(&[5]), ends(&[9])), (ends(&[1]), ends(&[5]))]);
        assert_eq!(bounds.datums.len(), 3);
        assert_eq!(bounds.indexes, vec![None, Some(1), Some(0), None]);
        assert_eq!(bounds.search(&ends(&[0]), true).0, -1);
        assert_eq!(bounds.search(&ends(&[1]), true), (0, 0));
        assert_eq!(bounds.search(&ends(&[7]), true).0, 1);
        assert_eq!(bounds.search(&ends(&[9]), true).0, 2);
    }
}
