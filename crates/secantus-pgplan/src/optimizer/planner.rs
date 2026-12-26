//! Planning a single-table SELECT as PostgreSQL 15 does
//! (`query_planner` → `set_base_rel_pathlists` → `grouping_planner` →
//! `create_ordered_paths` / `create_limit_path` → `create_plan`):
//! - every scan path built: sequential, plain and index-only index scans
//!   in either direction, and a bitmap heap scan over each index;
//! - each kept or dropped by [`add_path`] (`compare_path_costs_fuzzily`
//!   and the pathkeys);
//! - ORDER BY met by a path already in order, or a Sort on the cheapest;
//! - LIMIT priced over each (`adjust_limit_rows_costs`);
//! - the cheapest made a [`Plan`].
//!
//! The costs are `costsize`'s, the functions the old planner prices with,
//! so both answer the same where they choose the same path.

use bson::{Bson, Document};

use super::clausesel::{self, PatternOf, WhereClause};
use super::pathnodes::{
    relid_set, BitmapQual, EcMember, EcMemberExpr, EquivalenceClass, IndexClause, Path, PathCommon,
    PathKey, Plan, PlanCosts, PlannerInfo, QualCost, RelOptInfo, RestrictInfo, ScanDirection,
    Strategy,
};
use super::plancat::{Decline, IndexKind, PlannerCatalog, RelationInfo};
use crate::colstats::Op;
use crate::costsize::{self, ColSel, Qual};
use crate::{Nulls, Select};

/// `disable_cost`: added to a path whose kind an `enable_*` setting turns
/// off, so it is chosen only when nothing else serves.
const DISABLE_COST: f64 = 1.0e10;

/// The fuzz `add_path` compares costs within (`STD_FUZZ_FACTOR`).
const STD_FUZZ_FACTOR: f64 = 1.01;

/// The base relation's range-table index.
const RELID: usize = 1;

/// A planned statement: the planner's state and the plan it chose.
#[derive(Debug, Clone)]
pub struct Planned {
    pub info: PlannerInfo,
    pub plan: Plan,
}

/// One sort key by stored field, as the planner compares orders.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SortKey {
    field: String,
    descending: bool,
    nulls_first: bool,
}

/// What the analysis that lowered the statement found about its WHERE
/// before planning (`ExplainOptions`' fields of the same names).
#[derive(Debug, Clone, Copy, Default)]
pub struct Analysed<'a> {
    /// The `false` pseudoconstants a column `=` distinct constants made
    /// (`generate_base_implied_equalities_const`): the analysis kept the
    /// first constant's clause, and each other gates the scan.
    pub one_time_false: usize,
    /// The WHERE folded to constant FALSE or NULL: the relation is dummy.
    pub dummy_relation: bool,
    /// Each top-level `col IN (...)`'s stored field and its list's length,
    /// NULL elements included: the lowered filter drops the NULLs, which
    /// select nothing, but `estimate_array_length` counts them in the cost.
    pub in_lengths: &'a [(String, usize)],
    /// The WHERE's conjuncts that run per row as its residual, each an
    /// expression `clause_selectivity` reads with no statistics of its own
    /// (`ExplainOptions::scan_expr_quals`); `None` where it has none.
    pub expr_quals: Option<&'a [crate::ExprQual]>,
    /// `cost_qual_eval` of the WHERE's pseudoconstant conjuncts, taken out
    /// of the statement planned (`ExplainOptions::gating_qual`, RP-2138):
    /// a scan evaluates them once, at its startup, and is gated by a Result
    /// that prints them. `None` where there are none.
    pub gating_cost: Option<f64>,
}

/// Plan `select`, which [`super::routes`] took, over the catalog's picture
/// of its table; `pattern` gives a lowered pattern match's pattern.
pub fn plan_select(
    select: &Select,
    analysed: Analysed<'_>,
    catalog: &dyn PlannerCatalog,
    pattern: &PatternOf,
) -> Result<Planned, Decline> {
    let unmodelled = |what: &str| Decline::Unmodelled(what.to_string());
    if analysed.dummy_relation {
        return Err(unmodelled("a dummy relation"));
    }
    let one_time_false = analysed.one_time_false > 0;
    let table = select.table.as_str();
    let rel_info = catalog.relation_info(table)?;
    let settings = catalog.settings();

    // `distribute_quals_to_rels`: the WHERE as its conjuncts.
    let clauses: Vec<WhereClause> = if select.filter.is_empty() {
        Vec::new()
    } else {
        clausesel::where_clauses(&select.filter, pattern)
            .ok_or_else(|| unmodelled("a clause of the WHERE"))?
    };
    let column = |f: &str| rel_info.columns.iter().find(|c| c.field == f);
    // `eval_const_expressions`' `simplify_boolean_equality`.
    let clauses = clausesel::bool_vars(clauses, &|f| {
        column(f).is_some_and(|c| c.pg_type.trim_start_matches("pg_catalog.") == "bool")
    });
    // The parser's cast of a column to its constant's type.
    let clauses = clausesel::coerced_columns(clauses, &|f| column(f).map(|c| c.pg_type.clone()));
    let mut fields: Vec<String> = Vec::new();
    fields_of(&clauses, &mut fields);
    // A boolean column an index holds is an index clause of its own
    // (`match_boolean_index_clause`), which is not modelled.
    let mut booleans = Vec::new();
    boolean_fields(&clauses, &mut booleans);
    if booleans.iter().any(|f| {
        rel_info
            .indexes
            .iter()
            .any(|ix| ix.columns.iter().any(|c| &c.field == f))
    }) {
        return Err(unmodelled("a boolean column an index holds"));
    }
    // An ordering of rows whose first column an index holds is an index
    // clause (`match_rowcompare_to_indexcol`), which is not modelled.
    let mut rows = Vec::new();
    row_compare_fields(&clauses, &mut rows);
    if rows.iter().any(|f| {
        rel_info
            .indexes
            .iter()
            .any(|ix| ix.columns.iter().any(|c| &c.field == f))
    }) {
        return Err(unmodelled(
            "an ordering of rows over a column an index holds",
        ));
    }
    let leads_btree = |f: &str| {
        rel_info.indexes.iter().any(|ix| {
            ix.kind == IndexKind::Btree && ix.columns.first().is_some_and(|c| c.field == f)
        })
    };
    let mut sel_columns = Vec::with_capacity(fields.len());
    let mut types = Vec::with_capacity(fields.len());
    for f in &fields {
        let c = column(f).ok_or_else(|| unmodelled("a column the WHERE reads"))?;
        let ordered_keys =
            c.facts.numeric || (c.facts.string && (c.facts.ordered || c.collation.is_some()));
        let actual = (ordered_keys && leads_btree(f))
            .then(|| catalog.actual_range(table, f))
            .flatten();
        sel_columns.push(
            c.selectivity_column(rel_info.tuples, actual)
                .ok_or_else(|| unmodelled("a column's statistics"))?,
        );
        types.push(c.pg_type.clone());
    }
    let at = |f: &str| fields.iter().position(|x| x == f);
    let key = |i: usize, v: &Bson| catalog.stats_key(&types[i], v);
    let written = |f: &str, op: Op, k: &[u8]| catalog.written_bound(table, f, op, k);
    let selectivity_of = |items: &[WhereClause], only: Option<usize>| {
        clausesel::conjunction(items, &sel_columns, &at, &key, &written, only)
    };

    // `set_baserel_size_estimates`.
    let mut selectivity =
        selectivity_of(&clauses, None).ok_or_else(|| unmodelled("the WHERE's selectivity"))?;
    // The residual's expression clauses: `clauselist_selectivity` finds no
    // statistics for an expression (`examine_variable`), so each takes its
    // estimator's default, two bounds on one expression pairing as a range;
    // none pairs with a column's clause, so the two lists multiply.
    let exprs = analysed.expr_quals.unwrap_or_default();
    if !exprs.is_empty() {
        let lowered = |d: &Document| {
            let items = clausesel::coerced_columns(clausesel::where_clauses(d, pattern)?, &|f| {
                column(f).map(|c| c.pg_type.clone())
            });
            let mut inner = Vec::new();
            fields_of(&items, &mut inner);
            if inner.iter().any(|f| at(f).is_none()) {
                return None;
            }
            selectivity_of(&items, None)
        };
        selectivity *= clausesel::expr_selectivity(exprs, rel_info.tuples, &lowered)
            .ok_or_else(|| unmodelled("an expression clause's selectivity"))?;
    }
    // A `false` clause's selectivity is 0.
    let rows =
        costsize::clamp_row_est(rel_info.tuples * if one_time_false { 0.0 } else { selectivity });
    let mut quals = clausesel::cost_quals(&clauses).ok_or_else(|| unmodelled("a clause's cost"))?;
    for (field, q) in &mut quals {
        if let Qual::In(len, nonnull) = q {
            if let Some((_, full)) = analysed
                .in_lengths
                .iter()
                .find(|(f, n)| f == field && *n > *len)
            {
                *q = Qual::In(*full, *nonnull);
            }
        }
    }
    // Each expression clause filters the rows a path fetches: no index
    // holds an expression this plans (`get_relation_info` declines one),
    // so `cost_qual_eval` charges its operators per row as a qpqual.
    quals.extend(exprs.iter().flat_map(|q| q.cost_quals(pattern)));

    let mut info = PlannerInfo {
        rels: vec![None, None],
        tuple_fraction: 1.0,
        settings,
        one_time_false,
        gated: analysed.gating_cost.is_some(),
        ..PlannerInfo::default()
    };
    info.quals = clauses
        .iter()
        .enumerate()
        .map(|(serial, c)| RestrictInfo {
            serial: serial as u32,
            printed: String::new(),
            printed_qualified: String::new(),
            required_relids: relid_set(RELID),
            pseudoconstant: false,
            norm_selec: selectivity_of(std::slice::from_ref(c), None),
            eval_cost: QualCost::default(),
            left_ec: None,
        })
        .collect();

    // `query_pathkeys`: the ORDER BY, without a key an earlier one already
    // sorts by or one an `= constant` holds fixed (`pathkey_is_redundant`:
    // its equivalence class has a constant).
    let constant = |f: &str| {
        clauses
            .iter()
            .any(|c| matches!(c, WhereClause::Cmp(g, Op::Eq, _) if g == f))
    };
    let mut query_keys: Vec<SortKey> = Vec::new();
    for (at, k) in select.order.iter().enumerate() {
        if query_keys.iter().any(|q| q.field == k.field) || constant(&k.field) {
            continue;
        }
        info.order_kept.push(at);
        query_keys.push(SortKey {
            field: k.field.clone(),
            descending: !k.ascending,
            nulls_first: matches!(k.nulls, Nulls::First),
        });
    }
    for k in &query_keys {
        let eclass = info.eq_classes.len();
        info.eq_classes.push(EquivalenceClass {
            members: vec![EcMember {
                expr: EcMemberExpr::Var {
                    relid: RELID,
                    field: k.field.clone(),
                },
                relids: relid_set(RELID),
                is_const: false,
            }],
            ..EquivalenceClass::default()
        });
        info.query_pathkeys.push(PathKey {
            eclass,
            opfamily: 0,
            strategy: if k.descending {
                Strategy::Greater
            } else {
                Strategy::Less
            },
            nulls_first: k.nulls_first,
        });
    }
    // `preprocess_limit`: LIMIT 0 is costed as LIMIT 1.
    let limit = select.limit.map(|n| n.max(1) as f64);
    let offset = select.offset.max(0) as f64;
    if let Some(n) = limit {
        info.limit_tuples = Some(n + offset);
        info.tuple_fraction = n + offset;
    }
    let consider_startup = limit.is_some();

    // The columns the statement reads, for `check_index_only`.
    let mut read: Vec<String> = select.columns.iter().map(|(_, f)| f.clone()).collect();
    read.extend(select.order.iter().map(|k| k.field.clone()));
    read.extend(fields.iter().cloned());
    read.extend(exprs.iter().flat_map(|q| q.fields.iter().cloned()));

    // Each full index as the cost functions take it.
    let index_sel = |f: &str| -> Option<f64> {
        let i = at(f)?;
        clauses
            .iter()
            .any(|c| clausesel::index_qual(c).is_some_and(|(g, _)| g == f))
            .then(|| selectivity_of(&clauses, Some(i)))
            .flatten()
    };
    let rel = costsize::Rel {
        pages: rel_info.pages,
        tuples: rel_info.tuples,
    };
    let mut cost_indexes = Vec::new();
    let mut opt_of = Vec::new();
    for (pos, ix) in rel_info.indexes.iter().enumerate() {
        // A partial index serves only a query that implies its predicate
        // (`check_index_predicates`); `predtest` proves that over printed
        // quals, which the port does not print yet, so its table is left
        // to the old planner rather than planned without the index.
        if ix.predicate.is_some() {
            return Err(Decline::UnsupportedIndex(format!(
                "partial index {} (its predicate is not proved yet)",
                ix.name
            )));
        }
        let names: Vec<String> = ix.columns.iter().map(|c| c.field.clone()).collect();
        let Some(lead) = names.first().cloned() else {
            continue;
        };
        let covers = |f: &String| names.contains(f) || ix.include.contains(f);
        let index_only =
            settings.enable_indexonlyscan && ix.kind == IndexKind::Btree && read.iter().all(covers);
        let correlation =
            correlation_of(&rel_info, &lead).map(|c| if names.len() > 1 { c * 0.75 } else { c });
        cost_indexes.push(costsize::Index {
            field: lead,
            unique: ix.unique && names.len() == 1,
            pages: ix.pages,
            height: ix.tree_height,
            columns: names.clone(),
            correlation,
            visible: if index_only { rel_info.allvisfrac } else { 0.0 },
            tuples: None,
            predicate: None,
            hash: ix.kind == IndexKind::Hash,
            later: names[1..]
                .iter()
                .filter(|f| fields.contains(f))
                .map(|f| (f.clone(), index_sel(f).unwrap_or(1.0)))
                .collect(),
        });
        opt_of.push((pos, index_only));
    }
    let colsel = |f: &str| ColSel::Given(index_sel(f).unwrap_or(1.0));

    // `set_plain_rel_pathlist`: the scans, each kept or not by `add_path`.
    // A pseudoconstant qual is evaluated once, at a sequential or bitmap
    // heap scan's startup (`cost_qual_eval_walker`'s `pseudoconstant`
    // RestrictInfo); an index scan charges none (RP-2138).
    let pseudo = analysed.gating_cost.unwrap_or(0.0);
    let common = |cost: (f64, f64), pathkeys: Vec<PathKey>| PathCommon {
        parent: relid_set(RELID),
        rows,
        startup_cost: cost.0,
        total_cost: cost.1,
        pathkeys,
        required_outer: 0,
    };
    let disabled = |on: bool, cost: (f64, f64)| {
        if on {
            cost
        } else {
            (cost.0 + DISABLE_COST, cost.1 + DISABLE_COST)
        }
    };
    let index_clauses = |ix: &costsize::Index| -> Vec<IndexClause> {
        clauses
            .iter()
            .enumerate()
            .filter_map(|(serial, c)| {
                let (f, q) = clausesel::index_qual(c)?;
                let col = ix.columns.iter().position(|x| x == f)?;
                ix.index_qual(f, &q).then_some(IndexClause {
                    rinfo: serial as u32,
                    indexcol: col,
                })
            })
            .collect()
    };
    let mut pathlist: Vec<Path> = Vec::new();
    // `set_plain_rel_pathlist`: the sequential scan.
    add_path(
        &mut pathlist,
        Path::SeqScan(common(
            disabled(
                settings.enable_seqscan,
                costsize::seq_scan_path_gated(&rel, &quals, pseudo),
            ),
            Vec::new(),
        )),
        consider_startup,
    );
    // `create_index_paths`: each index's plain (or index-only) scan over
    // its index quals.
    for (i, ix) in cost_indexes.iter().enumerate() {
        let cost = costsize::scan_paths(&rel, std::slice::from_ref(ix), &quals, &colsel, rows)
            .into_iter()
            .find_map(|(k, c)| matches!(k, costsize::ScanKind::Index(_)).then_some(c));
        let Some(cost) = cost else { continue };
        let (pos, index_only) = opt_of[i];
        let keys = index_keys(&rel_info, pos, ScanDirection::Forward);
        let path = Path::IndexScan {
            common: common(
                disabled(settings.enable_indexscan, cost),
                pathkeys_for(&info, &query_keys, &keys),
            ),
            index: pos,
            clauses: index_clauses(ix),
            direction: ScanDirection::Forward,
            index_only,
        };
        add_path(&mut pathlist, path, consider_startup);
    }
    // The bitmap paths: each index's over its index quals, and a BitmapOr
    // for each `OR` every arm of which an index serves
    // (`generate_bitmap_or_paths`); then the one Bitmap Heap Scan over
    // `choose_bitmap_and`'s pick of them all.
    let plain = |ix: &costsize::Index| costsize::Index {
        visible: 0.0,
        ..ix.clone()
    };
    let tuples = rel_info.tuples;
    let index_node = |pos: usize,
                      ix: &costsize::Index,
                      ix_quals: &[(String, Qual)],
                      cs: ColSel,
                      clause_serials: Vec<IndexClause>|
     -> Option<BitmapQual> {
        let (total, sel) = costsize::bitmap_index_scan(&rel, ix, ix_quals, cs)?;
        Some(BitmapQual::Index {
            index: pos,
            clauses: clause_serials,
            rows: costsize::clamp_row_est(sel * tuples),
            cost: total,
        })
    };
    let mut candidates: Vec<(costsize::BitmapPath, BitmapQual)> = Vec::new();
    for (i, ix) in cost_indexes.iter().enumerate() {
        let positions: Vec<usize> = quals
            .iter()
            .enumerate()
            .filter(|(_, (f, q))| ix.index_qual(f, q))
            .map(|(p, _)| p)
            .collect();
        let cs = colsel(&ix.field);
        let Some(path) = costsize::bitmap_index_path(&rel, &plain(ix), &quals, cs, rows, positions)
        else {
            continue;
        };
        let node = index_node(opt_of[i].0, &plain(ix), &quals, cs, index_clauses(ix))
            .ok_or_else(|| unmodelled("a bitmap index scan"))?;
        candidates.push((path, node));
    }
    for (pos, c) in clauses.iter().enumerate() {
        let WhereClause::Or(arms) = c else { continue };
        let served = |arm: &Vec<WhereClause>| {
            arm.iter().any(|c| {
                clausesel::index_qual(c).is_some_and(|(f, _)| {
                    cost_indexes
                        .iter()
                        .any(|ix| ix.columns.iter().any(|x| x == f))
                })
            })
        };
        if !arms.iter().all(served) {
            continue;
        }
        let mut chosen = Vec::with_capacity(arms.len());
        let mut nodes = Vec::with_capacity(arms.len());
        for arm in arms {
            if arm.iter().any(|c| matches!(c, WhereClause::Or(_))) {
                return Err(unmodelled("an OR inside an OR's arm"));
            }
            let mut paths: Vec<(costsize::BitmapPath, BitmapQual)> = Vec::new();
            for (i, ix) in cost_indexes.iter().enumerate() {
                // `build_paths_for_OR`: the arm's index quals on the
                // index's key columns, from its leading column on.
                let mut aquals: Vec<(String, Qual)> = Vec::new();
                let mut apos: Vec<usize> = Vec::new();
                for (j, item) in arm.iter().enumerate() {
                    if let Some((f, q)) = clausesel::index_qual(item) {
                        if ix.columns.iter().any(|x| x == f) {
                            aquals.push((f.to_string(), q));
                            apos.push(j);
                        }
                    }
                }
                if !aquals.iter().any(|(f, _)| *f == ix.field) {
                    continue;
                }
                let lead_sel = selectivity_of(arm, at(&ix.field))
                    .ok_or_else(|| unmodelled("an OR arm's selectivity"))?;
                let later: Vec<(String, f64)> = ix.columns[1..]
                    .iter()
                    .filter(|f| aquals.iter().any(|(g, _)| g == *f))
                    .map(|f| Some((f.clone(), selectivity_of(arm, at(f))?)))
                    .collect::<Option<_>>()
                    .ok_or_else(|| unmodelled("an OR arm's selectivity"))?;
                let aix = costsize::Index { later, ..plain(ix) };
                let cs = ColSel::Given(lead_sel);
                let Some(path) = costsize::bitmap_index_path(&rel, &aix, &aquals, cs, rows, apos)
                else {
                    continue;
                };
                let node = index_node(
                    opt_of[i].0,
                    &aix,
                    &aquals,
                    cs,
                    vec![IndexClause {
                        rinfo: pos as u32,
                        indexcol: 0,
                    }],
                )
                .ok_or_else(|| unmodelled("a bitmap index scan"))?;
                paths.push((path, node));
            }
            let only: Vec<costsize::BitmapPath> = paths.iter().map(|(p, _)| p.clone()).collect();
            let pick = costsize::choose_bitmap_and(&rel, &only, &quals)
                .ok_or_else(|| unmodelled("an OR arm's bitmap"))?;
            let node = paths
                .iter()
                .find(|(p, _)| *p == pick)
                .map(|(_, n)| n.clone())
                .ok_or_else(|| unmodelled("a BitmapAnd in an OR arm"))?;
            chosen.push(pick);
            nodes.push(node);
        }
        let or = costsize::bitmap_or_path(&chosen, pos);
        let node = BitmapQual::Or {
            inputs: nodes,
            rows: costsize::clamp_row_est(or.selectivity * tuples),
            cost: or.cost,
        };
        candidates.push((or, node));
    }
    if !candidates.is_empty() {
        let only: Vec<costsize::BitmapPath> = candidates.iter().map(|(p, _)| p.clone()).collect();
        let pick = costsize::choose_bitmap_and(&rel, &only, &quals)
            .ok_or_else(|| unmodelled("the bitmap paths' choice"))?;
        let bitmap = candidates
            .iter()
            .find(|(p, _)| *p == pick)
            .map(|(_, n)| n.clone())
            .ok_or_else(|| unmodelled("a BitmapAnd"))?;
        let cost = costsize::bitmap_heap_gated(&rel, &pick, &quals, pseudo);
        add_path(
            &mut pathlist,
            Path::BitmapHeapScan {
                common: common(disabled(settings.enable_bitmapscan, cost), Vec::new()),
                bitmap,
            },
            consider_startup,
        );
    }
    // An index whose order is the ORDER BY's, read forwards or backwards
    // (`build_index_paths`' useful pathkeys), whether or not a qual
    // restricts it.
    if !query_keys.is_empty() {
        for (i, ix) in cost_indexes.iter().enumerate() {
            let (pos, index_only) = opt_of[i];
            if rel_info.indexes[pos].kind != IndexKind::Btree {
                continue;
            }
            for direction in [ScanDirection::Forward, ScanDirection::Backward] {
                let keys = index_keys(&rel_info, pos, direction);
                if !prefix_of(&query_keys, &keys) {
                    continue;
                }
                let cost = costsize::ordered_index_scan_with(&rel, ix, &quals, colsel(&ix.field));
                if !cost.1.is_finite() {
                    continue;
                }
                let path = Path::IndexScan {
                    common: common(
                        disabled(settings.enable_indexscan, cost),
                        pathkeys_for(&info, &query_keys, &keys),
                    ),
                    index: pos,
                    clauses: index_clauses(ix),
                    direction,
                    index_only,
                };
                add_path(&mut pathlist, path, consider_startup);
            }
        }
    }
    let cheapest_total = cheapest(&pathlist).ok_or_else(|| unmodelled("a scan path"))?;

    // `create_ordered_paths`.
    // The target list's width: each selected column, and once each ORDER
    // BY column the list does not select, its resjunk entry, which stays
    // even when a WHERE fixes the key and no Sort reads it. A key that is
    // an entry of its own over a selected column (`OrderKey::junk`) is one
    // more (RP-1971).
    let mut resjunk: Vec<&str> = Vec::new();
    for k in &select.order {
        let f = k.field.as_str();
        if k.junk || (!select.columns.iter().any(|(_, g)| g == f) && !resjunk.contains(&f)) {
            resjunk.push(f);
        }
    }
    let width: i64 = select
        .columns
        .iter()
        .map(|(_, f)| f.as_str())
        .chain(resjunk)
        .filter_map(|f| column(f).map(|c| c.avg_width))
        .sum();
    let mut ordered: Vec<Path> = Vec::new();
    if info.query_pathkeys.is_empty() {
        ordered = pathlist.clone();
    } else {
        for (i, path) in pathlist.iter().enumerate() {
            if contained_in(&info.query_pathkeys, &path.common().pathkeys) {
                add_path(&mut ordered, path.clone(), consider_startup);
            } else if i == cheapest_total {
                let input = path.common();
                let sort = crate::joincost::cost_sort_with(
                    input.total_cost,
                    input.rows,
                    width,
                    info.limit_tuples,
                    if settings.enable_sort {
                        0.0
                    } else {
                        DISABLE_COST
                    },
                    settings.work_mem_kb as f64 * 1024.0,
                );
                let sorted = Path::Sort {
                    common: PathCommon {
                        startup_cost: sort.0,
                        total_cost: sort.1,
                        pathkeys: info.query_pathkeys.clone(),
                        ..input.clone()
                    },
                    input: Box::new(path.clone()),
                };
                add_path(&mut ordered, sorted, consider_startup);
            }
        }
    }

    // `create_limit_path` over each when `limit_needed` (a LIMIT, or an
    // OFFSET other than 0), then the cheapest in total.
    let limit_needed = limit.is_some() || select.offset > 0;
    let mut finals: Vec<Path> = Vec::new();
    for path in ordered {
        let path = match limit_needed.then(|| limit.unwrap_or(f64::INFINITY)) {
            Some(count) => {
                let c = path.common().clone();
                let (startup, total, out) = crate::joincost::limit_adjusted(
                    (c.startup_cost, c.total_cost),
                    c.rows,
                    count,
                    offset,
                );
                Path::Limit {
                    common: PathCommon {
                        rows: out.max(1.0),
                        startup_cost: startup,
                        total_cost: total,
                        ..c
                    },
                    input: Box::new(path),
                    offset: select.offset,
                    count: select.limit,
                }
            }
            None => path,
        };
        finals.push(path);
    }
    let best = cheapest(&finals).ok_or_else(|| unmodelled("a final path"))?;
    let rel_opt = RelOptInfo {
        relid: RELID,
        table: table.to_string(),
        rows,
        width,
        pages: rel_info.pages,
        tuples: rel_info.tuples,
        allvisfrac: rel_info.allvisfrac,
        indexes: rel_info.indexes.clone(),
        baserestrictinfo: (0..info.quals.len() as u32).collect(),
        pathlist: pathlist.clone(),
        cheapest_total: Some(cheapest_total),
        ..RelOptInfo::default()
    };
    let plan = create_plan(&finals[best], &rel_opt, &info, width);
    info.rels[RELID] = Some(rel_opt);
    Ok(Planned { info, plan })
}

/// Every column a clause names, at any depth, in first-seen order.
fn fields_of(items: &[WhereClause], out: &mut Vec<String>) {
    for item in items {
        match item {
            WhereClause::Cmp(f, ..)
            | WhereClause::In(f, _)
            | WhereClause::NotIn(f, _)
            | WhereClause::Null(f, _)
            | WhereClause::Param(f, ..)
            | WhereClause::Pattern(f, ..)
            | WhereClause::ScalarArray(f, ..)
            | WhereClause::BoolVar(f, _)
            | WhereClause::BoolTest(f, _)
            | WhereClause::Distinct(f, ..)
            | WhereClause::RowCompare(f, ..)
            | WhereClause::Coerced(f, ..)
            | WhereClause::CoercedIn(f, ..)
            | WhereClause::Matching(f, ..) => {
                if !out.contains(f) {
                    out.push(f.clone());
                }
            }
            WhereClause::Or(arms) => arms.iter().for_each(|a| fields_of(a, out)),
            WhereClause::Collated(inner, ..) => {
                fields_of(std::slice::from_ref(inner.as_ref()), out)
            }
        }
    }
}

/// The first columns of the orderings of rows among the clauses, at any
/// depth.
fn row_compare_fields(items: &[WhereClause], out: &mut Vec<String>) {
    for item in items {
        match item {
            WhereClause::RowCompare(f, ..) => out.push(f.clone()),
            WhereClause::Or(arms) => arms.iter().for_each(|a| row_compare_fields(a, out)),
            _ => {}
        }
    }
}

/// The fields of the boolean columns the clauses test alone, at any depth.
fn boolean_fields(items: &[WhereClause], out: &mut Vec<String>) {
    for item in items {
        match item {
            WhereClause::BoolVar(f, _) | WhereClause::BoolTest(f, _) => out.push(f.clone()),
            WhereClause::Or(arms) => arms.iter().for_each(|a| boolean_fields(a, out)),
            _ => {}
        }
    }
}

/// `btcostestimate`'s `indexCorrelation` source: the leading column's
/// ANALYZE correlation where it was measured in the column's own order, 0
/// where none was stored, `None` where it is not known.
fn correlation_of(rel: &RelationInfo, field: &str) -> Option<f64> {
    let c = rel.columns.iter().find(|c| c.field == field)?;
    let in_order = c.facts.numeric
        || c.facts.ordered
        || c.facts.boolean
        || c.slots.as_ref().is_some_and(|s| s.sorted);
    match (&c.stats, &c.slots) {
        (None, _) => Some(0.0),
        (Some(_), Some(s)) => match s.correlation {
            None => Some(0.0),
            Some(v) if in_order => Some(f64::from(v)),
            Some(_) => None,
        },
        (Some(_), None) => None,
    }
}

/// The order an index scan returns its rows in (`build_index_pathkeys`).
fn index_keys(rel: &RelationInfo, index: usize, direction: ScanDirection) -> Vec<SortKey> {
    let backward = direction == ScanDirection::Backward;
    rel.indexes[index]
        .columns
        .iter()
        .map(|c| SortKey {
            field: c.field.clone(),
            descending: c.descending != backward,
            nulls_first: c.nulls_first != backward,
        })
        .collect()
}

/// `wanted` is a prefix of `have`.
fn prefix_of(wanted: &[SortKey], have: &[SortKey]) -> bool {
    wanted.len() <= have.len() && wanted.iter().zip(have).all(|(w, h)| w == h)
}

/// The pathkeys of an index order, as far as they are useful to the
/// ORDER BY (`truncate_useless_pathkeys`): the query's own where the index
/// order starts with them, none otherwise.
fn pathkeys_for(info: &PlannerInfo, query: &[SortKey], have: &[SortKey]) -> Vec<PathKey> {
    if !query.is_empty() && prefix_of(query, have) {
        info.query_pathkeys.clone()
    } else {
        Vec::new()
    }
}

/// `pathkeys_contained_in(wanted, have)`.
fn contained_in(wanted: &[PathKey], have: &[PathKey]) -> bool {
    wanted.len() <= have.len() && wanted.iter().zip(have).all(|(w, h)| w == h)
}

/// `compare_path_costs_fuzzily`'s answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Costs {
    Equal,
    Better1,
    Better2,
    Different,
}

fn compare_costs_fuzzily(p1: &PathCommon, p2: &PathCommon, fuzz: f64, startup: bool) -> Costs {
    if p1.total_cost > p2.total_cost * fuzz {
        if startup && p2.startup_cost > p1.startup_cost * fuzz {
            return Costs::Different;
        }
        return Costs::Better2;
    }
    if p2.total_cost > p1.total_cost * fuzz {
        if startup && p1.startup_cost > p2.startup_cost * fuzz {
            return Costs::Different;
        }
        return Costs::Better1;
    }
    if p1.startup_cost > p2.startup_cost * fuzz {
        return Costs::Better2;
    }
    if p2.startup_cost > p1.startup_cost * fuzz {
        return Costs::Better1;
    }
    Costs::Equal
}

/// `compare_pathkeys`: `Better1` when `k1` is the longer of two orders
/// one contains.
fn compare_pathkeys(k1: &[PathKey], k2: &[PathKey]) -> Costs {
    let n = k1.len().min(k2.len());
    if k1[..n] != k2[..n] {
        return Costs::Different;
    }
    match k1.len().cmp(&k2.len()) {
        std::cmp::Ordering::Equal => Costs::Equal,
        std::cmp::Ordering::Greater => Costs::Better1,
        std::cmp::Ordering::Less => Costs::Better2,
    }
}

/// `add_path`: keep `new` unless a path already kept is as cheap (within
/// the fuzz), as well ordered and returns as few rows; drop each kept path
/// `new` beats so. The list stays in order of total cost.
pub(crate) fn add_path(list: &mut Vec<Path>, new: Path, consider_startup: bool) {
    let mut accept = true;
    let mut i = 0;
    while i < list.len() {
        let (n, o) = (new.common(), list[i].common());
        let mut remove = false;
        let keys = compare_pathkeys(&n.pathkeys, &o.pathkeys);
        if keys != Costs::Different {
            match compare_costs_fuzzily(n, o, STD_FUZZ_FACTOR, consider_startup) {
                Costs::Equal => {
                    if keys == Costs::Better1 {
                        remove = true;
                    } else if keys == Costs::Better2 {
                        accept = false;
                    } else if n.rows < o.rows {
                        remove = true;
                    } else if n.rows > o.rows {
                        accept = false;
                    } else if compare_costs_fuzzily(n, o, 1.000_000_000_1, consider_startup)
                        == Costs::Better1
                    {
                        remove = true;
                    } else {
                        accept = false;
                    }
                }
                Costs::Better1 => {
                    if keys != Costs::Better2 && n.rows <= o.rows {
                        remove = true;
                    }
                }
                Costs::Better2 => {
                    if keys != Costs::Better1 && n.rows >= o.rows {
                        accept = false;
                    }
                }
                Costs::Different => {}
            }
        }
        if remove {
            list.remove(i);
        } else {
            i += 1;
        }
        if !accept {
            return;
        }
    }
    let at = list
        .iter()
        .position(|p| new.common().total_cost < p.common().total_cost)
        .unwrap_or(list.len());
    list.insert(at, new);
}

/// `set_cheapest`'s cheapest total: by total cost, a tie to the cheaper
/// startup (`compare_path_costs(TOTAL_COST)`).
fn cheapest(list: &[Path]) -> Option<usize> {
    let mut best: Option<usize> = None;
    for (i, p) in list.iter().enumerate() {
        let c = p.common();
        let better = best.is_none_or(|b| {
            let bc = list[b].common();
            c.total_cost < bc.total_cost
                || (c.total_cost == bc.total_cost && c.startup_cost < bc.startup_cost)
        });
        if better {
            best = Some(i);
        }
    }
    best
}

/// The quals a bitmap tree's index scans use, by serial.
fn bitmap_serials(b: &BitmapQual) -> Vec<u32> {
    let mut out: Vec<u32> = Vec::new();
    match b {
        BitmapQual::Index { clauses, .. } => out.extend(clauses.iter().map(|c| c.rinfo)),
        BitmapQual::And { inputs, .. } | BitmapQual::Or { inputs, .. } => {
            for i in inputs {
                out.extend(bitmap_serials(i));
            }
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// `create_bitmap_subplan`.
fn bitmap_plan(b: &BitmapQual) -> Plan {
    let node = |cost: f64, rows: f64| PlanCosts {
        startup: if matches!(b, BitmapQual::Index { .. }) {
            0.0
        } else {
            cost
        },
        total: cost,
        rows,
        width: 0,
    };
    match b {
        BitmapQual::Index {
            index,
            clauses,
            rows,
            cost,
        } => Plan::BitmapIndexScan {
            costs: node(*cost, *rows),
            index: *index,
            index_cond: clauses.iter().map(|c| c.rinfo).collect(),
        },
        BitmapQual::And { inputs, rows, cost } => Plan::BitmapAnd {
            costs: node(*cost, *rows),
            inputs: inputs.iter().map(bitmap_plan).collect(),
        },
        BitmapQual::Or { inputs, rows, cost } => Plan::BitmapOr {
            costs: node(*cost, *rows),
            inputs: inputs.iter().map(bitmap_plan).collect(),
        },
    }
}

/// `create_plan`: the plan node of each path, its quals split between the
/// index's conditions and the filter.
fn create_plan(path: &Path, rel: &RelOptInfo, info: &PlannerInfo, width: i64) -> Plan {
    let costs = |c: &PathCommon| PlanCosts {
        startup: c.startup_cost,
        total: c.total_cost,
        rows: c.rows,
        width,
    };
    let all: Vec<u32> = rel.baserestrictinfo.clone();
    let rest =
        |used: &[u32]| -> Vec<u32> { all.iter().copied().filter(|s| !used.contains(s)).collect() };
    let plan = match path {
        Path::SeqScan(c) => Plan::SeqScan {
            costs: costs(c),
            relid: rel.relid,
            filter: all.clone(),
        },
        Path::IndexScan {
            common,
            index,
            clauses,
            direction,
            index_only,
        } => {
            let used: Vec<u32> = clauses.iter().map(|c| c.rinfo).collect();
            Plan::IndexScan {
                costs: costs(common),
                relid: rel.relid,
                index: *index,
                index_cond: used.clone(),
                filter: rest(&used),
                direction: *direction,
                index_only: *index_only,
            }
        }
        Path::BitmapHeapScan { common, bitmap } => {
            let used = bitmap_serials(bitmap);
            Plan::BitmapHeapScan {
                costs: costs(common),
                relid: rel.relid,
                recheck: used.clone(),
                filter: rest(&used),
                bitmap: Box::new(bitmap_plan(bitmap)),
            }
        }
        Path::Sort { common, input } => Plan::Sort {
            costs: costs(common),
            keys: info.query_pathkeys.clone(),
            input: Box::new(create_plan(input, rel, info, width)),
        },
        Path::IncrementalSort {
            common,
            input,
            presorted,
        } => Plan::IncrementalSort {
            costs: costs(common),
            keys: info.query_pathkeys.clone(),
            presorted: *presorted,
            input: Box::new(create_plan(input, rel, info, width)),
        },
        Path::Limit {
            common,
            input,
            offset,
            count,
        } => Plan::Limit {
            costs: costs(common),
            offset: *offset,
            count: *count,
            input: Box::new(create_plan(input, rel, info, width)),
        },
        Path::Result {
            common,
            one_time_false: _,
        } => Plan::Result {
            costs: costs(common),
            one_time_filter: Vec::new(),
            one_time_false: false,
            input: None,
        },
    };
    // `create_gating_plan`: a scan under a pseudoconstant is gated by a
    // Result with the scan's own costs and size.
    match path {
        Path::SeqScan(_) | Path::IndexScan { .. } | Path::BitmapHeapScan { .. }
            if info.one_time_false || info.gated =>
        {
            let costs = match &plan {
                Plan::SeqScan { costs, .. }
                | Plan::IndexScan { costs, .. }
                | Plan::BitmapHeapScan { costs, .. } => *costs,
                _ => unreachable!("a scan path makes a scan plan"),
            };
            Plan::Result {
                costs,
                one_time_filter: Vec::new(),
                one_time_false: info.one_time_false,
                input: Some(Box::new(plan)),
            }
        }
        _ => plan,
    }
}

impl Planned {
    /// The one relation the plan scans.
    pub fn rel(&self) -> Option<&RelOptInfo> {
        self.info.rels.get(RELID).and_then(Option::as_ref)
    }

    /// The name of the relation's `i`th index (`IndexScan::index`).
    pub fn index_name(&self, i: usize) -> Option<&str> {
        self.rel()?.indexes.get(i).map(|ix| ix.name.as_str())
    }

    /// The top plan node's estimates.
    pub fn plan_costs(&self) -> PlanCosts {
        match &self.plan {
            Plan::SeqScan { costs, .. }
            | Plan::IndexScan { costs, .. }
            | Plan::BitmapHeapScan { costs, .. }
            | Plan::BitmapIndexScan { costs, .. }
            | Plan::BitmapAnd { costs, .. }
            | Plan::BitmapOr { costs, .. }
            | Plan::Sort { costs, .. }
            | Plan::IncrementalSort { costs, .. }
            | Plan::Limit { costs, .. }
            | Plan::Result { costs, .. } => *costs,
        }
    }

    /// The plan as EXPLAIN's node lines draw it, without the quals: each
    /// node's name, its relation or index, and `(cost=s..t rows=r
    /// width=w)`, a child indented under its parent with `->`. The
    /// relation is named as `ExplainTargetRel` names it: bare, or
    /// schema-qualified under VERBOSE, then its alias where it has one
    /// that is not its name.
    pub fn summary(&self, verbose: bool, alias: Option<&str>) -> String {
        let rel = self.info.rels.get(RELID).and_then(Option::as_ref);
        let stored = rel.map_or("?", |r| r.table.as_str());
        let relname = stored.rsplit('.').next().unwrap_or(stored);
        let mut table = if verbose {
            if stored.contains('.') {
                stored.to_string()
            } else {
                format!("public.{stored}")
            }
        } else {
            relname.to_string()
        };
        if let Some(a) = alias.filter(|a| *a != relname) {
            table.push(' ');
            table.push_str(a);
        }
        let mut out = String::new();
        draw(&self.plan, rel, &table, 0, &mut out);
        out
    }
}

fn draw(plan: &Plan, rel: Option<&RelOptInfo>, table: &str, depth: usize, out: &mut String) {
    let index_name = |i: usize| {
        rel.and_then(|r| r.indexes.get(i))
            .map_or("?", |ix| ix.name.as_str())
    };
    let (label, costs, children): (String, &PlanCosts, Vec<&Plan>) = match plan {
        Plan::SeqScan { costs, .. } => (format!("Seq Scan on {table}"), costs, vec![]),
        Plan::IndexScan {
            costs,
            index,
            direction,
            index_only,
            ..
        } => {
            let kind = if *index_only {
                "Index Only Scan"
            } else {
                "Index Scan"
            };
            let back = if *direction == ScanDirection::Backward {
                " Backward"
            } else {
                ""
            };
            (
                format!("{kind}{back} using {} on {table}", index_name(*index)),
                costs,
                vec![],
            )
        }
        Plan::BitmapHeapScan { costs, bitmap, .. } => (
            format!("Bitmap Heap Scan on {table}"),
            costs,
            vec![bitmap.as_ref()],
        ),
        Plan::BitmapIndexScan { costs, index, .. } => (
            format!("Bitmap Index Scan on {}", index_name(*index)),
            costs,
            vec![],
        ),
        Plan::BitmapAnd { costs, inputs } => ("BitmapAnd".into(), costs, inputs.iter().collect()),
        Plan::BitmapOr { costs, inputs } => ("BitmapOr".into(), costs, inputs.iter().collect()),
        Plan::Sort { costs, input, .. } => ("Sort".into(), costs, vec![input.as_ref()]),
        Plan::IncrementalSort { costs, input, .. } => {
            ("Incremental Sort".into(), costs, vec![input.as_ref()])
        }
        Plan::Limit { costs, input, .. } => ("Limit".into(), costs, vec![input.as_ref()]),
        Plan::Result { costs, input, .. } => (
            "Result".into(),
            costs,
            input.iter().map(|p| p.as_ref()).collect(),
        ),
    };
    if depth > 0 {
        out.push_str(&" ".repeat(depth * 6 - 4));
        out.push_str("->  ");
    }
    out.push_str(&format!(
        "{label}  (cost={:.2}..{:.2} rows={} width={})\n",
        // `+ 0.0` prints a negative zero (an empty sum's) as PostgreSQL's 0.
        costs.startup + 0.0,
        costs.total + 0.0,
        costs.rows as i64,
        costs.width
    ));
    for c in children {
        draw(c, rel, table, depth + 1, out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::optimizer::plancat::{
        ColumnFacts, ColumnInfo, IndexColumn, IndexOptInfo, PlannerSettings,
    };
    use crate::{Distinct, OrderKey};
    use bson::{doc, Document};

    /// `e (a int, b text)` never analysed: `estimate_rel_size`'s 10 pages
    /// at its 36-byte rows' density, 1270 tuples, as PostgreSQL 15 plans
    /// `select * from e` (`Seq Scan on e (cost=0.00..22.70 rows=1270
    /// width=36)`).
    struct Never {
        indexes: Vec<IndexOptInfo>,
        settings: PlannerSettings,
    }

    impl Never {
        fn new() -> Self {
            Never {
                indexes: Vec::new(),
                settings: PlannerSettings::default(),
            }
        }
    }

    impl PlannerCatalog for Never {
        fn relation_info(&self, _table: &str) -> Result<RelationInfo, Decline> {
            let column = |field: &str, pg_type: &str, avg_width: i64, numeric: bool| ColumnInfo {
                field: field.into(),
                pg_type: pg_type.into(),
                avg_width,
                stats: None,
                slots: None,
                unique: false,
                facts: ColumnFacts {
                    numeric,
                    string: !numeric,
                    ..ColumnFacts::default()
                },
                collation: None,
                unmodelled: false,
            };
            Ok(RelationInfo {
                pages: 10.0,
                tuples: 1270.0,
                allvisfrac: 0.0,
                columns: vec![column("a", "int4", 4, true), column("b", "text", 32, false)],
                indexes: self.indexes.clone(),
            })
        }
        fn actual_range(&self, _table: &str, _field: &str) -> Option<(Vec<u8>, Vec<u8>)> {
            None
        }
        fn settings(&self) -> PlannerSettings {
            self.settings
        }
        fn stats_key(&self, _pg_type: &str, value: &Bson) -> Option<Vec<u8>> {
            let mut out = Vec::new();
            doc! { "v": value.clone() }.to_writer(&mut out).ok()?;
            Some(out)
        }
        fn written_bound(&self, _: &str, _: &str, _: Op, _: &[u8]) -> Option<Vec<u8>> {
            None
        }
    }

    fn select(columns: &[&str], filter: Document, order: &[&str]) -> Select {
        Select {
            table: "e".into(),
            windows: vec![],
            sub: None,
            series: None,
            join: None,
            columns: columns
                .iter()
                .map(|c| (c.to_string(), c.to_string()))
                .collect(),
            casts: vec![None; columns.len()],
            filter,
            residual: None,
            order: order
                .iter()
                .map(|f| OrderKey {
                    junk: false,
                    field: f.to_string(),
                    ascending: true,
                    nulls: Nulls::Last,
                    jsonb: false,
                    bpchar: false,
                    expr: None,
                })
                .collect(),
            limit: None,
            offset: 0,
            with_ties: false,
            distinct: Distinct::None,
            lock: None,
            lock_clauses: vec![],
            sort_input: vec![],
            order_targets: vec![],
            junk_keys: vec![],
        }
    }

    fn no_pattern() -> impl Fn(&str, &str, bool, bool) -> Option<(String, bool, bool)> {
        |_: &str, _: &str, _: bool, _: bool| None
    }

    fn plan(s: &Select, analysed: Analysed<'_>, catalog: &Never) -> Planned {
        plan_select(s, analysed, catalog, &no_pattern()).expect("planned")
    }

    fn lines(p: &Planned) -> Vec<String> {
        p.summary(false, None).lines().map(str::to_string).collect()
    }

    #[test]
    fn an_offset_alone_is_a_limit_over_the_scan() {
        // `adjust_limit_rows_costs` with no count: the offset's share of the
        // run is startup, and the rows past it are returned.
        let mut s = select(&["a", "b"], doc! {}, &[]);
        s.offset = 990;
        let p = plan(&s, Analysed::default(), &Never::new());
        assert_eq!(
            lines(&p),
            [
                "Limit  (cost=17.70..22.70 rows=280 width=36)",
                "  ->  Seq Scan on e  (cost=0.00..22.70 rows=1270 width=36)",
            ]
        );
    }

    #[test]
    fn an_order_by_column_not_selected_is_in_the_width() {
        // Its resjunk target entry: `a` (4) and `b` (32).
        let s = select(&["a"], doc! {}, &["b"]);
        let p = plan(&s, Analysed::default(), &Never::new());
        assert!(lines(&p).iter().all(|l| l.ends_with("width=36)")), "{p:?}");
        // Even when an `= constant` fixes the key and no Sort reads it.
        let s = select(&["a"], doc! { "b": "v1" }, &["b"]);
        let p = plan(&s, Analysed::default(), &Never::new());
        assert_eq!(lines(&p).len(), 1);
        assert!(lines(&p)[0].starts_with("Seq Scan on e "));
        assert!(lines(&p)[0].ends_with("width=36)"));
    }

    #[test]
    fn a_false_pseudoconstant_gates_the_scan_with_its_costs() {
        let s = select(&["a", "b"], doc! { "a": 1 }, &[]);
        let gated = plan(
            &s,
            Analysed {
                one_time_false: 1,
                gating_cost: None,
                ..Analysed::default()
            },
            &Never::new(),
        );
        let l = lines(&gated);
        assert_eq!(l.len(), 2);
        let scan = l[1].trim_start().trim_start_matches("->  ");
        assert!(scan.starts_with("Seq Scan on e  (cost=0.00..25.88 rows=1 "));
        assert_eq!(l[0], scan.replacen("Seq Scan on e", "Result", 1));
    }

    #[test]
    fn a_dummy_relation_is_declined() {
        let s = select(&["a"], doc! {}, &[]);
        let analysed = Analysed {
            dummy_relation: true,
            ..Analysed::default()
        };
        assert!(matches!(
            plan_select(&s, analysed, &Never::new(), &no_pattern()),
            Err(Decline::Unmodelled(_))
        ));
    }

    #[test]
    fn an_in_lists_nulls_are_costed() {
        // `a in (1, null, 3)`: 3 elements at half an operator each.
        let s = select(&["a", "b"], doc! { "a": { "$in": [1, 3] } }, &[]);
        let without = plan(&s, Analysed::default(), &Never::new());
        assert!(lines(&without)[0].contains("cost=0.00..25.88 "));
        let in_lengths = [("a".to_string(), 3)];
        let with = plan(
            &s,
            Analysed {
                in_lengths: &in_lengths,
                ..Analysed::default()
            },
            &Never::new(),
        );
        assert!(lines(&with)[0].contains("cost=0.00..27.46 "), "{with:?}");
    }

    fn expr(text: &str, op: Op, operators: u32) -> crate::ExprQual {
        crate::ExprQual {
            expr: text.into(),
            op,
            operators,
            fields: vec!["a".into()],
            pattern: None,
            no_constant: false,
            clause: None,
        }
    }

    #[test]
    fn an_expression_clause_takes_its_estimators_default() {
        // `(a)::numeric = 5.0`: no statistics for the cast (`eqsel`'s
        // 0.005), its two operators charged per row: 22.70 + 1270 x 0.005.
        let mut s = select(&["a"], doc! {}, &[]);
        s.residual = Some(crate::ColumnExpr::Const {
            value: Bson::Boolean(true),
            result_type: "boolean".into(),
        });
        let exprs = [expr("(a)::numeric", Op::Eq, 2)];
        let p = plan(
            &s,
            Analysed {
                expr_quals: Some(&exprs),
                ..Analysed::default()
            },
            &Never::new(),
        );
        assert!(lines(&p)[0].contains("cost=0.00..29.05 rows=6 "), "{p:?}");
        // Two bounds on one expression are a range
        // (`DEFAULT_RANGE_INEQ_SEL`), beside a column's own clause.
        let mut s = select(&["a"], doc! { "b": "x" }, &[]);
        s.residual = Some(crate::ColumnExpr::Const {
            value: Bson::Boolean(true),
            result_type: "boolean".into(),
        });
        let exprs = [
            expr("(a)::numeric", Op::Gt, 2),
            expr("(a)::numeric", Op::Lt, 2),
        ];
        let p = plan(
            &s,
            Analysed {
                expr_quals: Some(&exprs),
                ..Analysed::default()
            },
            &Never::new(),
        );
        // 1270 x 0.005 (`b = 'x'`) x 0.005: one row.
        assert!(lines(&p)[0].contains("rows=1 "), "{p:?}");
    }

    #[test]
    fn a_column_cast_to_its_constants_type_is_an_expression() {
        // `a = 5.0` (RP-1769) lowers to the column's comparison with a
        // decimal, but PostgreSQL compares `(a)::numeric = 5.0`: no
        // statistics, the cast and `numeric_eq` per row (22.70 + 1270 x
        // 0.005), no index on `a` taking it, and no equivalence class
        // fixing `a`, so an ORDER BY of it keeps its Sort.
        let five = || Bson::Decimal128("5.0".parse().expect("literal"));
        let mut catalog = Never::new();
        catalog.indexes.push(IndexOptInfo {
            name: "e_a".into(),
            kind: IndexKind::Btree,
            columns: vec![IndexColumn {
                field: "a".into(),
                descending: false,
                nulls_first: false,
            }],
            include: vec![],
            unique: false,
            pages: 5.0,
            tuples: 1270.0,
            tree_height: 1,
            predicate: None,
        });
        let p = plan(
            &select(&["a"], doc! { "a": five() }, &[]),
            Analysed::default(),
            &catalog,
        );
        assert!(
            lines(&p)[0].starts_with("Seq Scan on e  (cost=0.00..29.05 rows=6 "),
            "{p:?}"
        );
        let p = plan(
            &select(&["a"], doc! { "a": five() }, &["a"]),
            Analysed::default(),
            &catalog,
        );
        assert!(lines(&p)[0].starts_with("Sort  "), "{p:?}");
        // Two bounds on the cast pair as a range (`DEFAULT_RANGE_INEQ_SEL`);
        // a float8 constant casts the integer column too.
        let range = doc! { "$and": [
            { "a": { "$gt": Bson::Decimal128("1.5".parse().expect("literal")) } },
            { "a": { "$lt": Bson::Decimal128("3.5".parse().expect("literal")) } },
        ] };
        let p = plan(&select(&["a"], range, &[]), Analysed::default(), &catalog);
        assert!(lines(&p)[0].contains("rows=6 "), "{p:?}");
        let p = plan(
            &select(&["a"], doc! { "a": 5.0 }, &[]),
            Analysed::default(),
            &catalog,
        );
        assert!(lines(&p)[0].contains("cost=0.00..29.05 rows=6 "), "{p:?}");
        // An integer constant is the column's own clause, which the index
        // takes.
        let p = plan(
            &select(&["a"], doc! { "a": 5 }, &[]),
            Analysed::default(),
            &catalog,
        );
        assert!(!lines(&p)[0].starts_with("Seq Scan"), "{p:?}");
    }

    #[test]
    fn a_sort_past_work_mem_is_external() {
        let s = select(&["a", "b"], doc! {}, &["b"]);
        let in_memory = plan(&s, Analysed::default(), &Never::new());
        let mut small = Never::new();
        small.settings.work_mem_kb = 64;
        let external = plan(&s, Analysed::default(), &small);
        let startup = |p: &Planned| p.plan_costs().startup;
        assert!(startup(&external) > startup(&in_memory));
        assert_eq!(
            format!("{:.2}", startup(&in_memory)),
            format!(
                "{:.2}",
                crate::joincost::cost_sort(22.70, 1270.0, 36, None).0
            )
        );
    }

    #[test]
    fn a_partial_index_declines_the_table() {
        let mut catalog = Never::new();
        catalog.indexes.push(IndexOptInfo {
            name: "e_part".into(),
            kind: IndexKind::Btree,
            columns: vec![IndexColumn {
                field: "a".into(),
                descending: false,
                nulls_first: false,
            }],
            include: vec![],
            unique: false,
            pages: 2.0,
            tuples: 100.0,
            tree_height: 0,
            predicate: Some("b = 'v1'".into()),
        });
        let s = select(&["a"], doc! { "b": "v1" }, &[]);
        assert!(matches!(
            plan_select(&s, Analysed::default(), &catalog, &no_pattern()),
            Err(Decline::UnsupportedIndex(_))
        ));
    }

    #[test]
    fn the_relation_is_named_as_explain_names_it() {
        let s = select(&["a"], doc! {}, &[]);
        let p = plan(&s, Analysed::default(), &Never::new());
        let first = |p: &Planned, verbose, alias| {
            p.summary(verbose, alias)
                .lines()
                .next()
                .unwrap()
                .to_string()
        };
        assert!(first(&p, false, None).starts_with("Seq Scan on e  "));
        assert!(first(&p, true, None).starts_with("Seq Scan on public.e  "));
        assert!(first(&p, false, Some("x")).starts_with("Seq Scan on e x  "));
        assert!(first(&p, true, Some("x")).starts_with("Seq Scan on public.e x  "));
        assert!(first(&p, false, Some("e")).starts_with("Seq Scan on e  "));
        // A temporary table, or one in another schema on the search path, is
        // named bare and qualified under VERBOSE.
        let mut t = select(&["a"], doc! {}, &[]);
        t.table = "pg_temp_3.e".into();
        let p = plan(&t, Analysed::default(), &Never::new());
        assert!(first(&p, false, None).starts_with("Seq Scan on e  "));
        assert!(first(&p, true, None).starts_with("Seq Scan on pg_temp_3.e  "));
    }
}
