//! How many documents the stages of a pipeline passed on as it ran, for the
//! command layer's count of mongod's interrupt checks (RM-360): mongod pulls
//! a document at a time, and a stage that drops or multiplies documents is
//! pulled as they fall. Kept by the one run of the pipeline, since a stage's
//! sizes and budgets turn on the stages around it: a pipeline run in two
//! parts, or a part run twice, counts its sorts otherwise.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::sync::Arc;

/// What to keep of the pipeline run next.
#[derive(Debug, Clone, Default)]
struct Asked {
    reaching: usize,
    stages: Vec<usize>,
    totals: Vec<usize>,
}

/// What a pipeline's run kept.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Passed {
    /// How many documents reached the stage asked of (or the end).
    pub reaching: usize,
    /// For each stage asked of, by its place: how many documents it passed
    /// on for each it took, in the order it took them. For one whose total
    /// was asked of, that alone.
    pub each: BTreeMap<usize, Arc<[usize]>>,
}

thread_local! {
    static ASKED: RefCell<Option<Asked>> = const { RefCell::new(None) };
    static KEPT: RefCell<Option<Passed>> = const { RefCell::new(None) };
}

/// Forgets what was asked and kept when dropped.
pub struct Watch(());

impl Drop for Watch {
    fn drop(&mut self) {
        ASKED.with(|a| a.borrow_mut().take());
        KEPT.with(|k| k.borrow_mut().take());
    }
}

/// While the guard lives, the next pipeline `apply_pipeline` runs keeps how
/// many documents reach its stage `reaching`, what each of `stages` passes
/// on for each document it takes, and what each of `totals` (stages that
/// drain their input, as a `$group` does) passes on in all.
pub fn watch(reaching: usize, stages: Vec<usize>, totals: Vec<usize>) -> Watch {
    KEPT.with(|k| k.borrow_mut().take());
    ASKED.with(|a| {
        *a.borrow_mut() = Some(Asked {
            reaching,
            stages,
            totals,
        })
    });
    Watch(())
}

/// What the watched pipeline kept; `None` when none ran to its end.
pub fn take() -> Option<Passed> {
    KEPT.with(|k| k.borrow_mut().take())
}

/// One run's keeping: taken as the run starts, so a pipeline nested inside
/// it keeps nothing.
pub(crate) struct Keeper(Option<(Asked, Passed)>);

impl Keeper {
    pub(crate) fn start() -> Self {
        Keeper(
            ASKED
                .with(|a| a.borrow_mut().take())
                .map(|a| (a, Passed::default())),
        )
    }

    /// `n` documents reach stage `at`.
    pub(crate) fn reach(&mut self, at: usize, n: usize) {
        let Some((asked, kept)) = self.0.as_mut() else {
            return;
        };
        if asked.reaching == at {
            kept.reaching = n;
        }
        if let Some(before) = at.checked_sub(1).filter(|b| asked.totals.contains(b)) {
            kept.each.insert(before, [n].into());
        }
    }

    pub(crate) fn wants(&self, at: usize) -> bool {
        self.0.as_ref().is_some_and(|(a, _)| a.stages.contains(&at))
    }

    pub(crate) fn note(&mut self, at: usize, each: &[usize]) {
        if let Some((_, kept)) = self.0.as_mut() {
            kept.each.insert(at, each.into());
        }
    }

    /// The run reached its end.
    pub(crate) fn finish(self) {
        if let Some((_, kept)) = self.0 {
            KEPT.with(|k| *k.borrow_mut() = Some(kept));
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::aggregate::apply_pipeline;
    use crate::vars::Vars;
    use bson::{bson, doc};

    fn run(pipeline: &[bson::Bson]) {
        let docs = (0..4)
            .map(|n| doc! {"_id": n, "a": (0..n).collect::<Vec<i32>>()})
            .collect();
        apply_pipeline(docs, pipeline, &Vars::default(), None).expect("runs");
    }

    #[test]
    fn a_watched_run_keeps_what_its_stages_pass_on() {
        let watch = super::watch(1, vec![1, 2], vec![]);
        let pipeline = [
            bson!({"$match": {"_id": {"$gte": 1}}}),
            bson!({"$unwind": "$a"}),
            bson!({"$redact": {"$cond": [{"$eq": ["$a", 0]}, "$$KEEP", "$$PRUNE"]}}),
        ];
        run(&pipeline);
        let kept = super::take().expect("kept");
        assert_eq!(kept.reaching, 3);
        assert_eq!(kept.each[&1][..], [1, 2, 3]);
        assert_eq!(kept.each[&2][..], [1, 1, 0, 1, 0, 0]);
        // Only the next run is watched.
        run(&pipeline);
        assert_eq!(super::take(), None);
        drop(watch);
    }

    #[test]
    fn a_watched_group_keeps_its_total() {
        let _watch = super::watch(1, vec![1], vec![2, 3]);
        run(&[
            bson!({"$match": {"_id": {"$gte": 1}}}),
            bson!({"$unwind": "$a"}),
            bson!({"$group": {"_id": "$a"}}),
            bson!({"$count": "n"}),
        ]);
        let kept = super::take().expect("kept");
        assert_eq!(kept.reaching, 3);
        assert_eq!(kept.each[&1][..], [1, 2, 3]);
        assert_eq!(kept.each[&2][..], [3]);
        assert_eq!(kept.each[&3][..], [1]);
    }

    #[test]
    fn a_sort_before_a_watched_stage_keeps_its_storage_path() {
        let _watch = super::watch(1, vec![2], vec![]);
        run(&[
            bson!({"$addFields": {"q": 1}}),
            bson!({"$sort": {"_id": -1}}),
            bson!({"$unwind": "$a"}),
        ]);
        let kept = super::take().expect("kept");
        assert_eq!(kept.reaching, 4);
        assert_eq!(kept.each[&2][..], [3, 2, 1, 0]);
    }
}
