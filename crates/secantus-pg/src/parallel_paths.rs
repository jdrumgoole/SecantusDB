//! Parallel query's partial paths for the EXPLAIN of a two-table join
//! (RP-1706).
//!
//! PostgreSQL gives a relation large enough to split among workers a
//! partial path beside its whole ones (`create_partial_paths`,
//! `compute_parallel_worker`), joins partial outer paths to inner ones
//! (`try_partial_hashjoin_path` and its merge and nested loop siblings,
//! kept by `add_partial_path`), and, once the join's own paths are final,
//! puts a Gather over the cheapest partial one (`generate_gather_paths`
//! from `apply_scanjoin_target_to_paths`), which `add_path` weighs against
//! the serial paths. This module holds that model's settings and arithmetic,
//! and the weighing one EXPLAIN runs: [`weigh`] opens it, the two-table
//! estimate offers what its partial paths come to ([`offer`]), and
//! [`WeighGuard::finish`] says which plan PostgreSQL keeps -- or that the
//! shape is one this model does not price, which leaves the join unpriced
//! rather than printed as the serial plan PostgreSQL would not choose.

use std::cell::RefCell;

use crate::scan_estimate::Estimate;

/// `STD_FUZZ_FACTOR` (`pathnode.c`).
const FUZZ: f64 = 1.01;

/// The settings the partial paths read, at PostgreSQL 15's defaults where
/// the session set none.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ParallelGucs {
    /// `max_parallel_workers_per_gather`.
    pub(crate) max_workers: u32,
    /// `min_parallel_table_scan_size`, in 8 kB blocks.
    pub(crate) min_table_pages: f64,
    /// `parallel_setup_cost` and `parallel_tuple_cost`.
    pub(crate) setup_cost: f64,
    pub(crate) tuple_cost: f64,
    /// `parallel_leader_participation`.
    pub(crate) leader: bool,
    /// `enable_parallel_hash`.
    pub(crate) parallel_hash: bool,
}

impl Default for ParallelGucs {
    fn default() -> Self {
        ParallelGucs {
            max_workers: 2,
            min_table_pages: 1024.0,
            setup_cost: 1000.0,
            tuple_cost: 0.1,
            leader: true,
            parallel_hash: true,
        }
    }
}

impl ParallelGucs {
    /// `compute_parallel_worker` for a base relation's sequential scan of
    /// `pages` heap pages: its `parallel_workers` reloption where it has
    /// one, else one worker from `min_parallel_table_scan_size` on and one
    /// more each time the pages triple; never past
    /// `max_parallel_workers_per_gather`.
    pub(crate) fn workers(&self, pages: f64, reloption: Option<u32>) -> u32 {
        let workers = match reloption {
            Some(n) => n,
            None => {
                if pages < self.min_table_pages {
                    return 0;
                }
                let mut threshold = self.min_table_pages.max(1.0);
                let mut workers = 1;
                while pages >= threshold * 3.0 {
                    workers += 1;
                    threshold *= 3.0;
                    if threshold > f64::from(i32::MAX / 3) {
                        break;
                    }
                }
                workers
            }
        };
        workers.min(self.max_workers)
    }

    /// `get_parallel_divisor`: the workers, and the leader's share where it
    /// takes part -- 30% of its time lost to each worker it serves.
    pub(crate) fn divisor(&self, workers: u32) -> f64 {
        let mut divisor = f64::from(workers);
        if self.leader {
            let leader = 1.0 - 0.3 * f64::from(workers);
            if leader > 0.0 {
                divisor += leader;
            }
        }
        divisor
    }

    /// `cost_seqscan` of a partial path: the CPU of `serial`, a sequential
    /// scan of `pages` pages, shared among the participants -- the disk
    /// reads are not -- and each returning its share of the rows.
    pub(crate) fn partial_scan(&self, serial: Estimate, pages: f64, workers: u32) -> Estimate {
        let (startup, total, rows, width) = serial;
        let d = self.divisor(workers);
        let cpu = total - startup - pages;
        (
            startup,
            startup + pages + cpu / d,
            costsize_clamp(rows / d),
            width,
        )
    }

    /// `cost_gather` over a partial path costing `sub`, the relation's
    /// `rows` passed up from the workers.
    pub(crate) fn gather(&self, sub: (f64, f64), rows: f64) -> (f64, f64) {
        let startup = sub.0 + self.setup_cost;
        (startup, startup + (sub.1 - sub.0) + self.tuple_cost * rows)
    }
}

fn costsize_clamp(rows: f64) -> f64 {
    secantus_pgplan::costsize::clamp_row_est(rows)
}

/// What a join side's relation offers the weighing: nothing (`None`,
/// too small, a temporary table), a partial sequential scan over `pages`
/// pages by `workers` workers, a relation whose partial paths this model
/// does not know (`Unknown`: a subquery or a joined relation standing in
/// over a table that has one), or one that is parallel-restricted
/// (`Restricted`: a CTE Scan), which gives the join no partial path.
/// `NotWeighed` outside a weighing.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) enum PartialRel {
    #[default]
    NotWeighed,
    None,
    Some {
        pages: f64,
        workers: u32,
    },
    Unknown,
    Restricted,
}

/// The partial join path the Gather is over.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum PartialKind {
    /// A hash join, the inner hashed by every participant together
    /// (`parallel_hash`, a Parallel Hash of a partial path) or by each for
    /// itself (the inner's whole path).
    Hash {
        parallel_hash: bool,
    },
    Merge,
    Nest,
}

/// A partial join path and the Gather over it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ParallelJoin {
    pub(crate) kind: PartialKind,
    /// The right table is the outer side.
    pub(crate) b_outer: bool,
    /// The outer path's workers, which the join and the Gather take.
    pub(crate) workers: u32,
    /// The outer and inner paths' estimates.
    pub(crate) outer: Estimate,
    pub(crate) inner: Estimate,
    /// The join's `(startup, total, rows)`: one participant's rows.
    pub(crate) join: (f64, f64, f64),
    /// The Gather's `(startup, total)`.
    pub(crate) gather: (f64, f64),
}

/// What one estimate of the join found.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Offer {
    Priced(ParallelJoin),
    /// A partial path exists in a shape this model does not price.
    Unmodelled,
}

/// One partial path as `add_partial_path` compares them.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Partial<T> {
    pub(crate) cost: (f64, f64),
    /// It has pathkeys (a merge join's order); the others have none.
    pub(crate) keyed: bool,
    pub(crate) path: T,
}

/// `add_partial_path`: `new` displaces the paths it beats -- on total cost
/// beyond the fuzz factor, or as cheap with better pathkeys -- and is
/// rejected by one that beats it; the list stays in order of total cost.
pub(crate) fn add_partial_path<T>(list: &mut Vec<Partial<T>>, new: Partial<T>) {
    #[derive(PartialEq)]
    enum Keys {
        Equal,
        Better1,
        Better2,
    }
    let mut accept = true;
    let mut insert_at = 0;
    let mut i = 0;
    while i < list.len() {
        let old = &list[i];
        let keys = match (new.keyed, old.keyed) {
            (true, false) => Keys::Better1,
            (false, true) => Keys::Better2,
            _ => Keys::Equal,
        };
        let mut remove_old = false;
        if new.cost.1 > old.cost.1 * FUZZ {
            if keys != Keys::Better1 {
                accept = false;
            }
        } else if old.cost.1 > new.cost.1 * FUZZ {
            if keys != Keys::Better2 {
                remove_old = true;
            }
        } else if keys == Keys::Better1 {
            remove_old = true;
        } else if keys == Keys::Better2 {
            accept = false;
        } else if old.cost.1 > new.cost.1 * 1.000_000_000_1 {
            remove_old = true;
        } else {
            accept = false;
        }
        if remove_old {
            list.remove(i);
        } else {
            if new.cost.1 >= old.cost.1 {
                insert_at = i + 1;
            }
            i += 1;
        }
        if !accept {
            break;
        }
    }
    if accept {
        list.insert(insert_at, new);
    }
}

struct Weighing {
    gucs: ParallelGucs,
    offers: Vec<Offer>,
    /// A relation of the join has a partial path.
    partial_seen: bool,
}

thread_local! {
    static WEIGHING: RefCell<Option<Weighing>> = const { RefCell::new(None) };
}

/// The settings of the weighing running, if one is.
pub(crate) fn gucs() -> Option<ParallelGucs> {
    WEIGHING.with(|w| w.borrow().as_ref().map(|w| w.gucs))
}

/// Record what one estimate of the join found.
pub(crate) fn offer(o: Offer) {
    WEIGHING.with(|w| {
        if let Some(w) = w.borrow_mut().as_mut() {
            w.offers.push(o);
        }
    });
}

/// Note that a relation of the join has a partial path.
pub(crate) fn note_partial() {
    WEIGHING.with(|w| {
        if let Some(w) = w.borrow_mut().as_mut() {
            w.partial_seen = true;
        }
    });
}

/// The weighing of one EXPLAIN's join, closed by [`WeighGuard::finish`] or
/// dropped; a weighing it opened inside another is the other's again then.
pub(crate) struct WeighGuard {
    outer: Option<Option<Weighing>>,
}

/// Open the weighing of a join whose relations' partial paths
/// `partial_seen` says exist (where the caller knows them).
pub(crate) fn weigh(gucs: ParallelGucs, partial_seen: bool) -> WeighGuard {
    let outer = WEIGHING.with(|w| {
        w.borrow_mut().replace(Weighing {
            gucs,
            offers: Vec::new(),
            partial_seen,
        })
    });
    WeighGuard { outer: Some(outer) }
}

/// What the weighing found, before the Gather meets the serial plan.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Found {
    /// No relation has a partial path: the serial plan.
    Serial,
    /// The Gather over the cheapest partial path.
    Gather(ParallelJoin),
    /// Not priced.
    Unmodelled,
}

impl WeighGuard {
    /// Close the weighing.
    pub(crate) fn finish(mut self) -> Found {
        let w = self.restore();
        let Some(w) = w else {
            return Found::Unmodelled;
        };
        if w.offers.contains(&Offer::Unmodelled) {
            return Found::Unmodelled;
        }
        let mut priced = w.offers.iter().map(|o| match o {
            Offer::Priced(p) => *p,
            Offer::Unmodelled => unreachable!("checked above"),
        });
        match priced.next() {
            Some(first) if priced.all(|p| p == first) => Found::Gather(first),
            Some(_) => Found::Unmodelled,
            None if w.partial_seen => Found::Unmodelled,
            None => Found::Serial,
        }
    }

    fn restore(&mut self) -> Option<Weighing> {
        let outer = self.outer.take()?;
        WEIGHING.with(|w| std::mem::replace(&mut *w.borrow_mut(), outer))
    }
}

impl Drop for WeighGuard {
    fn drop(&mut self) {
        self.restore();
    }
}

/// `add_path` of the Gather `gather` into a joinrel whose cheapest serial
/// path totals `serial`: `Some(true)` where the Gather is the cheapest
/// path `set_cheapest` keeps, `Some(false)` where the serial path stays, and
/// `None` where the two come within the fuzz factor, which other serial
/// paths this model does not keep can decide.
pub(crate) fn gather_wins(gather: (f64, f64), serial: f64) -> Option<bool> {
    if serial > gather.1 * FUZZ {
        Some(true)
    } else if gather.1 > serial * FUZZ {
        Some(false)
    } else {
        None
    }
}

/// The two tables of `sel` where it joins two tables in a way PostgreSQL
/// 15 can give partial paths -- any but a FULL join -- and whether it is
/// the plain shape a winning Gather is drawn for: an inner join on one
/// equality of their columns, nothing else in its ON and its select list
/// their columns. In the narrow form (`sel.join`) or as joined rows.
fn join_tables(sel: &secantus_pgplan::Select) -> Option<([String; 2], bool)> {
    use secantus_pgplan::joins::{JoinKind, JoinNode};
    use secantus_pgplan::Statement;
    if let Some(j) = sel.join.as_deref() {
        let plain = !j.left_join
            && j.on.is_some()
            && j.exprs.iter().all(Option::is_none)
            && j.left_sub.is_none()
            && j.right_sub.is_none()
            && j.order.is_none()
            && sel.sub.is_none();
        let tables = [j.left.0.clone(), j.right.0.clone()];
        return (!tables.iter().any(String::is_empty)).then_some((tables, plain));
    }
    let Statement::JoinRows(j) = sel.sub.as_ref()?.plan.as_ref() else {
        return None;
    };
    let JoinNode::Join {
        kind,
        left,
        right,
        on_other,
        on_filters,
        equi,
        expr_keys,
        ..
    } = &j.tree
    else {
        return None;
    };
    if *kind == JoinKind::Full {
        return None;
    }
    let table = |n: &JoinNode| -> Option<String> {
        let JoinNode::Leaf { plan, .. } = n else {
            return None;
        };
        let Statement::Select(s) = plan.as_ref() else {
            return None;
        };
        (s.sub.is_none() && s.join.is_none() && s.series.is_none()).then(|| s.table.clone())
    };
    let tables = [table(left)?, table(right)?];
    let plain = *kind == JoinKind::Inner
        && !on_other
        && j.where_modelled
        && j.where_filters.is_empty()
        && on_filters.is_empty()
        && equi.len() == 1
        && expr_keys.is_empty();
    Some((tables, plain))
}

/// What a relation standing in for a join side offers: a partial path of
/// a base table is not that relation's.
pub(crate) fn stand_in_partial(p: PartialRel) -> PartialRel {
    match p {
        PartialRel::Some { .. } => PartialRel::Unknown,
        other => other,
    }
}

/// A CTE Scan side's: parallel-restricted, while a weighing runs.
pub(crate) fn restricted() -> PartialRel {
    if gucs().is_some() {
        PartialRel::Restricted
    } else {
        PartialRel::NotWeighed
    }
}

impl crate::PgHandler {
    /// The partial path of user table `table`'s sequential scan, while a
    /// weighing runs (`set_rel_consider_parallel`, `create_plain_partial_paths`):
    /// none for a temporary table, which only its own backend can read;
    /// `Unknown` where row-level security may add quals.
    pub(crate) fn partial_rel(&self, table: &str) -> PartialRel {
        let Some(gucs) = gucs() else {
            return PartialRel::NotWeighed;
        };
        // Not a table (a view): its relations are each a side of their own.
        let Some(def) = self.lookup(table) else {
            return PartialRel::None;
        };
        if def.temp {
            return PartialRel::None;
        }
        let reloption = match self.reloption(table, "parallel_workers") {
            Some(v) => match v.parse::<u32>() {
                Ok(n) => Some(n),
                Err(_) => return PartialRel::Unknown,
            },
            None => None,
        };
        let counted: std::cell::OnceCell<Option<usize>> = std::cell::OnceCell::new();
        let count = || {
            *counted.get_or_init(|| {
                self.storage
                    .count_matching(self.db(), table, &bson::Document::new(), None)
                    .ok()
            })
        };
        let Some(pt) = self.planner_table_lazy(table, &count) else {
            return PartialRel::Unknown;
        };
        match gucs.workers(pt.pages, reloption) {
            0 => PartialRel::None,
            _ if !self.rls_enabled_docs().is_empty() => PartialRel::Unknown,
            workers => PartialRel::Some {
                pages: pt.pages,
                workers,
            },
        }
    }

    /// Open the weighing of the EXPLAIN of `original`, a statement whose
    /// plan is a two-table join (RP-1706), and whether a Gather that wins
    /// is drawn. `None` where no plan of it can be parallel
    /// (`standard_planner`'s `parallelModeOK`): `max_parallel_workers_per_gather`
    /// 0, or a row lock (`max_parallel_hazard`: a query with `rowMarks` is
    /// parallel-unsafe). A statement whose parallel safety or plan above
    /// the join this model does not read -- a computed select list, an
    /// outer join, a subquery side -- is weighed but not drawn: a winning
    /// Gather leaves the join unpriced. EXPLAIN ANALYZE, whose workers and
    /// per-worker rows are not modelled, is not weighed.
    pub(crate) fn parallel_weighing(
        &self,
        original: &secantus_pgplan::Statement,
        options: &secantus_pgplan::ExplainOptions,
    ) -> Option<(WeighGuard, bool)> {
        let secantus_pgplan::Statement::Select(sel) = original else {
            return None;
        };
        if sel.lock.is_some() || !sel.lock_clauses.is_empty() {
            return None;
        }
        // Under ANALYZE the plan is drawn from the joins this server ran,
        // whose counts a declined estimate would leave off its scans:
        // the serial plan, as before (RP-1706's remainder).
        if options.analyze {
            return None;
        }
        let gucs = self.parallel_gucs()?;
        let forced = self
            .setting_value("force_parallel_mode")
            .is_some_and(|v| !v.eq_ignore_ascii_case("off"));
        let (tables, plain) = match join_tables(sel) {
            Some((t, plain)) => (Some(t), plain),
            None => (None, false),
        };
        let plain = plain
            && sel.order.is_empty()
            && sel.limit.is_none()
            && sel.offset == 0
            && matches!(sel.distinct, secantus_pgplan::Distinct::None)
            && sel.windows.is_empty()
            && sel.series.is_none()
            && sel.residual.is_none()
            && sel.casts.iter().all(Option::is_none);
        let drawable = plain && !forced && !crate::explain::tree_capture_pending();
        let guard = weigh(gucs, false);
        for table in tables.iter().flatten() {
            if !matches!(self.partial_rel(table), PartialRel::None) {
                note_partial();
            }
        }
        Some((guard, drawable))
    }

    /// `min_parallel_table_scan_size` in 8 kB blocks; `None` for a value
    /// that does not read.
    pub(crate) fn min_parallel_table_scan_pages(&self) -> Option<f64> {
        // An integer of 8 kB blocks, or a size with its unit.
        Some(match self.setting_value("min_parallel_table_scan_size") {
            None => ParallelGucs::default().min_table_pages,
            Some(v) => {
                let v = v.trim().to_ascii_lowercase();
                let unit = [
                    ("tb", 1024.0 * 1024.0 * 1024.0),
                    ("gb", 1024.0 * 1024.0),
                    ("mb", 1024.0),
                    ("kb", 1.0),
                ]
                .into_iter()
                .find_map(|(u, kb)| v.strip_suffix(u).map(|n| (n.trim().to_string(), kb)));
                match unit {
                    Some((n, kb)) => n.parse::<f64>().ok()? * kb / 8.0,
                    None => v.parse::<f64>().ok()?,
                }
                .floor()
            }
        })
    }

    /// The session's parallel settings, or `None` where no plan can be
    /// parallel: `max_parallel_workers_per_gather` 0.
    pub(crate) fn parallel_gucs(&self) -> Option<ParallelGucs> {
        let d = ParallelGucs::default();
        let num = |name: &str, default: f64| {
            self.setting_value(name)
                .and_then(|v| v.trim().parse::<f64>().ok())
                .unwrap_or(default)
        };
        let on = |name: &str, default: bool| {
            self.setting_value(name)
                .and_then(|v| crate::guc_values::parse_bool(&v))
                .unwrap_or(default)
        };
        let max_workers = num("max_parallel_workers_per_gather", f64::from(d.max_workers));
        if max_workers <= 0.0 {
            return None;
        }
        let min_table_pages = self.min_parallel_table_scan_pages()?;
        Some(ParallelGucs {
            max_workers: max_workers as u32,
            min_table_pages,
            setup_cost: num("parallel_setup_cost", d.setup_cost),
            tuple_cost: num("parallel_tuple_cost", d.tuple_cost),
            leader: on("parallel_leader_participation", d.leader),
            parallel_hash: on("enable_parallel_hash", d.parallel_hash),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workers_grow_with_the_log_of_the_pages() {
        let g = ParallelGucs::default();
        assert_eq!(g.workers(1023.0, None), 0);
        assert_eq!(g.workers(1024.0, None), 1);
        assert_eq!(g.workers(3071.0, None), 1);
        assert_eq!(g.workers(3072.0, None), 2);
        // Capped by `max_parallel_workers_per_gather`.
        assert_eq!(g.workers(100_000.0, None), 2);
        assert_eq!(g.workers(10.0, Some(1)), 1);
    }

    #[test]
    fn a_partial_seq_scan_shares_its_cpu_not_its_pages() {
        // PostgreSQL 15.20: `w`, 20,000 rows on 2,500 pages, one worker.
        let g = ParallelGucs::default();
        assert_eq!(g.divisor(1), 1.7);
        assert_eq!(g.divisor(4), 4.0);
        let (s, t, r, w) = g.partial_scan((0.0, 2700.0, 20_000.0, 908), 2500.0, 1);
        assert_eq!(format!("{s:.2}..{t:.2} {r} {w}"), "0.00..2617.65 11765 908");
        let (s, t) = g.gather((1931.71, 4662.69), 20_000.0);
        assert_eq!(format!("{s:.2}..{t:.2}"), "2931.71..7662.69");
    }

    #[test]
    fn a_keyed_partial_path_survives_a_cheaper_unkeyed_one() {
        let p = |cost: f64, keyed: bool| Partial {
            cost: (0.0, cost),
            keyed,
            path: cost,
        };
        let mut list = Vec::new();
        add_partial_path(&mut list, p(200.0, true));
        add_partial_path(&mut list, p(100.0, false));
        add_partial_path(&mut list, p(150.0, false));
        let kept: Vec<f64> = list.iter().map(|p| p.path).collect();
        assert_eq!(kept, vec![100.0, 200.0]);
    }
}
