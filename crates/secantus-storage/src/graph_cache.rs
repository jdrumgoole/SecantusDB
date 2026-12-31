//! Nodes and neighbour lists of the vector indexes in use, kept outside
//! WiredTiger so that a search reads one with a few loads and not a descent
//! of the index's table. It holds only what the table does, is filled by the
//! searches that read it, and is lost without harm: a store opens with none.
//!
//! # Why what is kept is right
//!
//! A node's id is given out once in a process's life
//! (`vector_index::Target::new_id`), and its level and vector never change:
//! a node kept is right for good.
//!
//! A neighbour list changes, and so do a node's rows. Whoever writes one
//! holds a [`Change`], under which each list it writes is forgotten before
//! its commit, and kept as it now is after it. A search keeps a list it read
//! only when no change that its snapshot may miss has written the list, so a
//! list kept is the newest there is. A search takes its rows' snapshot first,
//! and so misses no entry of a row it sees: the change that made the entry
//! had forgotten its lists.

use std::cell::RefCell;
use std::sync::atomic::{fence, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, RwLock, Weak};

use secantus_vector::hnsw::NodeId;

/// The most the vector indexes of a store may keep, whatever its cache.
const MOST: u64 = 256 << 20;
/// What a kept value costs besides its bytes: the allocator's rounding.
const OVERHEAD: usize = 16;
/// How much is kept between two looks at the process's own limit.
const LOOK: usize = 1 << 20;

/// How many cache lines of a vector are asked for ahead. The processor asks
/// for the rest of a long one as it is read.
const PREFETCHED: usize = 8;

/// Ask for what is at `address` to be brought near.
#[inline]
fn prefetch<T>(address: *const T) {
    #[cfg(target_arch = "x86_64")]
    {
        use std::arch::x86_64::{_mm_prefetch, _MM_HINT_T0};
        // SAFETY: a prefetch reads nothing, and SSE is part of x86-64.
        unsafe { _mm_prefetch::<_MM_HINT_T0>(address.cast()) };
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = address;
}

fn hold<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(|e| e.into_inner())
}

/// The stores open in this process, for [`give_back`].
static BUDGETS: Mutex<Vec<Weak<Budget>>> = Mutex::new(Vec::new());

/// Forget everything kept, for a process that has run out of memory.
pub(crate) fn give_back() {
    let budgets: Vec<_> = hold(&BUDGETS).iter().filter_map(Weak::upgrade).collect();
    for b in budgets {
        let kept: Vec<_> = hold(&b.kept).iter().filter_map(Weak::upgrade).collect();
        for k in kept {
            k.forget();
        }
    }
}

/// What the vector indexes of one store may keep between them.
pub(crate) struct Budget {
    most: usize,
    /// [`Budget::most`], or less when the process had no more to give.
    now: AtomicUsize,
    used: AtomicUsize,
    /// Values there was no room for since something was last forgotten.
    refused: AtomicUsize,
    /// Counts searches.
    clock: AtomicU64,
    kept: Mutex<Vec<Weak<Kept>>>,
}

impl Budget {
    /// For a store with a WiredTiger cache of `cache_bytes`: a quarter as
    /// much again.
    pub(crate) fn new(cache_bytes: u64) -> Arc<Budget> {
        let most = (cache_bytes / 4).min(MOST) as usize;
        let budget = Arc::new(Budget {
            most,
            now: AtomicUsize::new(most),
            used: AtomicUsize::new(0),
            refused: AtomicUsize::new(0),
            clock: AtomicU64::new(0),
            kept: Mutex::default(),
        });
        let mut all = hold(&BUDGETS);
        all.retain(|b| b.strong_count() > 0);
        all.push(Arc::downgrade(&budget));
        budget
    }

    /// Whether `bytes` more may be kept, counted if so.
    fn take(&self, bytes: usize) -> bool {
        let used = self.used.load(Ordering::Relaxed);
        if used + bytes > self.now.load(Ordering::Relaxed) {
            self.refused.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        if used / LOOK != (used + bytes) / LOOK && !secantus_core::process_memory::spare(8) {
            self.now.store(used, Ordering::Relaxed);
            return false;
        }
        self.used.fetch_add(bytes, Ordering::Relaxed);
        true
    }

    /// Forget the index searched longest ago once keeping it has cost as
    /// many reads as it holds values, or many times that when it is `own`,
    /// whose next values are likely no better than these.
    pub(crate) fn make_room(&self, own: &Kept) {
        let refused = self.refused.load(Ordering::Relaxed);
        if refused == 0 {
            return;
        }
        let Ok(mut all) = self.kept.try_lock() else {
            return;
        };
        all.retain(|k| k.strong_count() > 0);
        let holding = all.iter().filter_map(Weak::upgrade);
        let oldest = holding
            .filter_map(|k| Some((k.values()?, k)))
            .min_by_key(|(_, k)| k.used_at.load(Ordering::Relaxed));
        let Some((values, oldest)) = oldest else {
            return;
        };
        let times = if std::ptr::eq(&*oldest, own) { 16 } else { 1 };
        if refused > times * values {
            oldest.forget();
        }
    }
}

/// A table of values by number, below [`NUMBERS`], filled once each and
/// never emptied: a tree of tables, so that a few values take little.
struct Dense<T>(Table<Table<Table<Table<T>>>>);
type Table<T> = Box<[OnceLock<T>]>;

const LEAF: u64 = 32;
const BRANCH: u64 = 512;
const ROOT: u64 = 8;
const NUMBERS: u64 = ROOT * BRANCH * BRANCH * LEAF;

fn empty<T>(n: u64) -> Table<T> {
    (0..n).map(|_| OnceLock::new()).collect()
}

/// The table at `at` in `of`, made if there is none, and then counted.
fn grow<'a, T>(of: &'a Table<Table<T>>, at: u64, n: u64, made: &mut usize) -> &'a Table<T> {
    of[at as usize].get_or_init(|| {
        *made += n as usize * size_of::<OnceLock<T>>() + OVERHEAD;
        empty(n)
    })
}

impl<T> Dense<T> {
    fn new() -> Self {
        Dense(empty(ROOT))
    }

    #[inline]
    fn leaf(&self, at: u64) -> Option<&OnceLock<T>> {
        let top = self
            .0
            .get((at / (LEAF * BRANCH * BRANCH)) as usize)?
            .get()?;
        let middle = top[(at / (LEAF * BRANCH) % BRANCH) as usize].get()?;
        let leaf = middle[(at / LEAF % BRANCH) as usize].get()?;
        Some(&leaf[(at % LEAF) as usize])
    }

    #[inline]
    fn get(&self, at: u64) -> Option<&T> {
        self.leaf(at)?.get()
    }

    /// Ask for the slot [`Self::get`] reads to be brought near.
    #[inline]
    fn prefetch(&self, at: u64) {
        if let Some(slot) = self.leaf(at) {
            prefetch(&raw const *slot);
        }
    }

    /// The slot of `at`, `None` past the last; `made` counts what it took.
    fn slot(&self, at: u64, made: &mut usize) -> Option<&OnceLock<T>> {
        if at >= NUMBERS {
            return None;
        }
        let top = grow(&self.0, at / (LEAF * BRANCH * BRANCH), BRANCH, made);
        let middle = grow(top, at / (LEAF * BRANCH) % BRANCH, BRANCH, made);
        let leaf = grow(middle, at / LEAF % BRANCH, LEAF, made);
        Some(&leaf[(at % LEAF) as usize])
    }
}

/// A list that changes: a count that is odd while the rest is not to be
/// read, the list's length, and its values: ids ([`short`]), or rows, two to
/// each.
type List = Box<[AtomicU32]>;

/// Set in a list for a node of the base layer alone.
const SHORT_BASE: u32 = 1 << 31;

/// Where a node's values are: among those of the base layer alone (1) or
/// of the rest, and at which number.
#[inline]
fn place(id: NodeId, base: NodeId) -> (usize, u64) {
    if id & base == 0 {
        (0, id)
    } else {
        (1, id ^ base)
    }
}

/// `id` in four bytes, unless it is too large.
fn short(id: NodeId, base: NodeId) -> Option<u32> {
    let (kind, n) = place(id, base);
    let n = u32::try_from(n).ok().filter(|n| n & SHORT_BASE == 0)?;
    Some(if kind == 1 { n | SHORT_BASE } else { n })
}

#[inline]
fn long(id: u32, base: NodeId) -> NodeId {
    if id & SHORT_BASE == 0 {
        NodeId::from(id)
    } else {
        NodeId::from(id ^ SHORT_BASE) | base
    }
}

/// The nodes and lists of one index.
pub(crate) struct Nodes {
    budget: Arc<Budget>,
    /// Set in the id of a node of the base layer alone.
    base: NodeId,
    held: AtomicUsize,
    values: AtomicUsize,
    /// Nodes removed from the index, which take their room still.
    gone: AtomicUsize,
    /// Each a level, then a vector.
    nodes: [Dense<Box<[u8]>>; 2],
    /// By id and layer; those of the base layer alone by id.
    lists: [Dense<List>; 2],
    /// The rows of the nodes that searches ended with.
    rows: [Dense<List>; 2],
}

impl Drop for Nodes {
    fn drop(&mut self) {
        let held = *self.held.get_mut();
        self.budget.used.fetch_sub(held, Ordering::Relaxed);
    }
}

impl Nodes {
    fn new(budget: &Arc<Budget>, base: NodeId) -> Nodes {
        Nodes {
            budget: Arc::clone(budget),
            base,
            held: AtomicUsize::new(0),
            values: AtomicUsize::new(0),
            gone: AtomicUsize::new(0),
            nodes: [Dense::new(), Dense::new()],
            lists: [Dense::new(), Dense::new()],
            rows: [Dense::new(), Dense::new()],
        }
    }

    /// Count `bytes` more, asked for already or, the tables of slots, not.
    fn holds(&self, asked: usize, made: usize) {
        self.held.fetch_add(asked + made, Ordering::Relaxed);
        self.budget.used.fetch_add(made, Ordering::Relaxed);
        self.values
            .fetch_add(usize::from(asked > 0), Ordering::Relaxed);
    }

    /// A node's level, in a byte, and vector. Every one of `nodes` is asked
    /// for before the first is waited for, by whoever reads what `each` is
    /// given.
    pub(crate) fn each_node<'a>(
        &'a self,
        nodes: &[NodeId],
        mut each: impl FnMut(usize, Option<&'a [u8]>),
    ) {
        for id in nodes {
            let (kind, at) = place(*id, self.base);
            self.nodes[kind].prefetch(at);
        }
        for (i, id) in nodes.iter().enumerate() {
            let (kind, at) = place(*id, self.base);
            let node = self.nodes[kind].get(at).map(|n| &**n);
            if let Some(node) = node {
                for line in node.chunks(64).take(PREFETCHED) {
                    prefetch(line.as_ptr());
                }
            }
            each(i, node);
        }
    }

    #[cfg(test)]
    fn node(&self, id: NodeId) -> Option<(usize, &[u8])> {
        let mut found = None;
        self.each_node(&[id], |_, n| found = n);
        let (level, vector) = found?.split_first()?;
        Some((usize::from(*level), vector))
    }

    pub(crate) fn keep_node(&self, id: NodeId, level: usize, vector: &[u8]) {
        let bytes = 1 + vector.len() + OVERHEAD;
        let Ok(level) = u8::try_from(level) else {
            return;
        };
        if !self.budget.take(bytes) {
            return;
        }
        let (kind, at) = place(id, self.base);
        let mut made = 0;
        let kept = self.nodes[kind].slot(at, &mut made).is_some_and(|slot| {
            let mut value = Vec::with_capacity(1 + vector.len());
            value.push(level);
            value.extend_from_slice(vector);
            slot.set(value.into()).is_ok()
        });
        if kept {
            self.holds(bytes, made);
        } else {
            // Another search has kept it, or its id is past what is kept.
            self.budget.used.fetch_sub(bytes, Ordering::Relaxed);
            self.holds(0, made);
        }
    }

    fn list_at(&self, id: NodeId, layer: usize) -> Option<(usize, u64)> {
        let (kind, at) = place(id, self.base);
        match kind {
            1 => (layer == 0).then_some((kind, at)),
            _ => (layer < 16).then_some((kind, at << 4 | layer as u64)),
        }
    }

    /// Append `id`'s neighbours at `layer` to `out`; whether they are kept.
    #[inline]
    pub(crate) fn list(&self, id: NodeId, layer: usize, out: &mut Vec<NodeId>) -> bool {
        let list = self.list_at(id, layer);
        let list = list.and_then(|(kind, at)| self.lists[kind].get(at));
        read(list, out, |ids, out| {
            let ids = ids.iter().map(|n| n.load(Ordering::Relaxed));
            out.extend(ids.map(|n| long(n, self.base)));
        })
    }

    /// Append the rows a node stands for to `out`; whether they are kept.
    pub(crate) fn rows(&self, id: NodeId, out: &mut Vec<i64>) -> bool {
        let (kind, at) = place(id, self.base);
        read(self.rows[kind].get(at), out, |halves, out| {
            let (halves, _) = halves.as_chunks::<2>();
            out.extend(halves.iter().map(|h| {
                let [low, high] = h.each_ref().map(|n| i64::from(n.load(Ordering::Relaxed)));
                high << 32 | low
            }));
        })
    }

    /// Keep a list of at most `room` ids: see [`Self::keep`].
    fn keep_list(&self, id: NodeId, layer: usize, list: &[NodeId], room: usize) {
        let ids: Option<Vec<u32>> = list.iter().map(|n| short(*n, self.base)).collect();
        if let (Some((kind, at)), Some(ids)) = (self.list_at(id, layer), ids) {
            self.keep(&self.lists[kind], at, &ids, room);
        }
    }

    fn keep_rows(&self, id: NodeId, rows: &[i64]) {
        let (kind, at) = place(id, self.base);
        let halves: Vec<u32> = rows
            .iter()
            .flat_map(|r| [*r as u32, (*r >> 32) as u32])
            .collect();
        self.keep(&self.rows[kind], at, &halves, halves.len());
    }

    /// Keep `values` in `of`, if it has or gets room for them. Only one
    /// thread does at a time, and none while another [`forget`]s.
    fn keep(&self, of: &Dense<List>, at: u64, values: &[u32], room: usize) {
        if values.len() > room {
            return;
        }
        if of.get(at).is_none() {
            let bytes = (2 + room) * 4 + OVERHEAD;
            if !self.budget.take(bytes) {
                return;
            }
            let mut made = 0;
            let new = (0..2 + room).map(|n| AtomicU32::new(u32::from(n == 0)));
            let slot = of.slot(at, &mut made);
            if slot.is_some_and(|s| s.set(new.collect()).is_ok()) {
                self.holds(bytes, made);
            } else {
                self.budget.used.fetch_sub(bytes, Ordering::Relaxed);
                self.holds(0, made);
                return;
            }
        }
        let Some([count, len, slots @ ..]) = of.get(at).map(|l| &**l) else {
            return;
        };
        let now = count.load(Ordering::Relaxed);
        if now % 2 == 0 || slots.len() < values.len() {
            return;
        }
        // Whoever reads one of these finds the count odd, or moved on.
        fence(Ordering::Release);
        for (slot, value) in slots.iter().zip(values) {
            slot.store(*value, Ordering::Relaxed);
        }
        len.store(values.len() as u32, Ordering::Relaxed);
        count.store(now.wrapping_add(1), Ordering::Release);
    }
}

/// Have `take` append the values of `list` to `out`; whether it holds any
/// and they stayed as they were meanwhile.
#[inline]
fn read<T>(
    list: Option<&List>,
    out: &mut Vec<T>,
    take: impl FnOnce(&[AtomicU32], &mut Vec<T>),
) -> bool {
    let Some([count, len, values @ ..]) = list.map(|l| &**l) else {
        return false;
    };
    let before = count.load(Ordering::Acquire);
    if before % 2 == 1 {
        return false;
    }
    let from = out.len();
    let len = len.load(Ordering::Relaxed) as usize;
    take(&values[..len.min(values.len())], out);
    fence(Ordering::Acquire);
    let whole = count.load(Ordering::Relaxed) == before;
    if !whole {
        out.truncate(from);
    }
    whole
}

fn forget(list: Option<&List>) {
    if let Some(count) = list.and_then(|l| l.first()) {
        let now = count.load(Ordering::Relaxed);
        if now % 2 == 0 {
            count.store(now.wrapping_add(1), Ordering::Release);
        }
    }
}

/// What is kept of one index, and how often its lists have changed.
pub(crate) struct Kept {
    budget: Arc<Budget>,
    base: NodeId,
    nodes: RwLock<Option<Arc<Nodes>>>,
    changes: Mutex<Changes>,
    used_at: AtomicU64,
}

/// The parts lists are told apart by in [`Changes::last`].
const PARTS: usize = 4096;

/// Which changes have been made, by number.
#[derive(Default)]
struct Changes {
    /// The last change, twice, and one less while it is under way.
    now: u64,
    /// The last change to write a list of each part. Empty before the first.
    last: Vec<u64>,
}

impl Changes {
    fn part(id: NodeId, layer: usize) -> usize {
        let n = (id << 4 | layer as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        (n >> 32) as usize % PARTS
    }

    fn wrote(&mut self, id: NodeId, layer: usize) {
        if self.last.is_empty() {
            self.last = vec![0; PARTS];
        }
        self.last[Self::part(id, layer)] = self.now;
    }

    /// Whether a snapshot taken after `since` has the list as it is now.
    /// The change under way then may have committed since.
    fn as_of(&self, since: u64, id: NodeId, layer: usize) -> bool {
        let last = self.last.get(Self::part(id, layer));
        last.is_none_or(|last| *last <= since - since % 2)
    }
}

/// The layer a node's rows stand at in [`Changes`]: no list is there.
const ROWS: usize = 255;

impl Kept {
    pub(crate) fn new(budget: &Arc<Budget>, base: NodeId) -> Arc<Kept> {
        let kept = Arc::new(Kept {
            budget: Arc::clone(budget),
            base,
            nodes: RwLock::default(),
            changes: Mutex::default(),
            used_at: AtomicU64::default(),
        });
        hold(&budget.kept).push(Arc::downgrade(&kept));
        kept
    }

    fn held(&self) -> Option<Arc<Nodes>> {
        let nodes = self.nodes.read().unwrap_or_else(|e| e.into_inner());
        nodes.clone()
    }

    fn values(&self) -> Option<usize> {
        self.held().map(|n| n.values.load(Ordering::Relaxed))
    }

    /// For a search, once its rows' snapshot is taken.
    pub(crate) fn nodes(&self) -> Arc<Nodes> {
        let now = self.budget.clock.fetch_add(1, Ordering::Relaxed);
        self.used_at.store(now, Ordering::Relaxed);
        self.budget.make_room(self);
        if let Some(nodes) = self.held() {
            return nodes;
        }
        let mut nodes = self.nodes.write().unwrap_or_else(|e| e.into_inner());
        Arc::clone(nodes.get_or_insert_with(|| Arc::new(Nodes::new(&self.budget, self.base))))
    }

    /// Forget all of it. A search under way goes on with what it has.
    pub(crate) fn forget(&self) {
        let nodes = self.nodes.write().unwrap_or_else(|e| e.into_inner()).take();
        drop(nodes);
        self.budget.refused.store(0, Ordering::Relaxed);
        self.budget.now.store(self.budget.most, Ordering::Relaxed);
    }

    /// `n` nodes are removed from the index. What is kept of them is only
    /// given back with everything else, which is worth it once they are many.
    pub(crate) fn removed(&self, n: usize) {
        let sparse = self.held().is_some_and(|nodes| {
            let gone = nodes.gone.fetch_add(n, Ordering::Relaxed) + n;
            // A node, its lists and its rows are three values, or more.
            gone * 3 * 4 > nodes.values.load(Ordering::Relaxed)
        });
        if sparse {
            self.forget();
        }
    }

    /// When a search's snapshot of the index is about to be taken, for
    /// [`Self::keep_list`]: an odd number during a change.
    pub(crate) fn since(&self) -> u64 {
        hold(&self.changes).now
    }

    /// Keep in `nodes` a list read in a snapshot taken after `since`.
    pub(crate) fn keep_list(
        &self,
        nodes: &Nodes,
        since: u64,
        (id, layer): (NodeId, usize),
        list: &[NodeId],
        room: usize,
    ) {
        let changes = hold(&self.changes);
        if changes.as_of(since, id, layer) {
            nodes.keep_list(id, layer, list, room);
        }
    }

    /// [`Self::keep_list`] for a node's rows.
    pub(crate) fn keep_rows(&self, nodes: &Nodes, since: u64, id: NodeId, rows: &[i64]) {
        let changes = hold(&self.changes);
        if changes.as_of(since, id, ROWS) {
            nodes.keep_rows(id, rows);
        }
    }

    /// Begin to change lists. One at a time: under the index's link lock.
    pub(crate) fn change(&self) -> Change<'_> {
        hold(&self.changes).now += 1;
        Change {
            kept: self,
            wrote: RefCell::default(),
        }
    }
}

/// What a [`Change`] has written of a node.
enum Wrote {
    Node(NodeId, usize, Vec<u8>),
    /// At a layer, with the most ids it may have.
    List(NodeId, usize, Vec<NodeId>, usize),
    Rows(NodeId, Vec<i64>),
}

/// Lists being written, until it is dropped after their commit.
pub(crate) struct Change<'a> {
    kept: &'a Kept,
    wrote: RefCell<Vec<Wrote>>,
}

impl Change<'_> {
    /// Its writes begin, or begin again after a rollback.
    pub(crate) fn start(&self) {
        self.wrote.borrow_mut().clear();
    }

    /// A new node is written.
    pub(crate) fn node(&self, id: NodeId, level: usize, vector: &[u8]) {
        let node = Wrote::Node(id, level, vector.to_vec());
        self.wrote.borrow_mut().push(node);
    }

    /// The list is about to be written, or removed when it is `None`.
    pub(crate) fn list(&self, id: NodeId, layer: usize, to: Option<&[NodeId]>, room: usize) {
        let mut changes = hold(&self.kept.changes);
        changes.wrote(id, layer);
        if let Some(n) = self.kept.held() {
            let at = n.list_at(id, layer);
            forget(at.and_then(|(kind, at)| n.lists[kind].get(at)));
        }
        drop(changes);
        if let Some(to) = to {
            let list = Wrote::List(id, layer, to.to_vec(), room);
            self.wrote.borrow_mut().push(list);
        }
    }

    /// The node's rows are about to be.
    pub(crate) fn rows(&self, id: NodeId, to: &[i64]) {
        let mut changes = hold(&self.kept.changes);
        changes.wrote(id, ROWS);
        if let Some(n) = self.kept.held() {
            let (kind, at) = place(id, n.base);
            forget(n.rows[kind].get(at));
        }
        drop(changes);
        self.wrote.borrow_mut().push(Wrote::Rows(id, to.to_vec()));
    }

    /// What it wrote is committed: keep it, for the next to read.
    pub(crate) fn committed(self) {
        let Some(nodes) = self.kept.held() else {
            return;
        };
        let wrote = self.wrote.take();
        // No other change writes them meanwhile, and no search keeps one it
        // read before this.
        let _changes = hold(&self.kept.changes);
        // The last write of one is what it is.
        for w in wrote.into_iter().rev() {
            match w {
                Wrote::Node(id, level, vector) => nodes.keep_node(id, level, &vector),
                Wrote::List(id, layer, list, room) => nodes.keep_list(id, layer, &list, room),
                Wrote::Rows(id, rows) => nodes.keep_rows(id, &rows),
            }
        }
    }
}

impl Drop for Change<'_> {
    fn drop(&mut self) {
        hold(&self.kept.changes).now += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: NodeId = 1 << 39;

    fn list(nodes: &Nodes, id: NodeId, layer: usize) -> Option<Vec<NodeId>> {
        let mut out = vec![7];
        let kept = nodes.list(id, layer, &mut out);
        assert_eq!(out[0], 7);
        assert!(kept || out.len() == 1);
        kept.then(|| out[1..].to_vec())
    }

    #[test]
    fn a_list_is_kept_only_when_nothing_changed_since_its_snapshot() {
        let kept = Kept::new(&Budget::new(64 << 20), BASE);
        let nodes = kept.nodes();
        let (a, b) = (BASE | 5, 3);
        let since = kept.since();
        kept.keep_list(&nodes, since, (a, 0), &[b, BASE | 9], 4);
        kept.keep_list(&nodes, since, (b, 0), &[a], 4);
        kept.keep_list(&nodes, since, (b, 2), &[1, 2], 2);
        assert_eq!(list(&nodes, a, 0), Some(vec![b, BASE | 9]));
        assert_eq!(list(&nodes, b, 0), Some(vec![a]));
        assert_eq!(list(&nodes, b, 1), None);
        assert_eq!(list(&nodes, b, 2), Some(vec![1, 2]));

        let change = kept.change();
        change.list(a, 0, Some(&[1]), 4);
        assert_eq!(list(&nodes, a, 0), None);
        assert_eq!(list(&nodes, b, 0), Some(vec![a]));
        // Read before the change, or under it.
        kept.keep_list(&nodes, since, (a, 0), &[b], 4);
        assert_eq!(list(&nodes, a, 0), None);
        let during = kept.since();
        // Another list, which it has not written.
        kept.keep_list(&nodes, since, (4, 0), &[b], 4);
        assert_eq!(list(&nodes, 4, 0), Some(vec![b]));
        drop(change);
        for since in [since, during] {
            kept.keep_list(&nodes, since, (a, 0), &[b], 4);
            assert_eq!(list(&nodes, a, 0), None);
        }
        let since = kept.since();
        kept.keep_list(&nodes, since, (a, 0), &[], 4);
        assert_eq!(list(&nodes, a, 0), Some(vec![]));
    }

    #[test]
    fn what_a_change_wrote_is_kept_once_it_is_committed() {
        let kept = Kept::new(&Budget::new(64 << 20), BASE);
        let nodes = kept.nodes();
        let (a, b) = (BASE | 5, BASE | 6);
        let since = kept.since();
        kept.keep_list(&nodes, since, (a, 0), &[b], 4);
        let change = kept.change();
        change.start();
        change.list(a, 0, Some(&[1]), 4);
        change.list(b, 0, Some(&[1]), 4);
        // Rolled back, and run again with another outcome.
        change.start();
        change.node(b, 0, &[1, 2]);
        change.rows(b, &[9]);
        change.list(a, 0, Some(&[2]), 4);
        change.list(a, 0, Some(&[2, 3]), 4);
        assert_eq!(list(&nodes, a, 0), None);
        change.committed();
        assert_eq!(list(&nodes, a, 0), Some(vec![2, 3]));
        assert_eq!(list(&nodes, b, 0), None);
        assert_eq!(nodes.node(b), Some((0, &[1u8, 2][..])));
        let mut rows = Vec::new();
        assert!(nodes.rows(b, &mut rows) && rows == [9]);
        // Not in place of what it wrote.
        kept.keep_list(&nodes, since, (a, 0), &[b], 4);
        kept.keep_list(&nodes, since, (b, 0), &[a], 4);
        assert_eq!(list(&nodes, a, 0), Some(vec![2, 3]));
        assert_eq!(list(&nodes, b, 0), None);
        // Everything was forgotten meanwhile: neither is what is kept since.
        let change = kept.change();
        change.list(a, 0, Some(&[7]), 4);
        kept.forget();
        let anew = kept.nodes();
        kept.keep_list(&anew, since, (a, 0), &[b], 4);
        assert_eq!(list(&anew, a, 0), None);
        change.committed();
        assert_eq!(list(&anew, a, 0), Some(vec![7]));
    }

    #[test]
    fn values_are_found_where_they_were_put() {
        let of = Dense::new();
        let mut made = 0;
        let at = |n: u64| [n, NUMBERS / ROOT * n, NUMBERS - 1 - n * 7919];
        for (i, at) in (0..8).flat_map(at).enumerate() {
            let slot = of.slot(at, &mut made).unwrap();
            assert!(slot.set(i).is_ok() || i == 1);
        }
        for (i, at) in (0..8).flat_map(at).enumerate().filter(|(i, _)| *i != 1) {
            assert_eq!(of.get(at), Some(&i), "{at}");
        }
        assert_eq!(of.get(9), None);
        assert_eq!((of.get(NUMBERS), of.slot(NUMBERS, &mut made)), (None, None));
        // What a few values take is not much.
        assert!(made < 2 << 20, "{made}");
    }

    #[test]
    fn a_nodes_rows_are_kept_as_its_lists_are() {
        let kept = Kept::new(&Budget::new(64 << 20), BASE);
        let nodes = kept.nodes();
        let rows = || {
            let mut out = Vec::new();
            nodes.rows(BASE | 1, &mut out).then_some(out)
        };
        let given = [1, i64::from(u32::MAX), 1 << 40, i64::MAX, -1, i64::MIN];
        kept.keep_rows(&nodes, kept.since(), BASE | 1, &given);
        assert_eq!(rows(), Some(given.to_vec()));
        for (now, held) in [(&given[..2], true), (&[0; 7], false), (&[], true)] {
            let change = kept.change();
            change.rows(BASE | 1, now);
            drop(change);
            assert_eq!(rows(), None);
            kept.keep_rows(&nodes, kept.since(), BASE | 1, now);
            assert_eq!(rows(), held.then(|| now.to_vec()));
        }
    }

    #[test]
    fn what_is_kept_stays_within_the_budget_and_goes_back_to_it() {
        let budget = Budget::new(4 << 20);
        let (one, two) = (Kept::new(&budget, BASE), Kept::new(&budget, BASE));
        let nodes = one.nodes();
        let vector = [9u8; 1000];
        let mut held = 0;
        loop {
            nodes.keep_node(BASE | held, 0, &vector);
            if nodes.node(BASE | held).is_none() {
                break;
            }
            held += 1;
        }
        // What the slots' own tables take is counted, and past asking.
        let used = budget.used.load(Ordering::Relaxed);
        assert!((900_000..1_200_000).contains(&used), "{used}");
        assert_eq!(nodes.node(BASE | 3), Some((0, &vector[..])));
        assert_eq!(nodes.node(3), None);
        drop(nodes);
        // Another index, once it has gone without for as many.
        let other = two.nodes();
        for id in 0..held {
            other.keep_node(id, 1, &vector);
        }
        assert!(one.held().is_some());
        drop(two.nodes());
        assert!(one.held().is_none());
        other.keep_node(1, 1, &vector);
        assert_eq!(other.node(1), Some((1, &vector[..])));
        drop(other);
        two.forget();
        assert_eq!(budget.used.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn a_list_is_never_read_half_written() {
        let kept = Kept::new(&Budget::new(64 << 20), BASE);
        let nodes = kept.nodes();
        std::thread::scope(|s| {
            let readers: Vec<_> = (0..3)
                .map(|_| {
                    s.spawn(|| {
                        let mut seen = 0u32;
                        while seen < 20_000 {
                            let Some(l) = list(&nodes, 1, 0) else {
                                continue;
                            };
                            seen += 1;
                            assert_eq!(l.len() as u64, 1 + l[0] % 30);
                            assert!(l.iter().all(|n| *n == l[0]), "{l:?}");
                        }
                    })
                })
                .collect();
            let mut n = 0;
            while !readers.iter().all(|r| r.is_finished()) {
                n = (n + 1) % 1_000_000;
                let change = kept.change();
                let new = vec![n; 1 + n as usize % 30];
                change.list(1, 0, Some(&new), 32);
                if n % 2 == 0 {
                    change.committed();
                } else {
                    drop(change);
                    kept.keep_list(&nodes, kept.since(), (1, 0), &new, 32);
                }
            }
        });
    }
}
