//! What the server keeps about all held buckets together: their eras, and the sizes of the shared tables.

use std::collections::{BTreeMap, BTreeSet};

use super::memory::{places, small_table};
use super::note_tree::NoteTree;

/// An era with buckets.
const ERA: i64 = 48;
/// A remembered drop.
const DROP: i64 = 96;

/// A hash table that grows and does not shrink. Its places are of 8 bytes.
#[derive(Debug, Default)]
pub struct Table {
    count: usize,
    places: usize,
}

impl Table {
    /// Gives the bytes that it grew by.
    pub fn add(&mut self) -> i64 {
        let before = self.bytes();
        self.count += 1;
        self.places = self.places.max(places(self.count));
        self.bytes() - before
    }

    pub fn remove(&mut self) {
        self.count = self.count.saturating_sub(1);
    }

    pub fn bytes(&self) -> i64 {
        small_table(self.places)
    }

    pub fn count(&self) -> usize {
        self.count
    }
}

/// The tables of one part of the series.
#[derive(Debug, Default)]
pub struct Tables {
    /// Series with a held bucket, and held buckets.
    pub series: Table,
    pub buckets: Table,
    pub notes: NoteTree,
}

/// The eras. Each write to a stored bucket by something other than an insert begins a new one, and so does
/// each drop. A held bucket is of the era in which it was made or last looked at.
#[derive(Debug, Default)]
pub struct Ledger {
    era: u64,
    /// The held buckets of each era.
    buckets: BTreeMap<u64, i64>,
    /// The eras that drops began, as long as there are buckets of an earlier one.
    drops: BTreeSet<u64>,
    /// One entry for each held bucket.
    managed: Table,
}

/// `stateManagement`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Eras {
    pub managed: i64,
    pub current: i64,
    pub with_buckets: i64,
    pub drops: i64,
}

impl Ledger {
    pub fn report(&self) -> Eras {
        Eras {
            managed: self.managed.count() as i64,
            current: self.era as i64,
            with_buckets: self.buckets.len() as i64,
            drops: self.drops.len() as i64,
        }
    }

    pub fn bytes(&self) -> i64 {
        self.buckets.len() as i64 * ERA + self.drops.len() as i64 * DROP + self.managed.bytes()
    }

    /// A bucket is held from now on. Gives its era.
    pub fn enter(&mut self) -> u64 {
        self.managed.add();
        *self.buckets.entry(self.era).or_default() += 1;
        self.era
    }

    /// A bucket of this era is not held any more.
    pub fn leave(&mut self, era: u64) {
        self.managed.remove();
        self.take_from(era);
    }

    /// Brings a held bucket to the present era, and gives that.
    pub fn renew(&mut self, era: u64) -> u64 {
        if era != self.era {
            *self.buckets.entry(self.era).or_default() += 1;
            self.take_from(era);
        }
        self.era
    }

    fn take_from(&mut self, era: u64) {
        let Some(count) = self.buckets.get_mut(&era) else {
            return;
        };
        *count -= 1;
        if *count > 0 {
            return;
        }
        self.buckets.remove(&era);
        match self.buckets.keys().next() {
            Some(first) => self.drops = self.drops.split_off(&(first + 1)),
            None => self.drops.clear(),
        }
    }

    /// A stored bucket was written or deleted; two when it got another metaField value: it left one series and
    /// came to another. Each says whether that series holds it; if not, it has an entry until all is done.
    pub fn write(&mut self, are_held: &[bool]) {
        let entries = are_held.iter().filter(|is_held| !**is_held).count();
        self.era += (are_held.len() + entries) as u64;
        (0..entries).for_each(|_| {
            self.managed.add();
        });
        (0..entries).for_each(|_| self.managed.remove());
    }

    /// A collection or a database was dropped.
    pub fn drop_begins(&mut self) {
        self.era += 1;
        self.drops.insert(self.era);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eras_follow_the_buckets() {
        let mut ledger = Ledger::default();
        let a = ledger.enter();
        let b = ledger.enter();
        ledger.drop_begins();
        let state = |ledger: &Ledger| {
            let eras = ledger.report();
            (eras.managed, eras.current, eras.with_buckets, eras.drops)
        };
        assert_eq!(state(&ledger), (2, 1, 1, 1));
        let a = ledger.renew(a);
        assert_eq!(state(&ledger), (2, 1, 2, 1));
        ledger.write(&[true]);
        ledger.write(&[false]);
        assert_eq!(state(&ledger), (2, 4, 2, 1));
        let b = ledger.renew(b);
        assert_eq!(state(&ledger), (2, 4, 2, 0));
        ledger.leave(a);
        ledger.leave(b);
        assert_eq!(state(&ledger), (0, 4, 0, 0));
        assert_eq!(ledger.bytes(), 56);
    }
}
