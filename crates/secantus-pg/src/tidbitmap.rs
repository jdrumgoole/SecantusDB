//! PostgreSQL's TID bitmap page table (`src/backend/nodes/tidbitmap.c`,
//! PostgreSQL 15), as far as EXPLAIN ANALYZE reads it (RP-384): which of
//! a Bitmap Heap Scan's pages stay exact and which go lossy once the
//! bitmap outgrows `work_mem`.
//!
//! The bitmap holds one `PagetableEntry` per heap page, in a `simplehash.h`
//! table keyed by block number. Past `maxentries` entries, `tbm_lossify`
//! walks that table from where it last stopped and folds exact pages into
//! lossy chunk headers (one per `PAGES_PER_CHUNK` pages) until it is back
//! at half. Which pages it folds depends on the hash table's slot order --
//! `murmurhash32` of the block, linear probing with Robin Hood insertion,
//! backward-shift deletion, growth by doubling -- so the table is ported
//! slot for slot: a lossy count from any other walk order would be a
//! plausible number, not PostgreSQL's. Tuple bits of exact pages are not
//! kept: EXPLAIN counts pages, and a lossy page's tuples are every tuple
//! on it.

/// `PAGES_PER_CHUNK`: `BLCKSZ / 32` heap pages per lossy chunk.
const PAGES_PER_CHUNK: u32 = 8192 / 32;
/// `WORDS_PER_CHUNK`: 64-bit words for one chunk's page bits.
const WORDS_PER_CHUNK: usize = (PAGES_PER_CHUNK as usize).div_ceil(64);
/// `sizeof(PagetableEntry)` on a 64-bit build (a block number, three
/// flag bytes and `Max(WORDS_PER_PAGE, WORDS_PER_CHUNK)` = 5 words: 48
/// bytes) plus the two pointers `tbm_calculate_entries` charges per entry.
const ENTRY_BYTES: f64 = 48.0 + 8.0 + 8.0;

/// `tbm_calculate_entries`: the entries `maxbytes` holds.
pub(crate) fn calculate_entries(maxbytes: f64) -> i32 {
    let n = (maxbytes / ENTRY_BYTES) as i64;
    n.min(i64::from(i32::MAX) - 1).max(16) as i32
}

/// `murmurhash32`, the page table's `SH_HASH_KEY`.
fn murmurhash32(data: u32) -> u32 {
    let mut h = data;
    h ^= h >> 16;
    h = h.wrapping_mul(0x85eb_ca6b);
    h ^= h >> 13;
    h = h.wrapping_mul(0xc2b2_ae35);
    h ^= h >> 16;
    h
}

#[derive(Debug, Clone, Default)]
struct Entry {
    blockno: u32,
    /// `status == SH_STATUS_IN_USE`.
    in_use: bool,
    /// A lossy chunk header.
    ischunk: bool,
    /// A chunk header's page bits.
    words: [u64; WORDS_PER_CHUNK],
}

impl Entry {
    /// The `MemSet` callers do on a fresh entry, keeping its status.
    fn reset(&mut self, blockno: u32, ischunk: bool) {
        self.blockno = blockno;
        self.ischunk = ischunk;
        self.words = [0; WORDS_PER_CHUNK];
    }
}

const SH_FILLFACTOR: f64 = 0.9;
const SH_MAX_FILLFACTOR: f64 = 0.98;
const SH_GROW_MAX_DIB: u32 = 25;
const SH_GROW_MAX_MOVE: i32 = 150;
const SH_GROW_MIN_FILLFACTOR: f64 = 0.1;
const SH_MAX_SIZE: u64 = (u32::MAX as u64) + 1;

/// `simplehash.h`'s table, as `tidbitmap.c` instantiates it (`pagetable`,
/// no stored hash).
struct PageTable {
    data: Vec<Entry>,
    size: u64,
    sizemask: u32,
    grow_threshold: u32,
    members: u32,
}

/// `SH_ITERATOR`.
struct Iter {
    cur: u32,
    end: u32,
    done: bool,
}

impl PageTable {
    /// `SH_COMPUTE_SIZE`.
    fn compute_size(newsize: u64) -> u64 {
        newsize.max(2).next_power_of_two()
    }

    /// `SH_CREATE`.
    fn create(nelements: u32) -> Self {
        let size = (SH_MAX_SIZE as f64).min(f64::from(nelements) / SH_FILLFACTOR) as u64;
        let size = Self::compute_size(size);
        let mut t = PageTable {
            data: vec![Entry::default(); size as usize],
            size: 0,
            sizemask: 0,
            grow_threshold: 0,
            members: 0,
        };
        t.update_parameters(size);
        t
    }

    /// `SH_UPDATE_PARAMETERS`.
    fn update_parameters(&mut self, newsize: u64) {
        let size = Self::compute_size(newsize);
        self.size = size;
        self.sizemask = (size - 1) as u32;
        let fill = if size == SH_MAX_SIZE {
            SH_MAX_FILLFACTOR
        } else {
            SH_FILLFACTOR
        };
        self.grow_threshold = (size as f64 * fill) as u32;
    }

    fn initial_bucket(&self, hash: u32) -> u32 {
        hash & self.sizemask
    }

    fn next(&self, cur: u32) -> u32 {
        cur.wrapping_add(1) & self.sizemask
    }

    fn prev(&self, cur: u32) -> u32 {
        cur.wrapping_sub(1) & self.sizemask
    }

    /// `SH_DISTANCE_FROM_OPTIMAL`.
    fn distance(&self, optimal: u32, bucket: u32) -> u32 {
        if optimal <= bucket {
            bucket - optimal
        } else {
            (self.size as u32)
                .wrapping_add(bucket)
                .wrapping_sub(optimal)
        }
    }

    /// `SH_GROW`: copy into a table of `newsize`, starting at the first
    /// slot that is empty or holds an entry at its optimal bucket -- as
    /// PostgreSQL does, judged by the NEW mask.
    fn grow(&mut self, newsize: u64) {
        let oldsize = self.size;
        let old = std::mem::take(&mut self.data);
        self.update_parameters(newsize);
        self.data = vec![Entry::default(); self.size as usize];
        let mut startelem = 0u64;
        for (i, e) in old.iter().enumerate() {
            if !e.in_use || self.initial_bucket(murmurhash32(e.blockno)) as usize == i {
                startelem = i as u64;
                break;
            }
        }
        let mut copyelem = startelem;
        for _ in 0..oldsize {
            let e = &old[copyelem as usize];
            if e.in_use {
                let mut cur = self.initial_bucket(murmurhash32(e.blockno));
                while self.data[cur as usize].in_use {
                    cur = self.next(cur);
                }
                self.data[cur as usize] = e.clone();
            }
            copyelem += 1;
            if copyelem >= oldsize {
                copyelem = 0;
            }
        }
    }

    /// `SH_INSERT`: the slot `key` is in, and whether it was there. A new
    /// entry's fields are reset to `key`'s, as every caller's `MemSet` does.
    fn insert(&mut self, key: u32) -> (usize, bool) {
        let hash = murmurhash32(key);
        'restart: loop {
            let mut insertdist: u32 = 0;
            if self.members >= self.grow_threshold {
                assert!(self.size != SH_MAX_SIZE, "hash table size exceeded");
                self.grow(self.size * 2);
            }
            let startelem = self.initial_bucket(hash);
            let mut curelem = startelem;
            loop {
                let entry = &self.data[curelem as usize];
                if !entry.in_use {
                    self.members += 1;
                    let e = &mut self.data[curelem as usize];
                    e.in_use = true;
                    e.reset(key, false);
                    return (curelem as usize, false);
                }
                if entry.blockno == key {
                    return (curelem as usize, true);
                }
                let curoptimal = self.initial_bucket(murmurhash32(entry.blockno));
                let curdist = self.distance(curoptimal, curelem);
                if insertdist > curdist {
                    // Robin Hood: shift the run forward by one to the next
                    // empty slot, and take this one.
                    let mut emptyelem = curelem;
                    let mut emptydist: i32 = 0;
                    loop {
                        emptyelem = self.next(emptyelem);
                        if !self.data[emptyelem as usize].in_use {
                            break;
                        }
                        emptydist += 1;
                        if emptydist > SH_GROW_MAX_MOVE
                            && f64::from(self.members) / self.size as f64 >= SH_GROW_MIN_FILLFACTOR
                        {
                            self.grow_threshold = 0;
                            continue 'restart;
                        }
                    }
                    let mut last = emptyelem;
                    let mut moveelem = emptyelem;
                    while moveelem != curelem {
                        moveelem = self.prev(moveelem);
                        self.data[last as usize] = self.data[moveelem as usize].clone();
                        last = moveelem;
                    }
                    self.members += 1;
                    let e = &mut self.data[curelem as usize];
                    e.in_use = true;
                    e.reset(key, false);
                    return (curelem as usize, false);
                }
                curelem = self.next(curelem);
                insertdist += 1;
                if insertdist > SH_GROW_MAX_DIB
                    && f64::from(self.members) / self.size as f64 >= SH_GROW_MIN_FILLFACTOR
                {
                    self.grow_threshold = 0;
                    continue 'restart;
                }
            }
        }
    }

    /// `SH_LOOKUP`.
    fn lookup(&self, key: u32) -> Option<usize> {
        let mut cur = self.initial_bucket(murmurhash32(key));
        loop {
            let e = &self.data[cur as usize];
            if !e.in_use {
                return None;
            }
            if e.blockno == key {
                return Some(cur as usize);
            }
            cur = self.next(cur);
        }
    }

    /// `SH_DELETE`, with its backward shift.
    fn delete(&mut self, key: u32) -> bool {
        let mut cur = self.initial_bucket(murmurhash32(key));
        loop {
            let e = &self.data[cur as usize];
            if !e.in_use {
                return false;
            }
            if e.blockno == key {
                self.members -= 1;
                let mut last = cur;
                loop {
                    cur = self.next(cur);
                    let c = self.data[cur as usize].clone();
                    if !c.in_use || self.initial_bucket(murmurhash32(c.blockno)) == cur {
                        self.data[last as usize].in_use = false;
                        break;
                    }
                    self.data[last as usize] = c;
                    last = cur;
                }
                return true;
            }
            cur = self.next(cur);
        }
    }

    /// `SH_START_ITERATE_AT`: backwards from `at`.
    fn start_iterate_at(&self, at: u32) -> Iter {
        let cur = at & self.sizemask;
        Iter {
            cur,
            end: cur,
            done: false,
        }
    }

    /// `SH_ITERATE`: the next slot in use, walking backwards. It reads the
    /// table as it stands, so an insert that grows the table mid-walk
    /// moves the walk as it moves PostgreSQL's.
    fn iterate(&self, it: &mut Iter) -> Option<usize> {
        while !it.done {
            let at = it.cur as usize;
            it.cur = it.cur.wrapping_sub(1) & self.sizemask;
            if (it.cur & self.sizemask) == (it.end & self.sizemask) {
                it.done = true;
            }
            if self.data[at].in_use {
                return Some(at);
            }
        }
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Status {
    Empty,
    OnePage,
    Hash,
}

/// Where a page's entry lives: `entry1`, or a slot of the table.
enum Slot {
    One,
    Table(usize),
}

/// A `TIDBitmap` as one Bitmap Index Scan (or a BitmapOr of them, which
/// shares one) builds it, page by page.
pub(crate) struct TidBitmap {
    status: Status,
    entry1: Entry,
    table: Option<PageTable>,
    nentries: i32,
    maxentries: i32,
    npages: i32,
    nchunks: i32,
    lossify_start: u32,
}

impl TidBitmap {
    /// `tbm_create(work_mem * 1024L)`.
    pub(crate) fn new(maxbytes: f64) -> Self {
        TidBitmap {
            status: Status::Empty,
            entry1: Entry::default(),
            table: None,
            nentries: 0,
            maxentries: calculate_entries(maxbytes),
            npages: 0,
            nchunks: 0,
            lossify_start: 0,
        }
    }

    fn entry(&mut self, s: &Slot) -> &mut Entry {
        match s {
            Slot::One => &mut self.entry1,
            Slot::Table(i) => &mut self.table.as_mut().expect("hash status").data[*i],
        }
    }

    /// `tbm_add_tuples` of one TID on heap block `blk`, as `btgetbitmap`
    /// adds them.
    pub(crate) fn add(&mut self, blk: u32) {
        if self.page_is_lossy(blk) {
            return;
        }
        let s = self.get_pageentry(blk);
        let e = self.entry(&s);
        if e.ischunk {
            e.words[0] |= 1;
        }
        if self.nentries > self.maxentries {
            self.lossify();
        }
    }

    /// `tbm_create_pagetable`.
    fn create_pagetable(&mut self) {
        let mut t = PageTable::create(128);
        if self.status == Status::OnePage {
            let (i, _) = t.insert(self.entry1.blockno);
            t.data[i] = Entry {
                in_use: true,
                ..self.entry1.clone()
            };
        }
        self.table = Some(t);
        self.status = Status::Hash;
    }

    /// `tbm_get_pageentry`.
    fn get_pageentry(&mut self, pageno: u32) -> Slot {
        let (s, found) = match self.status {
            Status::Empty => {
                self.status = Status::OnePage;
                (Slot::One, false)
            }
            st => {
                if st == Status::OnePage {
                    if self.entry1.blockno == pageno {
                        return Slot::One;
                    }
                    self.create_pagetable();
                }
                let (i, found) = self.table.as_mut().expect("hash status").insert(pageno);
                (Slot::Table(i), found)
            }
        };
        if !found {
            self.entry(&s).reset(pageno, false);
            self.nentries += 1;
            self.npages += 1;
        }
        s
    }

    /// `tbm_page_is_lossy`.
    fn page_is_lossy(&self, pageno: u32) -> bool {
        if self.nchunks == 0 {
            return false;
        }
        let bitno = pageno % PAGES_PER_CHUNK;
        let t = self.table.as_ref().expect("lossy chunks live in the table");
        t.lookup(pageno - bitno).is_some_and(|i| {
            let e = &t.data[i];
            e.ischunk && e.words[(bitno / 64) as usize] & (1u64 << (bitno % 64)) != 0
        })
    }

    /// `tbm_mark_page_lossy`.
    fn mark_page_lossy(&mut self, pageno: u32) {
        if self.status != Status::Hash {
            self.create_pagetable();
        }
        let bitno = pageno % PAGES_PER_CHUNK;
        let chunk_pageno = pageno - bitno;
        let t = self.table.as_mut().expect("hash status");
        if bitno != 0 && t.delete(pageno) {
            self.nentries -= 1;
            self.npages -= 1;
        }
        let (i, found) = t.insert(chunk_pageno);
        let e = &mut t.data[i];
        if !found {
            e.reset(chunk_pageno, true);
            self.nentries += 1;
            self.nchunks += 1;
        } else if !e.ischunk {
            // The chunk header page was exact: it had tuples, so its own
            // bit goes in.
            e.reset(chunk_pageno, true);
            e.words[0] = 1;
            self.nchunks += 1;
            self.npages -= 1;
        }
        e.words[(bitno / 64) as usize] |= 1u64 << (bitno % 64);
    }

    /// `tbm_lossify`: fold exact pages into chunks, in table order from
    /// `lossify_start`, until at most half of `maxentries` remain.
    fn lossify(&mut self) {
        let mut it = self
            .table
            .as_ref()
            .expect("hash status")
            .start_iterate_at(self.lossify_start);
        loop {
            let t = self.table.as_ref().expect("hash status");
            let Some(i) = t.iterate(&mut it) else { break };
            let e = &t.data[i];
            if e.ischunk || e.blockno.is_multiple_of(PAGES_PER_CHUNK) {
                continue;
            }
            let blockno = e.blockno;
            self.mark_page_lossy(blockno);
            if self.nentries <= self.maxentries / 2 {
                self.lossify_start = it.cur;
                break;
            }
        }
        if self.nentries > self.maxentries / 2 {
            self.maxentries = self.nentries.min((i32::MAX - 1) / 2) * 2;
        }
    }

    /// The heap scan's pages, as `tbm_iterate` hands them out:
    /// `(exact pages, lossy pages)`, each ascending.
    pub(crate) fn pages(&self) -> (Vec<u32>, Vec<u32>) {
        let mut exact = Vec::new();
        let mut lossy = Vec::new();
        let mut take = |e: &Entry| {
            if !e.ischunk {
                exact.push(e.blockno);
                return;
            }
            for (w, word) in e.words.iter().enumerate() {
                for b in 0..64 {
                    if word & (1u64 << b) != 0 {
                        lossy.push(e.blockno + (w as u32) * 64 + b);
                    }
                }
            }
        };
        match self.status {
            Status::Empty => {}
            Status::OnePage => take(&self.entry1),
            Status::Hash => {
                for e in &self.table.as_ref().expect("hash status").data {
                    if e.in_use {
                        take(e);
                    }
                }
            }
        }
        exact.sort_unstable();
        lossy.sort_unstable();
        (exact, lossy)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_for_work_mem() {
        // 64kB: 65536 / 64.
        assert_eq!(calculate_entries(65536.0), 1024);
        // 4MB, the default.
        assert_eq!(calculate_entries(4096.0 * 1024.0), 65536);
        // The sanity floor.
        assert_eq!(calculate_entries(64.0), 16);
    }

    #[test]
    fn within_maxentries_every_page_is_exact() {
        let mut b = TidBitmap::new(65536.0);
        for blk in 0..1000u32 {
            b.add(blk);
            b.add(blk);
        }
        let (exact, lossy) = b.pages();
        assert_eq!(exact.len(), 1000);
        assert!(lossy.is_empty());
    }

    /// `select * from big where b = 7` over 300,000 rows of `(a int, b
    /// int)`, `b = g % 50`, 226 tuples a page, at `work_mem = '64kB'`:
    /// PostgreSQL 15.20 prints `Heap Blocks: exact=811 lossy=517`.
    #[test]
    fn past_maxentries_pages_go_lossy_as_postgresql_folds_them() {
        let mut b = TidBitmap::new(65536.0);
        for g in 1..=300_000u32 {
            if g % 50 == 7 {
                b.add((g - 1) / 226);
            }
        }
        let (exact, lossy) = b.pages();
        assert_eq!((exact.len(), lossy.len()), (811, 517));
    }

    #[test]
    fn simplehash_survives_growth_and_deletes() {
        let mut t = PageTable::create(128);
        for k in 0..5000u32 {
            t.insert(k * 7);
        }
        for k in (0..5000u32).step_by(2) {
            assert!(t.delete(k * 7));
        }
        for k in 0..5000u32 {
            assert_eq!(t.lookup(k * 7).is_some(), k % 2 == 1, "key {k}");
        }
        assert_eq!(t.members, 2500);
    }
}
