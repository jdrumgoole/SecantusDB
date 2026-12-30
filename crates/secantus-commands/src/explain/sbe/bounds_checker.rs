//! `IndexBoundsChecker` (`query/compiler/physical_model/index_bounds/
//! index_bounds.cpp`) and the scan loop of `GenericIndexScanStage`
//! (`exec/sbe/stages/ix_scan.cpp`), ported from mongod 8.2.11 (RM-543,
//! RM-861): an `ixscan_generic` reads key after key, asks the checker where
//! each one stands against the bounds of every field, and either returns
//! it, seeks to the start the checker names or stops.
//!
//! The bounds are held as the checker holds them: per field, intervals in
//! the scan's order (`start` before `end` along the field's expected
//! direction, which is the key pattern's direction times the scan's).

use crate::index_bytes::{self, Edge};
use bson::Bson;
use secantus_core::order::cmp as bson_cmp;
use std::cmp::Ordering;

/// An `Interval` of the bounds, in scan order.
#[derive(Clone, Debug)]
pub(crate) struct Interval {
    pub start: Bson,
    pub end: Bson,
    pub start_incl: bool,
    pub end_incl: bool,
}

impl Interval {
    /// `Interval::isPoint`: both ends the same value, both inclusive.
    fn is_point(&self) -> bool {
        self.start_incl && self.end_incl && bson_cmp(&self.start, &self.end) == Ordering::Equal
    }
}

/// An `IndexBounds` and what the checker needs of the index and the scan.
#[derive(Clone, Debug)]
pub(crate) struct GenericBounds {
    /// Each field's intervals, in scan order.
    pub fields: Vec<Vec<Interval>>,
    /// Each key field is stored descending (its KeyString is inverted).
    pub descending: Vec<bool>,
    /// The scan runs backward.
    pub backward: bool,
}

/// `IndexSeekPoint`.
#[derive(Clone, Debug, Default)]
pub(crate) struct SeekPoint {
    pub prefix_len: usize,
    pub first_exclusive: i64,
    pub key_prefix: Vec<Bson>,
    pub key_suffix: Vec<Bson>,
}

/// `IndexBoundsChecker::KeyState`.
#[derive(Debug)]
pub(crate) enum KeyState {
    Valid,
    MustAdvance(SeekPoint),
    Done,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Location {
    Behind,
    Within,
    Ahead,
}

fn sgn(o: Ordering) -> i32 {
    match o {
        Ordering::Less => -1,
        Ordering::Equal => 0,
        Ordering::Greater => 1,
    }
}

/// `intervalCmp`: where `key` stands against `interval` along `direction`.
fn interval_cmp(interval: &Interval, key: &Bson, direction: i32) -> Location {
    let c = sgn(bson_cmp(key, &interval.start));
    if !(c == direction || (c == 0 && interval.start_incl)) {
        return Location::Behind;
    }
    let c = sgn(bson_cmp(key, &interval.end));
    if !(c == -direction || (c == 0 && interval.end_incl)) {
        return Location::Ahead;
    }
    Location::Within
}

/// `IndexBoundsChecker::findIntervalForField`: the left-most interval the
/// key is not ahead of (a binary search, the intervals being in order), and
/// where the key stands against it.
fn find_interval(key: &Bson, intervals: &[Interval], direction: i32) -> (Location, usize) {
    let ahead = |i: &Interval| interval_cmp(i, key, direction) == Location::Ahead;
    let at = intervals.partition_point(ahead);
    match intervals.get(at) {
        Some(interval) => (interval_cmp(interval, key, direction), at),
        None => (Location::Ahead, 0),
    }
}

/// `IndexBoundsChecker`.
pub(crate) struct Checker<'a> {
    bounds: &'a GenericBounds,
    cur: Vec<usize>,
    expected: Vec<i32>,
    /// The values of the key last checked.
    key_values: Vec<Bson>,
}

impl<'a> Checker<'a> {
    pub fn new(bounds: &'a GenericBounds) -> Checker<'a> {
        let back = if bounds.backward { -1 } else { 1 };
        Checker {
            cur: vec![0; bounds.fields.len()],
            expected: bounds
                .descending
                .iter()
                .map(|d| if *d { -back } else { back })
                .collect(),
            key_values: Vec::new(),
            bounds,
        }
    }

    /// `getStartSeekPoint`: `None` when a field has no interval.
    pub fn start_seek_point(&self) -> Option<SeekPoint> {
        let n = self.bounds.fields.len();
        let mut out = SeekPoint {
            prefix_len: 0,
            first_exclusive: -1,
            key_prefix: Vec::new(),
            key_suffix: vec![Bson::Null; n],
        };
        for i in (0..n).rev() {
            let first = self.bounds.fields[i].first()?;
            out.key_suffix[i] = first.start.clone();
            if !first.start_incl {
                out.first_exclusive = i as i64;
            }
        }
        Some(out)
    }

    /// `findLeftmostProblem`.
    fn leftmost_problem(&self) -> Option<(usize, Location)> {
        for i in 0..self.cur.len() {
            let interval = &self.bounds.fields[i][self.cur[i]];
            let at = interval_cmp(interval, &self.key_values[i], self.expected[i]);
            if at != Location::Within {
                return Some((i, at));
            }
        }
        None
    }

    /// `spaceLeftToAdvance`.
    fn space_left_to_advance(&self, fields_to_check: usize) -> bool {
        for i in 0..fields_to_check {
            if self.cur[i] != self.bounds.fields[i].len() - 1 {
                return true;
            }
            let ival = &self.bounds.fields[i][self.cur[i]];
            if !ival.end_incl {
                return true;
            }
            if -self.expected[i] == sgn(bson_cmp(&self.key_values[i], &ival.end)) {
                return true;
            }
        }
        false
    }

    /// The seek point at the start of the current intervals from field
    /// `from` on, after `key`'s first `from` values.
    fn seek_to_current(&self, key: &[Bson], from: usize) -> SeekPoint {
        let n = self.cur.len();
        let mut out = SeekPoint {
            prefix_len: from,
            first_exclusive: -1,
            key_prefix: key.to_vec(),
            key_suffix: vec![Bson::Null; n],
        };
        for j in (from..n).rev() {
            let interval = &self.bounds.fields[j][self.cur[j]];
            out.key_suffix[j] = interval.start.clone();
            if !interval.start_incl {
                out.first_exclusive = j as i64;
            }
        }
        out
    }

    /// `checkKey`.
    pub fn check_key(&mut self, key: &[Bson]) -> KeyState {
        let n = self.cur.len();
        self.key_values = key.to_vec();
        let Some((mut first, mut orientation)) = self.leftmost_problem() else {
            return KeyState::Valid;
        };
        if orientation == Location::Behind {
            // Our current interval could be wrong: start every interval
            // from this field to the right over and try again.
            for c in &mut self.cur[first..] {
                *c = 0;
            }
            match self.leftmost_problem() {
                None => return KeyState::Valid,
                Some((f, o)) => (first, orientation) = (f, o),
            }
        }
        if orientation == Location::Behind {
            return KeyState::MustAdvance(self.seek_to_current(key, first));
        }
        debug_assert_eq!(orientation, Location::Ahead);
        while first < n {
            let (where_, at) = find_interval(
                &self.key_values[first],
                &self.bounds.fields[first],
                self.expected[first],
            );
            match where_ {
                Location::Within => {
                    self.cur[first] = at;
                    first += 1;
                }
                Location::Behind => {
                    self.cur[first] = at;
                    for c in &mut self.cur[first + 1..] {
                        *c = 0;
                    }
                    return KeyState::MustAdvance(self.seek_to_current(key, first));
                }
                Location::Ahead => {
                    // Past the last interval: the fields to the left must
                    // move on, unless they have no room left.
                    if !self.space_left_to_advance(first) {
                        return KeyState::Done;
                    }
                    let out = SeekPoint {
                        prefix_len: first,
                        first_exclusive: first as i64 - 1,
                        key_prefix: key.to_vec(),
                        key_suffix: vec![Bson::Null; n],
                    };
                    for c in &mut self.cur[first..] {
                        *c = 0;
                    }
                    return KeyState::MustAdvance(out);
                }
            }
        }
        KeyState::Valid
    }

    /// The end of the last field's current interval and whether it is
    /// inclusive, with the values of the key's other fields: what
    /// `checkKeyWithEndPosition` builds the end key from, `None` when the
    /// last field is a single point.
    pub fn end_position(&self) -> Option<(Vec<&Bson>, bool)> {
        let last = self.bounds.fields.last()?;
        if last.len() == 1 && last[0].is_point() {
            return None;
        }
        let n = self.key_values.len();
        let mut values: Vec<&Bson> = self.key_values[..n - 1].iter().collect();
        let interval = &last[*self.cur.last()?];
        values.push(&interval.end);
        Some((values, interval.end_incl))
    }
}

/// `makeKeyStringFromSeekPointForSeek`: the KeyString (as this server's
/// `encode_key` writes it) the cursor seeks to.
pub(crate) fn seek_key(point: &SeekPoint, bounds: &GenericBounds) -> Option<Vec<u8>> {
    let inclusive = point.first_exclusive < 0;
    let forward = !bounds.backward;
    let before = forward == inclusive;
    let end = if point.first_exclusive >= 0 {
        point.first_exclusive as usize + 1
    } else {
        point.key_suffix.len()
    };
    let mut parts: Vec<(&Bson, bool)> = Vec::new();
    for (i, &desc) in bounds.descending.iter().enumerate().take(point.prefix_len) {
        parts.push((point.key_prefix.get(i)?, desc));
    }
    for (i, &desc) in bounds
        .descending
        .iter()
        .enumerate()
        .take(end)
        .skip(point.prefix_len)
    {
        parts.push((&point.key_suffix[i], desc));
    }
    let edge = if before { Edge::Before } else { Edge::After };
    index_bytes::key(&parts, edge, None).ok()
}

/// The end key of `checkKeyWithEndPosition`: the key's leading values and
/// the end of the last field's interval, inclusively (`kEnd`) or with the
/// discriminator that sorts it before (forward) or after (backward) its
/// entries.
pub(crate) fn end_key(
    values: &[&Bson],
    inclusive: bool,
    bounds: &GenericBounds,
) -> Option<Vec<u8>> {
    let parts: Vec<(&Bson, bool)> = values
        .iter()
        .zip(&bounds.descending)
        .map(|(v, d)| (*v, *d))
        .collect();
    let edge = match (inclusive, bounds.backward) {
        (true, _) => Edge::Exact,
        (false, false) => Edge::Before,
        (false, true) => Edge::After,
    };
    index_bytes::key(&parts, edge, None).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn closed(a: i32, b: i32) -> Interval {
        Interval {
            start: Bson::Int32(a),
            end: Bson::Int32(b),
            start_incl: true,
            end_incl: true,
        }
    }

    #[test]
    fn a_key_in_a_gap_asks_to_advance_to_the_next_interval() {
        let bounds = GenericBounds {
            fields: vec![vec![closed(1, 2), closed(5, 6)]],
            descending: vec![false],
            backward: false,
        };
        let mut c = Checker::new(&bounds);
        assert!(matches!(c.check_key(&[Bson::Int32(2)]), KeyState::Valid));
        match c.check_key(&[Bson::Int32(3)]) {
            KeyState::MustAdvance(p) => {
                assert_eq!(p.prefix_len, 0);
                assert_eq!(p.key_suffix[0], Bson::Int32(5));
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(c.check_key(&[Bson::Int32(7)]), KeyState::Done));
    }
}
