//! Index scans: which keys, in which order, and what it costs.

use std::cmp::Ordering;
use std::collections::HashSet;

/// One field of an index key.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum KeyPart {
    /// A cell of the sphere.
    Cell(i64),
    /// A key of a 2d index.
    Hash(u64),
    /// Any other field, in bytes that sort as the value does.
    Value(Vec<u8>),
}

pub type Key = Vec<KeyPart>;

/// What a scan accepts of one field. Ranges are given from low to high and
/// do not overlap, also for a descending field.
#[derive(Clone, Debug, PartialEq)]
pub enum FieldBounds {
    Cells(Vec<(i64, i64)>),
    Hashes(Vec<(u64, u64)>),
    Point(Vec<u8>),
    /// low, included, high, included
    Ranges(Vec<(Vec<u8>, bool, Vec<u8>, bool)>),
    Full,
}

fn in_ranges<T: Ord>(ranges: &[(T, T)], v: &T) -> bool {
    let at = ranges.partition_point(|r| r.1 < *v);
    ranges.get(at).is_some_and(|r| r.0 <= *v)
}

impl FieldBounds {
    pub fn holds(&self, part: &KeyPart) -> bool {
        match (self, part) {
            (FieldBounds::Full, _) => true,
            (FieldBounds::Cells(r), KeyPart::Cell(c)) => in_ranges(r, c),
            (FieldBounds::Hashes(r), KeyPart::Hash(h)) => in_ranges(r, h),
            (FieldBounds::Point(p), KeyPart::Value(v)) => p == v,
            (FieldBounds::Ranges(r), KeyPart::Value(v)) => r.iter().any(|(lo, li, hi, hi_in)| {
                (lo < v || (*li && lo == v)) && (v < hi || (*hi_in && v == hi))
            }),
            _ => false,
        }
    }
}

/// Whether every field of the key is in its bounds; a field without bounds is.
pub fn key_in(key: &[KeyPart], bounds: &[FieldBounds]) -> bool {
    key.iter().zip(bounds).all(|(part, b)| b.holds(part))
}

/// The order of keys in an index; fields without a direction ascend.
pub fn compare_keys(a: &[KeyPart], b: &[KeyPart], descending: &[bool]) -> Ordering {
    for (i, (x, y)) in a.iter().zip(b).enumerate() {
        let order = x.cmp(y);
        if order != Ordering::Equal {
            let down = descending.get(i).copied().unwrap_or(false);
            return if down { order.reverse() } else { order };
        }
    }
    a.len().cmp(&b.len())
}

/// Sorts keys with their documents as an index holds them.
pub fn sort_entries(entries: &mut [(&Key, usize)], descending: &[bool]) {
    entries.sort_unstable_by(|a, b| compare_keys(a.0, b.0, descending).then(a.1.cmp(&b.1)));
}

/// The order a scan returns documents in: `entries[i]` are the keys of
/// document i, in record order. A document comes at its first key in bounds.
pub fn scan_order(entries: &[Vec<Key>], bounds: &[FieldBounds], descending: &[bool]) -> Vec<usize> {
    let mut hits: Vec<(&Key, usize)> = Vec::new();
    for (i, keys) in entries.iter().enumerate() {
        hits.extend(keys.iter().filter(|k| key_in(k, bounds)).map(|k| (k, i)));
    }
    sort_entries(&mut hits, descending);
    first_of_each(hits.into_iter().map(|h| h.1))
}

/// The numbers in order, each once.
pub(crate) fn first_of_each(all: impl Iterator<Item = usize>) -> Vec<usize> {
    let mut seen = HashSet::new();
    all.filter(|i| seen.insert(*i)).collect()
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScanCounts {
    pub works: i64,
    pub advanced: i64,
    pub need_time: i64,
    pub keys_examined: i64,
    pub seeks: i64,
    /// The scan ran to its end.
    pub is_eof: bool,
    /// Documents looked up among those already handed on, and how many were.
    pub dups_tested: i64,
    pub dups_dropped: i64,
}

/// What one work of a scan did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// This document is next.
    Advanced(usize),
    /// A key was looked at and gave no document.
    NeedTime,
    Done,
}

/// One end of an interval: the value and whether it belongs.
type End = Option<(KeyPart, bool)>;

/// Bounds of a field in scan direction; no end: open.
struct Interval {
    from: End,
    to: End,
}

impl Interval {
    /// Where a value lies: before, in or after the interval.
    fn place(&self, part: &KeyPart, down: bool) -> Ordering {
        let past = |end: &KeyPart| match down {
            true => end.cmp(part),
            false => part.cmp(end),
        };
        if let Some((end, included)) = &self.to {
            let order = past(end);
            if order == Ordering::Greater || (order == Ordering::Equal && !included) {
                return Ordering::Greater;
            }
        }
        if let Some((end, included)) = &self.from {
            let order = past(end);
            if order == Ordering::Less || (order == Ordering::Equal && !included) {
                return Ordering::Less;
            }
        }
        Ordering::Equal
    }

    fn is_point(&self) -> bool {
        matches!((&self.from, &self.to), (Some((a, true)), Some((b, true))) if a == b)
    }

    fn is_open(&self) -> bool {
        self.from.is_none() && self.to.is_none()
    }
}

fn intervals(bounds: &FieldBounds, down: bool) -> Vec<Interval> {
    let turn = |lo: (KeyPart, bool), hi: (KeyPart, bool)| {
        let (from, to) = if down { (hi, lo) } else { (lo, hi) };
        Interval {
            from: Some(from),
            to: Some(to),
        }
    };
    let value = |v: &Vec<u8>, included: bool| (KeyPart::Value(v.clone()), included);
    let mut out: Vec<Interval> = match bounds {
        FieldBounds::Full => vec![Interval {
            from: None,
            to: None,
        }],
        FieldBounds::Point(v) => vec![turn(value(v, true), value(v, true))],
        FieldBounds::Cells(r) => r
            .iter()
            .map(|r| turn((KeyPart::Cell(r.0), true), (KeyPart::Cell(r.1), true)))
            .collect(),
        FieldBounds::Hashes(r) => r
            .iter()
            .map(|r| turn((KeyPart::Hash(r.0), true), (KeyPart::Hash(r.1), true)))
            .collect(),
        FieldBounds::Ranges(r) => r
            .iter()
            .map(|(lo, li, hi, hi_in)| turn(value(lo, *li), value(hi, *hi_in)))
            .collect(),
    };
    if down {
        out.reverse();
    }
    out
}

/// The first key that has these first fields and, behind them, the start of
/// this interval of the next field and of the first of each field after it.
/// Without an interval: the first key behind all with these first fields.
struct Target {
    prefix: Vec<KeyPart>,
    start: Option<usize>,
}

/// What the bounds say of a key.
enum Verdict {
    In,
    Skip(Target),
    Past,
}

/// A test on a key and the number of its document.
pub type Filter<'a> = Box<dyn Fn(&Key, usize) -> bool + 'a>;

/// A scan one work at a time over sorted entries.
pub struct IndexScan<'a> {
    entries: &'a [(&'a Key, usize)],
    fields: Vec<Vec<Interval>>,
    descending: &'a [bool],
    filter: Option<Filter<'a>>,
    /// One range of keys: the scan knows its end without looking at a key.
    single: bool,
    multikey: bool,
    at: usize,
    /// Where the next work seeks to; none: it steps on.
    pending: Option<Target>,
    seen: HashSet<usize>,
    counts: ScanCounts,
}

impl<'a> IndexScan<'a> {
    /// `entries` are in index order (`sort_entries`). `filter` turns keys away
    /// that the bounds let in. `multikey`: a document is handed on once only;
    /// without it, for each of its keys.
    pub fn new(
        entries: &'a [(&'a Key, usize)],
        bounds: &[FieldBounds],
        descending: &'a [bool],
        filter: Option<Filter<'a>>,
        multikey: bool,
    ) -> IndexScan<'a> {
        let down = |i: usize| descending.get(i).copied().unwrap_or(false);
        let fields: Vec<_> = bounds
            .iter()
            .enumerate()
            .map(|(i, b)| intervals(b, down(i)))
            .collect();
        // Points, then one interval, then open fields.
        let mut rest = fields
            .iter()
            .skip_while(|f| matches!(f.as_slice(), [i] if i.is_point()));
        let single = rest.next().is_none_or(|f| f.len() == 1)
            && rest.all(|f| matches!(f.as_slice(), [i] if i.is_open()));
        IndexScan {
            entries,
            fields,
            descending,
            filter,
            single,
            multikey,
            at: 0,
            pending: Some(Target {
                prefix: Vec::new(),
                start: Some(0),
            }),
            seen: HashSet::new(),
            counts: ScanCounts::default(),
        }
    }

    pub fn counts(&self) -> ScanCounts {
        self.counts
    }

    /// One work: at most one key is looked at.
    pub fn step(&mut self) -> Step {
        if self.counts.is_eof {
            return Step::Done;
        }
        self.counts.works += 1;
        if let Some(target) = self.pending.take() {
            self.counts.seeks += 1;
            if self.fields.iter().any(Vec::is_empty) {
                return self.finish();
            }
            self.at = self.seek(&target);
        }
        let entries = self.entries;
        let Some((key, doc)) = entries.get(self.at).copied() else {
            return self.finish();
        };
        match self.verdict(key) {
            Verdict::In => {
                self.counts.keys_examined += 1;
                self.at += 1;
                let passes = self.filter.as_ref().is_none_or(|f| f(key, doc));
                if passes && self.is_new(doc) {
                    self.counts.advanced += 1;
                    return Step::Advanced(doc);
                }
            }
            Verdict::Skip(target) => {
                self.counts.keys_examined += 1;
                self.pending = Some(target);
            }
            Verdict::Past => {
                self.counts.keys_examined += i64::from(!self.single);
                return self.finish();
            }
        }
        self.counts.need_time += 1;
        Step::NeedTime
    }

    fn finish(&mut self) -> Step {
        self.counts.is_eof = true;
        Step::Done
    }

    fn is_new(&mut self, doc: usize) -> bool {
        if !self.multikey {
            return true;
        }
        let new = self.seen.insert(doc);
        self.counts.dups_tested += 1;
        self.counts.dups_dropped += i64::from(!new);
        new
    }

    fn down(&self, field: usize) -> bool {
        self.descending.get(field).copied().unwrap_or(false)
    }

    fn verdict(&self, key: &[KeyPart]) -> Verdict {
        // Whether every field so far stands on the last value it may have.
        let mut at_end = true;
        for (i, (part, all)) in key.iter().zip(&self.fields).enumerate() {
            let down = self.down(i);
            let at = all.partition_point(|r| r.place(part, down) == Ordering::Greater);
            let start = match all.get(at) {
                None if at_end => return Verdict::Past,
                None => None,
                Some(r) if r.place(part, down) == Ordering::Less => Some(at),
                Some(r) => {
                    let ends = matches!(&r.to, Some((end, true)) if end == part);
                    at_end = at_end && ends && at + 1 == all.len();
                    continue;
                }
            };
            return Verdict::Skip(Target {
                prefix: key[..i].to_vec(),
                start,
            });
        }
        Verdict::In
    }

    /// The first entry from here on that is not before the target.
    fn seek(&self, target: &Target) -> usize {
        let prefix = &target.prefix;
        let before = |key: &Key| {
            for (i, (part, want)) in key.iter().zip(prefix).enumerate() {
                match part.cmp(want) {
                    Ordering::Equal => {}
                    order => return (order == Ordering::Less) != self.down(i),
                }
            }
            let Some(start) = target.start else {
                return true;
            };
            for (i, part) in key.iter().enumerate().skip(prefix.len()) {
                let interval = if i == prefix.len() { start } else { 0 };
                let Some(r) = self.fields.get(i).and_then(|f| f.get(interval)) else {
                    return false;
                };
                match &r.from {
                    _ if r.place(part, self.down(i)) == Ordering::Less => return true,
                    Some((from, _)) if from == part => {}
                    _ => return false,
                }
            }
            false
        };
        self.at + self.entries[self.at..].partition_point(|e| before(e.0))
    }
}
