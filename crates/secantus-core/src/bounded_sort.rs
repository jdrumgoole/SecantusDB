//! What mongod's `$_internalBoundedSort` holds: the documents of a
//! time-series read that wait for the buckets still to come, kept to
//! `internalQueryMaxBlockingSortMemoryUsageBytes` and written to disk in
//! sorted runs past it.
//!
//! Measured on mongod 8.2.12 (2026-12-29). A document is counted as it is
//! added, and once those held come to MORE than the budget all of them are
//! written as one run -- a budget of 3448 writes runs of three 1724-byte
//! documents, one of 1723 a run for each -- or, without `allowDiskUse`, the
//! read is refused (292). The operation that finds the sort's end reports
//! what it sorted and spilled; every one after a spill, that it used disk.
//!
//! A run's record, read from the file such a sort leaves while its cursor is
//! open: the time, 8 bytes with no type; the document; and its one piece of
//! metadata, the `control.min` time of its bucket.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

use bson::{Bson, Document};

use crate::fallback::Fallback;
use crate::heap::{Heap, HeapOrder};
use crate::{docstore, memlimit, spill_file};

type R<T> = Result<T, Fallback>;

static NEXT_FILE: AtomicU64 = AtomicU64::new(0);

/// How many runs of one size are kept before they are merged into one,
/// which bounds the files a sort holds open.
const FAN_IN: usize = 16;

/// The fields the sort on `time` keeps of a document for the `stages` behind
/// it, or `None` for all of them.
pub fn kept_fields(stages: &[Bson], time: &str) -> Option<BTreeSet<String>> {
    let mut kept = crate::group::downstream_fields(stages)?;
    kept.insert(time.to_string());
    Some(kept)
}

/// What a document unpacked from a bucket counts in the sort, `doc` holding
/// the fields the pipeline keeps and `fields` how many of those the bucket
/// has beside its meta field: mongod's document reserves room for two
/// values a field (exact over 2 to 26 fields), and beside it stand the
/// sort's key and the metadata that holds it.
pub fn unpacked_size(doc: &Document, fields: usize) -> usize {
    memlimit::built_document_size_reserved(doc, 2 * fields + 2, |_, v| docstore::held(v))
        + memlimit::SORT_KEY_METADATA
        + 16
}

struct Held {
    /// Its time as the sort orders it: negated for a descending one.
    time: i64,
    blob: Vec<u8>,
    /// What it counts in memory.
    size: usize,
    /// The `control.min` time of its bucket.
    bucket: i64,
}

/// The metadata field a bucket's minimum time is written as.
const BUCKET_MIN: u8 = 0x0c;

/// The earliest is on top, and of several of one time whichever the queue
/// leaves there.
impl HeapOrder for Held {
    fn heap_less(&self, other: &Held) -> bool {
        self.time > other.time
    }
}

/// A run's file, removed when it is dropped.
struct RunFile(PathBuf);

impl Drop for RunFile {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_file(&self.0) {
            if e.kind() != std::io::ErrorKind::NotFound {
                eprintln!(
                    "secantus: could not remove sort spill file {}: {e}",
                    self.0.display()
                );
            }
        }
    }
}

/// A sorted run on disk, being read back: its first document in memory.
struct Run {
    // Before `file`, so that it is closed when the file is removed.
    input: spill_file::Reader,
    file: RunFile,
    /// The times of the documents not yet read, the next one last.
    times: Vec<i64>,
    head: Option<Held>,
    /// How many times its documents were merged.
    level: u32,
}

impl Run {
    fn advance(&mut self) -> R<()> {
        self.head = match self.times.pop() {
            None => None,
            Some(time) => {
                let (blob, bucket) = self
                    .input
                    .record(|at| {
                        spill_file::read_i64(at)?;
                        let (blob, meta) = spill_file::read_document_with(at, BUCKET_MIN)?;
                        Ok((blob, i64::from_le_bytes(meta)))
                    })
                    .map_err(|e| io_error(&self.file.0, e))?;
                Some(Held {
                    time,
                    blob,
                    size: 0,
                    bucket,
                })
            }
        };
        Ok(())
    }
}

fn io_error(path: &std::path::Path, e: spill_file::Error) -> Fallback {
    Fallback::mongo(
        1,
        format!(
            "the sort could not {} its spill file {}: {}",
            e.what,
            path.display(),
            e.detail
        ),
    )
}

/// The documents a bounded sort holds, in memory and on disk.
#[derive(Default)]
pub struct BoundedSorter {
    descending: bool,
    /// A `$limit` right behind the sort: over budget with more than twice as
    /// many in memory, the least `limit` stay (a `$limit` of 1, 2 and 5 over
    /// equal documents needs room for 3, 5 and 11 of them).
    limit: Option<usize>,
    heap: Heap<Held>,
    /// What those in memory count.
    mem: usize,
    runs: Vec<Run>,
    counts: memlimit::BoundedSortCounts,
}

impl BoundedSorter {
    pub fn new(descending: bool, limit: Option<usize>) -> Self {
        BoundedSorter {
            descending,
            limit,
            ..Default::default()
        }
    }

    /// Take in a document that counts `size`, its time `ordered` as the sort
    /// compares it, from a bucket whose least time is `bucket`.
    pub fn add(&mut self, ordered: i64, blob: Vec<u8>, size: usize, bucket: i64) -> R<()> {
        self.mem += size;
        self.counts.bytes += size as i64;
        self.heap.push(Held {
            time: ordered,
            blob,
            size,
            bucket,
        });
        let budget = memlimit::budgets().sort;
        if self.mem > budget {
            self.trim();
        }
        if self.mem <= budget {
            return Ok(());
        }
        if !memlimit::disk_allowed() {
            return Err(crate::sorter::refused(budget, false));
        }
        self.spill()
    }

    /// Let go of what the limit makes sure is never returned.
    fn trim(&mut self) {
        let Some(limit) = self.limit else { return };
        if self.heap.len() / 2 <= limit {
            return;
        }
        self.heap.keep_first(limit);
        self.mem = self.heap.iter_mut().map(|h| h.size).sum();
    }

    /// The least time held, as the sort compares it.
    pub fn least(&self) -> Option<i64> {
        let held = self.heap.top().map(|h| h.time);
        let run = self.first_run().map(|(_, time)| time);
        held.into_iter().chain(run).min()
    }

    /// The run whose first document comes first, the oldest of several.
    fn first_run(&self) -> Option<(usize, i64)> {
        self.runs
            .iter()
            .enumerate()
            .filter_map(|(i, r)| r.head.as_ref().map(|h| (i, h.time)))
            .min_by_key(|(_, time)| *time)
    }

    /// The first of the documents held.
    pub fn pop(&mut self) -> R<Option<Vec<u8>>> {
        let run = self.first_run();
        let held = self.heap.top().map(|h| h.time);
        let out = match (held, run) {
            (Some(h), Some((_, r))) if h > r => self.pop_run(run)?.map(|h| h.blob),
            (None, Some(_)) => self.pop_run(run)?.map(|h| h.blob),
            _ => match self.heap.pop() {
                Some(h) => {
                    self.mem -= h.size;
                    Some(h.blob)
                }
                None => None,
            },
        };
        self.counts.returned += i64::from(out.is_some());
        Ok(out)
    }

    fn pop_run(&mut self, run: Option<(usize, i64)>) -> R<Option<Held>> {
        let Some((i, _)) = run else {
            return Ok(None);
        };
        let out = self.runs[i].head.take();
        self.runs[i].advance()?;
        if self.runs[i].head.is_none() {
            self.runs.remove(i);
        }
        Ok(out)
    }

    /// Write every document in memory as a run.
    fn spill(&mut self) -> R<()> {
        let mut heap = std::mem::take(&mut self.heap);
        let records = heap.len() as i64;
        self.mem = 0;
        let (run, written) = write_run(
            std::iter::from_fn(|| heap.pop().map(Ok)),
            self.descending,
            0,
        )?;
        self.counts.spilled(records, written);
        self.runs.push(run);
        self.merge_level(0)
    }

    /// Merge the runs of `level` into one of the next when there are
    /// [`FAN_IN`] of them, and so on up.
    fn merge_level(&mut self, mut level: u32) -> R<()> {
        while self.runs.iter().filter(|r| r.level == level).count() >= FAN_IN {
            let (merging, kept) = std::mem::take(&mut self.runs)
                .into_iter()
                .partition(|r| r.level == level);
            self.runs = kept;
            let mut from = BoundedSorter {
                runs: merging,
                ..Default::default()
            };
            let items = std::iter::from_fn(|| {
                let first = from.first_run();
                crate::deadline::check()
                    .map_err(Fallback::from)
                    .and_then(|()| from.pop_run(first))
                    .transpose()
            });
            let (run, _) = write_run(items, self.descending, level + 1)?;
            self.runs.push(run);
            level += 1;
        }
        Ok(())
    }

    /// Have the operation that is running report that this sort used disk,
    /// and, once the sort is `over`, what it sorted and spilled.
    pub fn report(&mut self, over: bool) {
        memlimit::record_bounded_sort(&mut self.counts, over);
    }
}

fn write_run(
    items: impl Iterator<Item = R<Held>>,
    descending: bool,
    level: u32,
) -> R<(Run, spill_file::Written)> {
    let dir = memlimit::spill_dir();
    std::fs::create_dir_all(&dir).map_err(|e| {
        io_error(
            &dir,
            spill_file::Error {
                what: "create the directory for",
                detail: e.to_string(),
            },
        )
    })?;
    let path = dir.join(format!(
        "secantus-bounded-sort-{}-{}.spill",
        std::process::id(),
        NEXT_FILE.fetch_add(1, AtomicOrdering::Relaxed)
    ));
    let mut out = spill_file::Writer::create(&path).map_err(|e| io_error(&path, e))?;
    // Registered before anything is written, so a failure below removes it.
    let file = RunFile(path.clone());
    let mut times = Vec::new();
    for item in items {
        let Held {
            time: ordered,
            blob,
            bucket,
            ..
        } = item?;
        let time = if descending {
            ordered.saturating_neg()
        } else {
            ordered
        };
        out.buffer().extend(time.to_le_bytes());
        spill_file::write_document_with(&blob, BUCKET_MIN, bucket.to_le_bytes(), out.buffer())
            .and_then(|()| out.added())
            .map_err(|e| io_error(&path, e))?;
        times.push(ordered);
    }
    let written = out.done().map_err(|e| io_error(&path, e))?;
    times.reverse();
    let mut run = Run {
        input: spill_file::Reader::open(&path).map_err(|e| io_error(&path, e))?,
        file,
        times,
        head: None,
        level,
    };
    run.advance()?;
    Ok((run, written))
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::doc;

    fn blob(i: i64) -> Vec<u8> {
        let mut out = Vec::new();
        crate::bsondoc::write(&doc! { "_id": i, "p": "x".repeat(50) }, &mut out).unwrap();
        out
    }

    /// Sort `times` under `budget`, each document counting 100.
    fn sorted(
        times: &[i64],
        budget: usize,
        limit: Option<usize>,
    ) -> (Vec<i64>, memlimit::SpillReport) {
        let _b = memlimit::with_budgets(memlimit::Budgets {
            sort: budget,
            ..Default::default()
        });
        memlimit::reset_report();
        let mut s = BoundedSorter::new(false, limit);
        for (i, t) in times.iter().enumerate() {
            s.add(*t, blob(i as i64), 100, 0).unwrap();
        }
        let mut out = Vec::new();
        while out.len() < limit.unwrap_or(usize::MAX) {
            let Some(b) = s.pop().unwrap() else { break };
            out.push(
                crate::bsondoc::from_bytes(&b)
                    .unwrap()
                    .get_i64("_id")
                    .unwrap(),
            );
        }
        s.report(true);
        (out, memlimit::report())
    }

    /// The times come out in order however much of it went to disk or was
    /// let go of for a limit, every document once.
    #[test]
    fn spilling_and_limits_keep_the_order() {
        let times: Vec<i64> = (0..700).map(|i| (i * 7919) % 97).collect();
        let mut want = times.clone();
        want.sort_unstable();
        let check = |budget: usize, limit: Option<usize>| {
            let (got, report) = sorted(&times, budget, limit);
            let ordered: Vec<i64> = got.iter().map(|i| times[*i as usize]).collect();
            let n = limit.unwrap_or(700).min(700);
            assert_eq!(ordered, want[..n], "budget {budget} limit {limit:?}");
            let each: std::collections::HashSet<_> = got.iter().collect();
            assert_eq!(each.len(), n, "budget {budget} limit {limit:?}");
            report
        };
        for (budget, spills) in [
            (0, 700),
            (99, 700),
            (100, 350),
            (1000, 63),
            (69_999, 1),
            (70_000, 0),
        ] {
            let report = check(budget, None);
            assert_eq!(report.keys_sorted, 700);
            assert_eq!(report.sort_spills, spills, "budget {budget}");
            assert_eq!(report.used_disk, spills > 0);
        }
        for limit in [1, 2, 5, 349, 350, 700, 1000] {
            let peak = 100 * (2 * limit + 1).min(700);
            assert_eq!(check(peak, Some(limit)).sort_spills, 0, "limit {limit}");
            assert!(
                check(peak - 1, Some(limit)).sort_spills > 0,
                "limit {limit}"
            );
        }
    }

    /// Of one time, those still in memory come ahead of the runs, and the
    /// oldest run first (mongod 8.2.12 over 24 documents, a run at a time).
    #[test]
    fn equal_times_come_from_memory_then_the_oldest_run() {
        let all: Vec<i64> = (0..24).collect();
        assert_eq!(sorted(&[0; 24], 0, None).0, all);
        assert_eq!(sorted(&[0; 24], 200, None).0, all);
        let (got, _) = sorted(&[0; 7], 400, None);
        assert_eq!((got[..2].to_vec(), got[2]), (vec![5, 6], 0));
    }

    #[test]
    fn without_disk_use_the_budget_refuses() {
        let _b = memlimit::with_budgets(memlimit::Budgets {
            sort: 150,
            ..Default::default()
        });
        let _d = memlimit::allow_disk_use(false);
        let mut s = BoundedSorter::new(false, None);
        s.add(1, blob(1), 100, 0).unwrap();
        assert_eq!(
            s.add(1, blob(2), 100, 0).unwrap_err().as_mongo(),
            Some((
                292,
                "Sort exceeded memory limit of 150 bytes, but did not opt in to external sorting."
            ))
        );
    }

    /// mongod 8.2.12's least budgets over one unpacked document.
    #[test]
    fn a_document_counts_what_mongod_counts() {
        let t = Bson::DateTime(bson::DateTime::from_millis(0));
        for (extra, want) in [(0, 636), (1, 700), (2, 796), (6, 1116), (14, 1756)] {
            let mut d = doc! { "t": t.clone(), "_id": 1 };
            for i in 0..extra {
                d.insert(format!("f{i:02}"), 1);
            }
            assert_eq!(unpacked_size(&d, d.len()), want, "{extra} fields");
        }
    }
}
