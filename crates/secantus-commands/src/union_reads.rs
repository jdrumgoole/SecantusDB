//! When what a `$unionWith` examined is added to what the command did, and how
//! often, where a stage behind it takes every document (mongod 8.2.11,
//! measured 2027-01-01).
//!
//! A union adds what its pipeline examined when it runs out, and again when a
//! stage behind it closes it: a `$group` or a `$bucketAuto` at the end of its
//! own results, a `$limit` as it returns its last document. A `$facet` also
//! asks a union that ran out again, once for each of its pipelines that reads
//! to the end.

use crate::agg_stream::stage_name;
use crate::foreign_reads::{is_modelled, note};
use bson::{Bson, Document};
use std::cell::{Cell, RefCell};

/// What reads examined: keys, then documents.
pub(crate) type Examined = (i64, i64);

/// Examined by reads that end as the cursor asks for more than `after`
/// results, or, where `met`, as it returns that many.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Later {
    pub after: usize,
    pub met: bool,
    pub examined: Examined,
}

impl Later {
    /// Whether a batch that wants `want` documents (0: all there are), after
    /// `returned` of them, and returns `n`, ends these reads.
    pub fn due(&self, returned: usize, n: usize, want: usize) -> bool {
        let reached = returned + n;
        reached > self.after || (reached == self.after && (self.met || want == 0 || n < want))
    }
}

/// Take from `later` what a batch ends, as [`Later::due`] says.
pub(crate) fn take_due(later: &mut Vec<Later>, returned: usize, n: usize, want: usize) -> Examined {
    let mut sum = (0, 0);
    later.retain(|l| {
        let due = l.due(returned, n, want);
        if due {
            add(&mut sum, l.examined);
        }
        !due
    });
    sum
}

thread_local! {
    /// The next run of a pipeline's stages is the command's own, which a
    /// cursor returns a batch at a time.
    static BATCHED: Cell<bool> = const { Cell::new(false) };
    /// What that run left for the cursor to count.
    static LATER: RefCell<Vec<Later>> = const { RefCell::new(Vec::new()) };
    /// What the stages up to the first that waits examined, counted apart:
    /// the unions among them that are still to be closed.
    static AHEAD: Cell<Option<Ahead>> = const { Cell::new(None) };
}

/// The unions of stages that were counted apart, as they ended.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Ahead {
    /// What those not closed examined.
    pub open: Examined,
    /// The last one, where it ran out and nothing closed it.
    pub last: Option<Examined>,
}

/// The next run of stages is the command's own: what its unions examined
/// after its first batch is left to [`later`]. `ahead`: the stages up to the
/// first that waits are counted, but for the closing of these reads.
pub(crate) fn batched(ahead: Option<Ahead>) {
    BATCHED.with(|b| b.set(true));
    AHEAD.with(|a| a.set(ahead));
}

/// What the last [`batched`] run left for the cursor to count.
pub(crate) fn later() -> Vec<Later> {
    // A run of no documents takes none of them.
    BATCHED.with(|b| b.set(false));
    AHEAD.with(|a| a.set(None));
    LATER.with(|l| std::mem::take(&mut *l.borrow_mut()))
}

fn add(to: &mut Examined, more: Examined) {
    to.0 += more.0;
    to.1 += more.1;
}

/// Whether the stage returns nothing before it has taken every document.
pub(crate) fn waits(name: &str) -> bool {
    closes(name)
        || matches!(
            name,
            "$sort"
                | "$setWindowFields"
                | "$_internalSetWindowFields"
                | "$densify"
                | "$fill"
                | "$sample"
                | "$facet"
                | "$out"
                | "$merge"
        )
}

/// Whether the stage closes the ones ahead of it at the end of its results.
pub(crate) fn closes(name: &str) -> bool {
    matches!(
        name,
        "$group" | "$bucket" | "$bucketAuto" | "$count" | "$sortByCount"
    )
}

/// Whether the stage passes one document on for each it takes.
fn keeps_count(name: &str) -> bool {
    matches!(
        name,
        "$addFields"
            | "$set"
            | "$project"
            | "$unset"
            | "$replaceRoot"
            | "$replaceWith"
            | "$lookup"
            | "$graphLookup"
            | "$sort"
            | "$setWindowFields"
            | "$_internalSetWindowFields"
            | "$fill"
    ) || name == secantus_core::sbe::ENGINE_STAGE
}

fn count_of(stage: &Bson) -> Option<usize> {
    let count = stage.as_document()?.values().next()?;
    usize::try_from(crate::util::as_i64(count)?).ok()
}

/// How the stages from a blocking one on close what is ahead of them.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Closing {
    Never,
    /// Before the first result.
    AtOnce,
    /// As the results run out.
    AtEnd,
}

pub(crate) fn closing(stages: &[Bson]) -> Closing {
    let mut found = Closing::Never;
    for name in stages.iter().map(stage_name) {
        if waits(name) && found == Closing::AtEnd || name == "$sortByCount" {
            return Closing::AtOnce;
        }
        if closes(name) {
            found = Closing::AtEnd;
        }
    }
    found
}

/// The stages ahead of the first that waits, where a `$limit` among them may
/// end a union before it runs out.
pub(crate) fn cut_short(pipeline: &[Bson]) -> Option<&[Bson]> {
    let at = pipeline.iter().position(|s| waits(stage_name(s)))?;
    let ahead = &pipeline[..at];
    let union = ahead.iter().position(|s| stage_name(s) == "$unionWith")?;
    ahead[union..]
        .iter()
        .any(|s| stage_name(s) == "$limit")
        .then_some(ahead)
}

/// What the unions of a pipeline run whole examined, as its stages run.
pub(crate) struct Tally {
    batched: bool,
    /// The stages up to the first that waits are counted already.
    counted: bool,
    /// What the unions not closed yet examined.
    open: Examined,
    /// The last of them, where a stage behind it that asks for more asks it.
    last: Option<Examined>,
    later: Vec<Later>,
}

impl Tally {
    /// For a run of `pipeline`, when it holds a union whose reads count.
    pub(crate) fn of(pipeline: &[Bson]) -> Option<Tally> {
        let batched = BATCHED.with(Cell::take);
        let ahead = AHEAD.with(Cell::take);
        let counts = pipeline.iter().any(|s| stage_name(s) == "$unionWith")
            && !is_modelled()
            && !crate::explain::order::is_uncounted();
        counts.then(|| Tally {
            batched,
            counted: ahead.is_some(),
            open: ahead.unwrap_or_default().open,
            last: ahead.and_then(|a| a.last),
            later: Vec::new(),
        })
    }

    /// A union examined `read` and left `out` documents, its own included.
    pub(crate) fn union(&mut self, read: Examined, out: usize) {
        if self.counted {
            return;
        }
        self.later.push(Later {
            after: out,
            met: false,
            examined: read,
        });
        add(&mut self.open, read);
        self.last = Some(read);
    }

    /// `stages`, none of which reads another collection, took `input`
    /// documents and left `out`.
    pub(crate) fn ran(&mut self, stages: &[Bson], input: usize, out: usize) {
        let mut reaching = Some(input);
        let mut sorted = false;
        for (i, stage) in stages.iter().enumerate() {
            let name = stage_name(stage);
            if waits(name) {
                self.take_all();
            }
            if closes(name) {
                self.close(out, false);
                // The sort behind its groups takes them all.
                if name == "$sortByCount" {
                    self.take_all();
                }
            }
            match name {
                "$skip" => {
                    reaching = reaching
                        .zip(count_of(stage))
                        .map(|(n, k)| n.saturating_sub(k));
                }
                // A `$sort` takes the `$limit` behind it in.
                "$limit" => {
                    let limit = count_of(stage);
                    let same_out = || stages[i + 1..].iter().all(|s| keeps_count(stage_name(s)));
                    let reached = reaching.or_else(|| same_out().then_some(out));
                    if !sorted && limit.zip(reached).is_some_and(|(l, n)| n >= l) {
                        self.close(out, true);
                    }
                    reaching = reached.zip(limit).map(|(n, l)| n.min(l));
                }
                _ if keeps_count(name) => {}
                _ => reaching = None,
            }
            if name != secantus_core::sbe::ENGINE_STAGE {
                sorted = name == "$sort";
            }
        }
    }

    /// Of unions read ahead of a `$facet`, whose ends are counted: see the
    /// fields.
    pub(crate) fn over(open: Examined, last: Option<Examined>) -> Tally {
        Tally {
            batched: false,
            counted: false,
            open,
            last,
            later: Vec::new(),
        }
    }

    /// A `$facet` of `pipelines` took `input` documents. Whether it closed
    /// the unions ahead of it.
    pub(crate) fn facet(&mut self, pipelines: &[&[Bson]], input: usize) -> bool {
        let last = self.last;
        self.take_all();
        let ended = |p: &&[Bson]| input > 0 && crate::foreign_reads::ends_early(p, input);
        let closed = |p: &&[Bson]| p.iter().any(|s| closes(stage_name(s)));
        let to_end = pipelines.iter().filter(|p| !ended(p)).count();
        // The first buffer's end was the union's own.
        let mut asks = if input > 0 {
            to_end
        } else {
            pipelines.len().saturating_sub(1)
        };
        // The last pipeline, where it passes documents on as it takes them,
        // finds the end before the ones that wait for it do.
        if let (true, Some((last, ahead))) = (input > 0, pipelines.split_last()) {
            let streams = !ended(last) && !last.iter().any(|s| waits(stage_name(s)));
            asks += usize::from(streams && !ahead.iter().all(&ended));
        }
        if let Some((keys, docs)) = last {
            let asks = i64::try_from(asks).unwrap_or(i64::MAX);
            note(keys.saturating_mul(asks), docs.saturating_mul(asks));
        }
        let closes = pipelines.iter().all(|p| ended(p) || closed(p));
        if closes {
            let (keys, docs) = std::mem::take(&mut self.open);
            note(keys, docs);
        }
        closes
    }

    /// What is ahead of a stage that waits ends before its first result.
    pub(crate) fn take_all(&mut self) {
        self.counted = false;
        self.last = None;
        for l in self.later.drain(..) {
            note(l.examined.0, l.examined.1);
        }
    }

    fn close(&mut self, after: usize, met: bool) {
        let examined = std::mem::take(&mut self.open);
        if examined != (0, 0) {
            self.later.push(Later {
                after,
                met,
                examined,
            });
        }
    }

    /// The pipeline ran.
    pub(crate) fn end(mut self) {
        if self.batched {
            LATER.with(|l| *l.borrow_mut() = std::mem::take(&mut self.later));
        } else {
            self.take_all();
        }
    }
}

/// The pipelines of a `$facet`'s `spec`.
pub(crate) fn facets(spec: Option<&Document>) -> Vec<&[Bson]> {
    spec.into_iter()
        .flat_map(Document::values)
        .filter_map(Bson::as_array)
        .map(Vec::as_slice)
        .collect()
}
