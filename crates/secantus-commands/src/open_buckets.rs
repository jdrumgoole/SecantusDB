//! The bucket catalog's sets of buckets: a collection's open and archived
//! ones, and those of a collection since cleared.
//!
//! One insert can open a bucket for each of its 100,000 measurements, and
//! every step for one measurement asks these sets a question: the bucket of
//! this id, the open buckets of this series, the one idle longest, the eras
//! still in use. Each is an index here, as each is in mongod's stripes; a
//! search of the whole set per measurement made such an insert take minutes
//! (#3118).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::{Index, IndexMut};

use bson::oid::ObjectId;

use crate::bucket_memory::{key_hash, stripe_of};

/// What the sets need to know of a bucket.
pub(crate) trait Indexed {
    fn id(&self) -> ObjectId;
    fn series(&self) -> &[u8];
    fn stripe(&self) -> usize;
    fn era(&self) -> u64;
    fn era_mut(&mut self) -> &mut u64;
    fn idle_since(&self) -> Option<u64>;
    fn idle_since_mut(&mut self) -> &mut Option<u64>;
}

/// How many of something hold each era.
#[derive(Default)]
pub(crate) struct Eras(BTreeMap<u64, usize>);

impl Eras {
    fn add(&mut self, era: u64) {
        *self.0.entry(era).or_default() += 1;
    }

    fn remove(&mut self, era: u64) {
        if let Some(n) = self.0.get_mut(&era) {
            *n -= 1;
            if *n == 0 {
                self.0.remove(&era);
            }
        }
    }

    /// The eras held, the oldest first.
    pub(crate) fn iter(&self) -> impl Iterator<Item = u64> + '_ {
        self.0.keys().copied()
    }
}

/// A collection's open buckets, in the order they were opened. A bucket's
/// place, which `push` gives, is its own for as long as it is open.
///
/// An index covers a bucket's id, series, stripe, era and idle mark: the
/// first three never change, and the last two only through
/// [`Self::set_era`] and [`Self::set_idle`].
pub(crate) struct OpenBuckets<B> {
    buckets: BTreeMap<u64, B>,
    next: u64,
    by_id: HashMap<ObjectId, u64>,
    by_series: HashMap<Vec<u8>, BTreeSet<u64>>,
    /// `(stripe, idle since)`.
    idle: BTreeMap<(usize, u64), u64>,
    eras: Eras,
}

impl<B> Default for OpenBuckets<B> {
    fn default() -> Self {
        OpenBuckets {
            buckets: BTreeMap::new(),
            next: 0,
            by_id: HashMap::new(),
            by_series: HashMap::new(),
            idle: BTreeMap::new(),
            eras: Eras::default(),
        }
    }
}

impl<B: Indexed> OpenBuckets<B> {
    pub(crate) fn push(&mut self, bucket: B) -> u64 {
        let at = self.next;
        self.next += 1;
        self.by_id.insert(bucket.id(), at);
        self.by_series
            .entry(bucket.series().to_vec())
            .or_default()
            .insert(at);
        if let Some(since) = bucket.idle_since() {
            self.idle.insert((bucket.stripe(), since), at);
        }
        self.eras.add(bucket.era());
        self.buckets.insert(at, bucket);
        at
    }

    /// Take out the bucket at `at`, which must be open.
    pub(crate) fn remove(&mut self, at: u64) -> B {
        let bucket = self.buckets.remove(&at).expect("the bucket is open");
        if self.by_id.get(&bucket.id()) == Some(&at) {
            self.by_id.remove(&bucket.id());
        }
        if let Some(of_series) = self.by_series.get_mut(bucket.series()) {
            of_series.remove(&at);
            if of_series.is_empty() {
                self.by_series.remove(bucket.series());
            }
        }
        if let Some(since) = bucket.idle_since() {
            self.idle.remove(&(bucket.stripe(), since));
        }
        self.eras.remove(bucket.era());
        bucket
    }

    /// The place of the bucket with this id.
    pub(crate) fn position(&self, id: &ObjectId) -> Option<u64> {
        self.by_id.get(id).copied()
    }

    /// The places of a series' buckets, the first opened first.
    pub(crate) fn of_series(&self, series: &[u8]) -> Vec<u64> {
        self.by_series
            .get(series)
            .map_or_else(Vec::new, |places| places.iter().copied().collect())
    }

    /// The bucket of `stripe` idle longest: since when, and its place.
    pub(crate) fn oldest_idle(&self, stripe: usize) -> Option<(u64, u64)> {
        self.idle
            .range((stripe, 0)..=(stripe, u64::MAX))
            .next()
            .map(|((_, since), at)| (*since, *at))
    }

    pub(crate) fn set_idle(&mut self, at: u64, since: Option<u64>) {
        let bucket = &mut self[at];
        let stripe = bucket.stripe();
        let before = std::mem::replace(bucket.idle_since_mut(), since);
        if let Some(before) = before {
            self.idle.remove(&(stripe, before));
        }
        if let Some(since) = since {
            self.idle.insert((stripe, since), at);
        }
    }

    pub(crate) fn set_era(&mut self, at: u64, era: u64) {
        let before = std::mem::replace(self[at].era_mut(), era);
        if before != era {
            self.eras.remove(before);
            self.eras.add(era);
        }
    }

    pub(crate) fn eras(&self) -> &Eras {
        &self.eras
    }

    pub(crate) fn len(&self) -> usize {
        self.buckets.len()
    }

    pub(crate) fn has_series(&self, series: &[u8]) -> bool {
        self.by_series.contains_key(series)
    }

    /// How many series have an open bucket.
    pub(crate) fn series_len(&self) -> usize {
        self.by_series.len()
    }

    /// The series that have an open bucket.
    pub(crate) fn series(&self) -> impl Iterator<Item = &Vec<u8>> {
        self.by_series.keys()
    }

    /// How many open buckets are idle.
    pub(crate) fn idle_len(&self) -> usize {
        self.idle.len()
    }

    pub(crate) fn into_buckets(self) -> impl Iterator<Item = B> {
        self.buckets.into_values()
    }
}

impl<B> Index<u64> for OpenBuckets<B> {
    type Output = B;
    fn index(&self, at: u64) -> &B {
        &self.buckets[&at]
    }
}

impl<B> IndexMut<u64> for OpenBuckets<B> {
    fn index_mut(&mut self, at: u64) -> &mut B {
        self.buckets.get_mut(&at).expect("the bucket is open")
    }
}

/// A collection's archived buckets, by series and window start
/// (`stripe.archivedBuckets`).
#[derive(Default)]
pub(crate) struct ArchivedBuckets {
    by_slot: BTreeMap<Slot, ObjectId>,
    /// `(stripe, series hash, window start, series)`: the order a stripe
    /// closes them in, the greatest first.
    by_stripe: BTreeSet<(usize, u64, i64, Vec<u8>)>,
    by_id: HashMap<ObjectId, Vec<Slot>>,
}

/// A series and the start of a bucket's window.
pub(crate) type Slot = (Vec<u8>, i64);

impl ArchivedBuckets {
    fn order(uuid: &[u8], series: &[u8], start: i64) -> (usize, u64, i64, Vec<u8>) {
        (
            stripe_of(uuid, series),
            key_hash(uuid, series),
            start,
            series.to_vec(),
        )
    }

    /// Archive a bucket, unless its slot is taken: whether it was archived.
    pub(crate) fn insert(&mut self, uuid: &[u8], slot: Slot, id: ObjectId) -> bool {
        let order = Self::order(uuid, &slot.0, slot.1);
        match self.by_slot.entry(slot) {
            std::collections::btree_map::Entry::Vacant(e) => {
                self.by_id.entry(id).or_default().push(e.key().clone());
                e.insert(id);
                self.by_stripe.insert(order);
                true
            }
            std::collections::btree_map::Entry::Occupied(_) => false,
        }
    }

    pub(crate) fn remove(&mut self, uuid: &[u8], slot: &Slot) -> bool {
        let Some(id) = self.by_slot.remove(slot) else {
            return false;
        };
        self.by_stripe.remove(&Self::order(uuid, &slot.0, slot.1));
        if let Some(slots) = self.by_id.get_mut(&id) {
            slots.retain(|held| held != slot);
            if slots.is_empty() {
                self.by_id.remove(&id);
            }
        }
        true
    }

    /// The series' last bucket to start at or before `t`: its start and id.
    pub(crate) fn last_before(&self, series: &[u8], t: i64) -> Option<(i64, ObjectId)> {
        self.by_slot
            .range((series.to_vec(), i64::MIN)..=(series.to_vec(), t))
            .next_back()
            .map(|((_, start), id)| (*start, *id))
    }

    /// The slots that hold the bucket with this id.
    pub(crate) fn slots_of(&self, id: &ObjectId) -> Vec<Slot> {
        self.by_id.get(id).cloned().unwrap_or_default()
    }

    /// The first bucket `stripe` closes: its series' hash and its slot.
    pub(crate) fn first_to_close(&self, stripe: usize) -> Option<(u64, Slot)> {
        self.by_stripe
            .range((stripe, 0, i64::MIN, Vec::new())..(stripe + 1, 0, i64::MIN, Vec::new()))
            .next_back()
            .map(|(_, hash, start, series)| (*hash, (series.clone(), *start)))
    }

    /// Each archived bucket's series.
    pub(crate) fn series(&self) -> impl Iterator<Item = &Vec<u8>> {
        self.by_slot.keys().map(|(series, _)| series)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct B(ObjectId, Vec<u8>, u64, Option<u64>);

    impl Indexed for B {
        fn id(&self) -> ObjectId {
            self.0
        }
        fn series(&self) -> &[u8] {
            &self.1
        }
        fn stripe(&self) -> usize {
            3
        }
        fn era(&self) -> u64 {
            self.2
        }
        fn era_mut(&mut self) -> &mut u64 {
            &mut self.2
        }
        fn idle_since(&self) -> Option<u64> {
            self.3
        }
        fn idle_since_mut(&mut self) -> &mut Option<u64> {
            &mut self.3
        }
    }

    #[test]
    fn every_index_follows_its_bucket() {
        let mut open = OpenBuckets::default();
        let ids: Vec<ObjectId> = (0..4).map(|_| ObjectId::new()).collect();
        let at: Vec<u64> = (0..4)
            .map(|i| open.push(B(ids[i], vec![(i % 2) as u8], 1, None)))
            .collect();
        assert_eq!(open.of_series(&[0]), [at[0], at[2]]);
        assert_eq!(open.position(&ids[3]), Some(at[3]));
        open.set_idle(at[2], Some(9));
        open.set_idle(at[1], Some(7));
        assert_eq!(open.oldest_idle(3), Some((7, at[1])));
        assert_eq!(open.oldest_idle(4), None);
        open.set_idle(at[1], None);
        open.set_era(at[0], 5);
        assert_eq!(open.eras().iter().collect::<Vec<_>>(), [1, 5]);
        assert_eq!(open.oldest_idle(3), Some((9, at[2])));
        open.remove(at[2]);
        assert_eq!(open.oldest_idle(3), None);
        assert_eq!(open.of_series(&[0]), [at[0]]);
        assert_eq!(open.position(&ids[2]), None);
        open.remove(at[0]);
        assert_eq!(open.eras().iter().collect::<Vec<_>>(), [1]);
        assert_eq!(open.len(), 2);
        // A place is never given twice.
        assert!(open.push(B(ids[0], vec![0], 1, None)) > at[3]);
    }

    #[test]
    fn archived_buckets_close_by_stripe() {
        let uuid = [7u8; 16];
        let mut archived = ArchivedBuckets::default();
        for n in 0..200u32 {
            let slot = (n.to_le_bytes().to_vec(), i64::from(n));
            assert!(archived.insert(&uuid, slot.clone(), ObjectId::new()));
            assert!(!archived.insert(&uuid, slot, ObjectId::new()));
        }
        for stripe in 0..32 {
            let want = archived
                .by_slot
                .keys()
                .filter(|(series, _)| stripe_of(&uuid, series) == stripe)
                .map(|(series, start)| (key_hash(&uuid, series), *start, series.clone()))
                .max();
            let got = archived
                .first_to_close(stripe)
                .map(|(hash, (series, start))| (hash, start, series));
            assert_eq!(got, want);
        }
        let slot = (5u32.to_le_bytes().to_vec(), 5);
        assert!(archived.last_before(&slot.0, 4).is_none());
        assert_eq!(archived.last_before(&slot.0, 9).unwrap().0, 5);
        assert!(archived.remove(&uuid, &slot) && !archived.remove(&uuid, &slot));
        assert_eq!(archived.by_stripe.len(), 199);
        assert_eq!(archived.by_id.len(), 199);
    }
}
