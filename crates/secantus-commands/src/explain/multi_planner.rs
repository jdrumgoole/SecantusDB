//! `serverStatus.metrics.query.multiPlanner`: mongod's count of its plan
//! trials (`multi_plan.cpp`, 8.2.11).
//!
//! Every `MultiPlanStage::pickBestPlan` adds one to `classicCount`, its
//! candidates to `classicNumPlans`, and its rounds of work times its
//! candidates to `classicWorks`; the time it took goes to `classicMicros`.
//! Each of the three also goes into a histogram. `stoppingCondition` counts
//! why the trial ended: one `hitResultsLimit` for each candidate that handed
//! over the documents the trial asks for in its last round, one `hitEof` for
//! each candidate that ran out in it, and `hitWorksLimit` when the trial ran
//! its most rounds without either. An `explain` runs the trial and counts
//! like a read, whatever its verbosity; a read the plan cache answers runs
//! none (measured 8.2.11, 2026-12-01).
//!
//! `allPlansHitMemoryLimit` counts trials whose candidates all ran out of
//! memory, which the trial here never does, and `rateLimiter` belongs to the
//! multi-planning limiter, off unless `featureFlagMultiPlanLimiter` is on:
//! both stay at 0, as on a mongod that has not seen either.

use bson::{doc, Bson, Document};
use std::sync::atomic::{AtomicI64, Ordering::Relaxed};
use std::time::Duration;

/// A `HistogramServerStatusMetric`: a count for each lower bound, a value
/// going to the last bound at or below it.
struct Histogram<const N: usize> {
    bounds: [i64; N],
    counts: [AtomicI64; N],
}

impl<const N: usize> Histogram<N> {
    /// `HistogramServerStatusMetric::pow(n, start, base)`: 0, then `n`
    /// bounds from `start`, each `base` times the last.
    const fn pow(start: i64, base: i64) -> Self {
        let mut bounds = [0i64; N];
        let mut at = 1;
        let mut bound = start;
        while at < N {
            bounds[at] = bound;
            bound *= base;
            at += 1;
        }
        Histogram {
            bounds,
            counts: [const { AtomicI64::new(0) }; N],
        }
    }

    fn add(&self, value: i64) {
        let at = self.bounds.iter().rposition(|b| *b <= value).unwrap_or(0);
        self.counts[at].fetch_add(1, Relaxed);
    }

    fn document(&self) -> Bson {
        Bson::Array(
            self.bounds
                .iter()
                .zip(&self.counts)
                .map(|(b, c)| Bson::Document(doc! { "lowerBound": *b, "count": c.load(Relaxed) }))
                .collect(),
        )
    }
}

/// How one trial ended.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Stopped {
    /// The candidates that handed over what the trial asks for in its last
    /// round.
    pub results_limit: i64,
    /// The candidates that ran out in its last round.
    pub eof: i64,
    /// The trial ran its most rounds with neither.
    pub works_limit: bool,
}

struct Counters {
    count: AtomicI64,
    micros: AtomicI64,
    num_plans: AtomicI64,
    works: AtomicI64,
    hit_eof: AtomicI64,
    hit_results_limit: AtomicI64,
    hit_works_limit: AtomicI64,
    micros_histogram: Histogram<12>,
    num_plans_histogram: Histogram<6>,
    works_histogram: Histogram<10>,
}

static COUNTERS: Counters = Counters {
    count: AtomicI64::new(0),
    micros: AtomicI64::new(0),
    num_plans: AtomicI64::new(0),
    works: AtomicI64::new(0),
    hit_eof: AtomicI64::new(0),
    hit_results_limit: AtomicI64::new(0),
    hit_works_limit: AtomicI64::new(0),
    micros_histogram: Histogram::pow(1024, 4),
    num_plans_histogram: Histogram::pow(2, 2),
    works_histogram: Histogram::pow(128, 2),
};

/// One trial of `plans` candidates that ran `rounds` rounds of work, each
/// candidate one work a round, and took `took`.
pub(crate) fn record(plans: usize, rounds: i64, stopped: Stopped, took: Duration) {
    let c = &COUNTERS;
    let plans = plans as i64;
    c.num_plans_histogram.add(plans);
    c.num_plans.fetch_add(plans, Relaxed);
    c.count.fetch_add(1, Relaxed);
    let works = rounds * plans;
    c.works_histogram.add(works);
    c.works.fetch_add(works, Relaxed);
    if stopped.works_limit {
        c.hit_works_limit.fetch_add(1, Relaxed);
    }
    c.hit_results_limit
        .fetch_add(stopped.results_limit, Relaxed);
    c.hit_eof.fetch_add(stopped.eof, Relaxed);
    let micros = i64::try_from(took.as_micros()).unwrap_or(i64::MAX);
    c.micros_histogram.add(micros);
    c.micros.fetch_add(micros, Relaxed);
}

/// `metrics.query.multiPlanner`, in mongod's order.
pub(crate) fn document() -> Document {
    let c = &COUNTERS;
    let load = |a: &AtomicI64| Bson::Int64(a.load(Relaxed));
    doc! {
        "allPlansHitMemoryLimit": 0i64,
        "classicCount": load(&c.count),
        "classicMicros": load(&c.micros),
        "classicNumPlans": load(&c.num_plans),
        "classicWorks": load(&c.works),
        "histograms": {
            "classicMicros": c.micros_histogram.document(),
            "classicNumPlans": c.num_plans_histogram.document(),
            "classicWorks": c.works_histogram.document(),
        },
        "rateLimiter": { "allowed": 0i64, "delayed": 0i64, "released": 0i64 },
        "stoppingCondition": {
            "hitEof": load(&c.hit_eof),
            "hitResultsLimit": load(&c.hit_results_limit),
            "hitWorksLimit": load(&c.hit_works_limit),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_histograms_have_mongods_bounds() {
        let micros: Histogram<12> = Histogram::pow(1024, 4);
        assert_eq!(micros.bounds[..3], [0, 1024, 4096]);
        assert_eq!(micros.bounds[11], 1_073_741_824);
        let plans: Histogram<6> = Histogram::pow(2, 2);
        assert_eq!(plans.bounds, [0, 2, 4, 8, 16, 32]);
        let works: Histogram<10> = Histogram::pow(128, 2);
        assert_eq!(works.bounds[9], 32_768);
    }

    #[test]
    fn a_value_goes_to_the_last_bound_at_or_below_it() {
        let works: Histogram<10> = Histogram::pow(128, 2);
        for v in [0, 127, 128, 202, 2204, 100_000] {
            works.add(v);
        }
        let counts: Vec<i64> = works.counts.iter().map(|c| c.load(Relaxed)).collect();
        assert_eq!(counts, [2, 2, 0, 0, 0, 1, 0, 0, 0, 1]);
    }
}
