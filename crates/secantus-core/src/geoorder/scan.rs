//! An index scan as mongod's `IndexScan` works it, over a geo index's
//! entries: one key read per `work()`, the bounds checked by
//! `IndexBoundsChecker`, which answers a key outside them with a seek to
//! where the bounds go on. What it counts is what mongod's IXSCAN reports
//! (`keysExamined`, `seeks`, the work accounting). A near stage's scans do
//! not drop a document's second entry, multikey or not (measured, 8.2.11):
//! the near stage drops a document it has buffered.

use super::{FieldBounds, Key, KeyPart};
use std::cmp::Ordering;

/// One end of an interval.
#[derive(Clone, Debug)]
enum Bound {
    Min,
    Part(KeyPart),
    Max,
}

/// Where `p` is against `b` in the scan's order: a descending field's
/// order is the reverse of its keys'.
fn cmp_bound(p: &KeyPart, b: &Bound, desc: bool) -> Ordering {
    let natural = match b {
        Bound::Min => Ordering::Greater,
        Bound::Max => Ordering::Less,
        Bound::Part(q) => p.cmp(q),
    };
    if desc {
        natural.reverse()
    } else {
        natural
    }
}

fn cmp_part(a: &KeyPart, b: &KeyPart, desc: bool) -> Ordering {
    if desc {
        b.cmp(a)
    } else {
        a.cmp(b)
    }
}

/// Two keys in index order: each field in its key pattern's direction.
pub(crate) fn cmp_keys(a: &Key, b: &Key, descending: &[bool]) -> Ordering {
    a.iter()
        .zip(b)
        .enumerate()
        .map(|(f, (x, y))| cmp_part(x, y, descending.get(f).copied().unwrap_or(false)))
        .find(|o| *o != Ordering::Equal)
        .unwrap_or_else(|| a.len().cmp(&b.len()))
}

#[derive(Clone, Debug)]
struct Iv {
    /// The interval in the scan's order: `lo` is where the scan meets it
    /// first (its high end on a descending field).
    desc: bool,
    lo: Bound,
    lo_in: bool,
    hi: Bound,
    hi_in: bool,
}

impl Iv {
    /// `Less`: the value is before the interval; `Greater`: after it.
    fn locate(&self, p: &KeyPart) -> Ordering {
        match cmp_bound(p, &self.lo, self.desc) {
            Ordering::Less => return Ordering::Less,
            Ordering::Equal if !self.lo_in => return Ordering::Less,
            _ => {}
        }
        match cmp_bound(p, &self.hi, self.desc) {
            Ordering::Greater => Ordering::Greater,
            Ordering::Equal if !self.hi_in => Ordering::Greater,
            _ => Ordering::Equal,
        }
    }
}

/// A field's intervals in the scan's order: a descending field's run
/// high to low, each from its high end (`IndexBoundsBuilder::reverseInterval`).
fn intervals(b: &FieldBounds, desc: bool) -> Vec<Iv> {
    let ivs = ascending_intervals(b);
    if !desc {
        return ivs;
    }
    ivs.into_iter()
        .rev()
        .map(|iv| Iv {
            desc: true,
            lo: iv.hi,
            lo_in: iv.hi_in,
            hi: iv.lo,
            hi_in: iv.lo_in,
        })
        .collect()
}

fn ascending_intervals(b: &FieldBounds) -> Vec<Iv> {
    let iv = |lo: KeyPart, lo_in, hi: KeyPart, hi_in| Iv {
        desc: false,
        lo: Bound::Part(lo),
        lo_in,
        hi: Bound::Part(hi),
        hi_in,
    };
    match b {
        FieldBounds::Cells(l) => l
            .iter()
            .map(|&(a, z)| iv(KeyPart::Cell(a), true, KeyPart::Cell(z), true))
            .collect(),
        FieldBounds::Hashes(l) => l
            .iter()
            .map(|&(a, z)| iv(KeyPart::Hash(a), true, KeyPart::Hash(z), true))
            .collect(),
        FieldBounds::Point(v) => vec![iv(
            KeyPart::Value(v.clone()),
            true,
            KeyPart::Value(v.clone()),
            true,
        )],
        FieldBounds::Ranges(l) => l
            .iter()
            .map(|(a, ai, z, zi)| {
                iv(
                    KeyPart::Value(a.clone()),
                    *ai,
                    KeyPart::Value(z.clone()),
                    *zi,
                )
            })
            .collect(),
        FieldBounds::Full => vec![Iv {
            desc: false,
            lo: Bound::Min,
            lo_in: true,
            hi: Bound::Max,
            hi_in: true,
        }],
    }
}

/// `IndexBoundsBuilder::isSingleInterval`: each field one interval, points
/// up to the first that is not, and every field after that one unbounded.
fn single_interval(fields: &[Vec<Iv>]) -> bool {
    let mut ranged = false;
    for ivs in fields {
        let [iv] = ivs.as_slice() else {
            return false;
        };
        let full = matches!(
            (&iv.lo, &iv.hi),
            (Bound::Min, Bound::Max) | (Bound::Max, Bound::Min)
        );
        if ranged {
            if !full {
                return false;
            }
            continue;
        }
        let point = matches!((&iv.lo, &iv.hi), (Bound::Part(a), Bound::Part(b)) if a == b)
            && iv.lo_in
            && iv.hi_in;
        if !point {
            ranged = true;
        }
    }
    true
}

/// Where the cursor goes next: the key's first `prefix` fields, then
/// (unless `exclusive`, past every key with that prefix) the starts of the
/// current intervals of the rest.
struct Seek {
    prefix: Vec<KeyPart>,
    exclusive: bool,
    suffix: Vec<(Bound, bool)>,
    descending: Vec<bool>,
}

impl Seek {
    fn admits(&self, key: &Key) -> bool {
        for (f, p) in self.prefix.iter().enumerate() {
            match cmp_part(&key[f], p, self.descending[f]) {
                Ordering::Equal => {}
                c => return c == Ordering::Greater,
            }
        }
        if self.exclusive {
            return false;
        }
        for (at, (b, incl)) in self.suffix.iter().enumerate() {
            let f = self.prefix.len() + at;
            match cmp_bound(&key[f], b, self.descending[f]) {
                Ordering::Greater => return true,
                Ordering::Less => return false,
                Ordering::Equal if !incl => return false,
                Ordering::Equal => {}
            }
        }
        true
    }
}

enum Check {
    Valid,
    Done,
    Advance(Seek),
}

/// `IndexBoundsChecker`, forward.
struct Checker {
    fields: Vec<Vec<Iv>>,
    descending: Vec<bool>,
    cur: Vec<usize>,
    /// The key last checked: a field that moved on from it starts the
    /// intervals of the fields after it again.
    last: Option<Key>,
}

impl Checker {
    fn starts(&self, from: usize) -> Vec<(Bound, bool)> {
        (from..self.fields.len())
            .map(|f| {
                let iv = &self.fields[f][self.cur[f]];
                (iv.lo.clone(), iv.lo_in)
            })
            .collect()
    }

    fn seek(&self, key: &Key, i: usize) -> Seek {
        Seek {
            prefix: key[..i].to_vec(),
            exclusive: false,
            suffix: self.starts(i),
            descending: self.descending.clone(),
        }
    }

    fn prefix_exhausted(&self, key: &Key, i: usize) -> bool {
        (0..i).all(|f| {
            let ivs = &self.fields[f];
            let iv = &ivs[self.cur[f]];
            self.cur[f] + 1 == ivs.len()
                && iv.hi_in
                && cmp_bound(&key[f], &iv.hi, iv.desc) == Ordering::Equal
        })
    }

    fn reset_after(&mut self, i: usize) {
        for c in &mut self.cur[i + 1..] {
            *c = 0;
        }
    }

    fn check(&mut self, key: &Key) -> Check {
        // Each value of a field has its own run of the later fields'
        // intervals: `{t: {$gte: 2}}` over `(t, cell)` reads `t: 2`'s cells
        // through the last interval, and `t: 3`'s from the first (measured,
        // 8.2.11: `{a: {$gte: 2}, b: {$in: [1, 5]}}` over `{a: 1, b: 1}`
        // reads (2, 5) then (3, 1) with no seek).
        if let Some(last) = &self.last {
            if let Some(moved) = (0..key.len().min(last.len())).find(|&f| key[f] != last[f]) {
                self.reset_after(moved);
            }
        }
        self.last = Some(key.clone());
        let mut i = 0;
        while i < self.fields.len() {
            match self.fields[i][self.cur[i]].locate(&key[i]) {
                Ordering::Equal => {
                    i += 1;
                    continue;
                }
                Ordering::Less => return Check::Advance(self.seek(key, i)),
                Ordering::Greater => {}
            }
            let found = self.fields[i]
                .iter()
                .enumerate()
                .skip(self.cur[i])
                .find(|(_, iv)| iv.locate(&key[i]) != Ordering::Greater)
                .map(|(j, iv)| (j, iv.locate(&key[i])));
            match found {
                Some((j, Ordering::Equal)) => {
                    self.cur[i] = j;
                    self.reset_after(i);
                    i += 1;
                }
                Some((j, _)) => {
                    self.cur[i] = j;
                    self.reset_after(i);
                    return Check::Advance(self.seek(key, i));
                }
                None if i == 0 => return Check::Done,
                // Every field before this one is on its last interval and at
                // that interval's inclusive end: no later key can be in the
                // bounds, so the scan ends here rather than seeking past the
                // prefix to read one more key (measured, 8.2.11: `{t: 2}`
                // over `(t, cell)` ends on the last `t: 2` key past the
                // cells, and does not read the `t: 3` key after it).
                None if self.prefix_exhausted(key, i) => return Check::Done,
                None => {
                    for c in &mut self.cur[i..] {
                        *c = 0;
                    }
                    return Check::Advance(Seek {
                        prefix: key[..i].to_vec(),
                        exclusive: true,
                        suffix: Vec::new(),
                        descending: self.descending.clone(),
                    });
                }
            }
        }
        Check::Valid
    }
}

/// What one `work()` of the scan returned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    /// The entry at this position of the sorted entries.
    Advanced(usize),
    NeedTime,
    Eof,
}

/// An IXSCAN's `IndexScanStats` and work accounting.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScanCounts {
    pub works: i64,
    pub advanced: i64,
    pub need_time: i64,
    pub keys_examined: i64,
    pub seeks: i64,
}

/// An index scan over `entries` (every entry of the index, sorted, with the
/// owner of each), bounded per field by `bounds`; `descending` gives each
/// field's direction, in which `entries` are sorted (`cmp_keys`).
pub(crate) struct IndexScan<'a> {
    entries: &'a [(Key, usize)],
    checker: Checker,
    empty: bool,
    pos: Option<usize>,
    pending: Option<Seek>,
    /// The bounds are one interval (`IndexBoundsBuilder::isSingleInterval`):
    /// mongod sets the cursor's end position instead of checking each key,
    /// so the key past the end is never examined.
    single: bool,
    started: bool,
    done: bool,
    /// A key filter, per field (`Full`: none), as mongod puts a `2d`
    /// index's other fields' predicates on its ring scans.
    filter: Option<Vec<FieldBounds>>,
    pub counts: ScanCounts,
}

impl<'a> IndexScan<'a> {
    pub(crate) fn new(
        entries: &'a [(Key, usize)],
        bounds: &[FieldBounds],
        descending: &[bool],
    ) -> IndexScan<'a> {
        let descending: Vec<bool> = (0..bounds.len())
            .map(|f| descending.get(f).copied().unwrap_or(false))
            .collect();
        let fields: Vec<Vec<Iv>> = bounds
            .iter()
            .zip(&descending)
            .map(|(b, &d)| intervals(b, d))
            .collect();
        let empty = fields.iter().any(Vec::is_empty);
        let cur = vec![0; fields.len()];
        let single = !empty && single_interval(&fields);
        IndexScan {
            entries,
            checker: Checker {
                fields,
                descending,
                cur,
                last: None,
            },
            empty,
            pos: None,
            pending: None,
            single,
            started: false,
            done: false,
            filter: None,
            counts: ScanCounts::default(),
        }
    }

    pub(crate) fn with_filter(mut self, filter: Vec<FieldBounds>) -> Self {
        self.filter = Some(filter);
        self
    }

    fn seek_to(&self, seek: &Seek) -> Option<usize> {
        let from = self.pos.map_or(0, |p| p + 1);
        (from..self.entries.len()).find(|&e| seek.admits(&self.entries[e].0))
    }

    /// One `work()`.
    pub(crate) fn work(&mut self) -> Step {
        self.counts.works += 1;
        if self.done {
            return Step::Eof;
        }
        let at = if !self.started {
            self.started = true;
            self.counts.seeks += 1;
            if self.empty {
                None
            } else {
                let start = Seek {
                    prefix: Vec::new(),
                    exclusive: false,
                    suffix: self.checker.starts(0),
                    descending: self.checker.descending.clone(),
                };
                self.seek_to(&start)
            }
        } else if let Some(seek) = self.pending.take() {
            self.counts.seeks += 1;
            self.seek_to(&seek)
        } else {
            let next = self.pos.map_or(0, |p| p + 1);
            (next < self.entries.len()).then_some(next)
        };
        let Some(at) = at else {
            self.done = true;
            return Step::Eof;
        };
        self.pos = Some(at);
        let check = self.checker.check(&self.entries[at].0);
        if self.single && !matches!(check, Check::Valid) {
            self.done = true;
            return Step::Eof;
        }
        self.counts.keys_examined += 1;
        match check {
            Check::Done => {
                self.done = true;
                Step::Eof
            }
            Check::Advance(seek) => {
                self.pending = Some(seek);
                self.counts.need_time += 1;
                Step::NeedTime
            }
            Check::Valid => {
                if let Some(filter) = &self.filter {
                    let key = &self.entries[at].0;
                    if !filter.iter().zip(key).all(|(b, p)| b.admits(p)) {
                        self.counts.need_time += 1;
                        return Step::NeedTime;
                    }
                }
                self.counts.advanced += 1;
                Step::Advanced(at)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(t: u8, cell: i64, owner: usize) -> (Key, usize) {
        (vec![KeyPart::Value(vec![t]), KeyPart::Cell(cell)], owner)
    }

    /// RM-779: `{t: {$gte: 2}}` over `(t, cell)` with two intervals of
    /// cells. The scan leaves `t: 2` in the second interval; `t: 3` starts
    /// again at the first, and its entry there is read (mongod 8.2.11
    /// returns it; the scan once seeked to the second interval and lost it).
    #[test]
    fn a_range_on_the_leading_field_starts_each_value_at_the_first_cell_interval() {
        let entries = vec![
            entry(2, 5, 0),
            entry(2, 50, 1),
            entry(3, 4, 2),
            entry(3, 51, 3),
        ];
        let bounds = vec![
            FieldBounds::Ranges(vec![(vec![2], true, vec![255], true)]),
            FieldBounds::Cells(vec![(1, 10), (40, 60)]),
        ];
        let mut scan = IndexScan::new(&entries, &bounds, &[]);
        let mut owners = Vec::new();
        loop {
            match scan.work() {
                Step::Advanced(at) => owners.push(entries[at].1),
                Step::NeedTime => {}
                Step::Eof => break,
            }
        }
        assert_eq!(owners, vec![0, 1, 2, 3]);
    }

    fn run(
        entries: &[(Key, usize)],
        bounds: &[FieldBounds],
        desc: &[bool],
    ) -> (Vec<usize>, ScanCounts) {
        let mut scan = IndexScan::new(entries, bounds, desc);
        let mut owners = Vec::new();
        loop {
            match scan.work() {
                Step::Advanced(at) => owners.push(entries[at].1),
                Step::NeedTime => {}
                Step::Eof => break,
            }
        }
        (owners, scan.counts)
    }

    /// RM-1057: `{t: 2}` over `(t, cell)`, several cell intervals. Past
    /// the last cell interval with `t` at its point, mongod 8.2.11 ends the
    /// scan; it does not seek on to read the `t: 3` key.
    #[test]
    fn a_scan_past_the_last_interval_of_an_exhausted_prefix_ends() {
        let entries = vec![
            entry(2, 5, 0),
            entry(2, 50, 1),
            entry(2, 70, 2),
            entry(3, 5, 3),
        ];
        let bounds = vec![
            FieldBounds::Point(vec![2]),
            FieldBounds::Cells(vec![(1, 10), (40, 60)]),
        ];
        let (owners, counts) = run(&entries, &bounds, &[]);
        assert_eq!(owners, vec![0, 1]);
        assert_eq!((counts.keys_examined, counts.seeks), (3, 1));
    }

    /// RM-1057: one interval: the cursor's end position stops the scan,
    /// and the key past it is not examined.
    #[test]
    fn a_single_interval_scan_does_not_examine_the_key_past_its_end() {
        let entries = vec![entry(2, 5, 0), entry(2, 50, 1)];
        let bounds = vec![
            FieldBounds::Point(vec![2]),
            FieldBounds::Cells(vec![(1, 10)]),
        ];
        let (owners, counts) = run(&entries, &bounds, &[]);
        assert_eq!(owners, vec![0]);
        assert_eq!((counts.keys_examined, counts.seeks), (1, 1));
    }

    /// RM-1057: a descending leading field is scanned high to low, its
    /// intervals too.
    #[test]
    fn a_descending_field_is_scanned_high_to_low() {
        let desc = [true, false];
        let mut entries = vec![
            entry(1, 5, 0),
            entry(2, 5, 1),
            entry(3, 5, 2),
            entry(3, 50, 3),
        ];
        entries.sort_by(|a, b| cmp_keys(&a.0, &b.0, &desc));
        let bounds = vec![
            FieldBounds::Ranges(vec![(vec![2], false, vec![255], true)]),
            FieldBounds::Cells(vec![(1, 10)]),
        ];
        let (owners, counts) = run(&entries, &bounds, &desc);
        assert_eq!(owners, vec![2]);
        // (3, 5) valid; (3, 50) past the cells: seek past t: 3; (2, 5) is
        // out of `t`'s range: done.
        assert_eq!((counts.keys_examined, counts.seeks), (3, 2));
    }
}
