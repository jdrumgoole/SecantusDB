//! An HNSW graph built in memory (`hnswbuild.c`): what `CREATE INDEX` makes
//! before it writes the graph out, by as many threads as share the
//! [`Builder`]. It stops taking rows once it holds the memory it was given,
//! and goes on in a file when it is given one. pgvector writes out what it
//! has there and inserts the rest one by one, by which its pages are written
//! again and again; here a page of the index is written once.

use std::fs::File;
use std::io;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock, RwLock};

use crate::arena::Arena;
use crate::hnsw::{
    choose, layer_m, select, Candidate, Element, Entry, Graph, NodeId, Params, Scratch,
    ELEMENT_ROWS,
};

/// A row, as the caller names it.
pub type RowId = i64;

/// Places for nodes come in groups, each as large as those before it
/// together, the first of this many.
const FIRST: usize = 1024;
/// The most nodes a builder takes, whatever its memory.
const MAX_NODES: usize = 1 << 31;

/// One entry of a neighbour list: the node, whether the last selection
/// found it closer to the list's owner than to the others, and its distance.
#[derive(Clone, Copy)]
struct Neighbor {
    packed: u32,
    distance: f32,
}

const CLOSER: u32 = 1 << 31;

impl Neighbor {
    fn new(node: NodeId, distance: f32, closer: bool) -> Self {
        Neighbor {
            packed: node as u32 | if closer { CLOSER } else { 0 },
            distance,
        }
    }
    fn node(self) -> NodeId {
        NodeId::from(self.packed & !CLOSER)
    }
    fn closer(self) -> bool {
        self.packed & CLOSER != 0
    }
}

/// `len` values of the arena's, the first `used` of them set.
struct Room<T> {
    at: NonNull<T>,
    len: u32,
    used: u32,
}

// SAFETY: it owns what it points to, as a `Box` does.
unsafe impl<T: Send> Send for Room<T> {}
unsafe impl<T: Sync> Sync for Room<T> {}

impl<T> Room<T> {
    fn values(&self) -> &[T] {
        // SAFETY: `used` values are set, and the arena outlives its nodes.
        unsafe { std::slice::from_raw_parts(self.at.as_ptr(), self.used as usize) }
    }

    fn is_full(&self) -> bool {
        self.used == self.len
    }

    fn push(&mut self, value: T) {
        assert!(!self.is_full(), "no room for a value");
        // SAFETY: it lies in the room, which `&mut` gives to this call alone.
        unsafe { self.at.as_ptr().add(self.used as usize).write(value) };
        self.used += 1;
    }
}

struct List {
    /// The `closer` marks describe this list.
    closer_set: bool,
    neighbors: Room<Neighbor>,
}

struct Rows {
    used: usize,
    ids: [RowId; ELEMENT_ROWS],
}

struct Node {
    rows: Mutex<Rows>,
    base: RwLock<List>,
    /// Layers 1 and up.
    upper: Room<RwLock<List>>,
    vector: Room<u8>,
}

impl Node {
    fn list(&self, layer: usize) -> Option<&RwLock<List>> {
        match layer {
            0 => Some(&self.base),
            l => self.upper.values().get(l - 1),
        }
    }

    fn level(&self) -> usize {
        self.upper.used as usize
    }
}

/// The parts of one node, laid one after the other in memory of the arena.
struct Parts {
    at: NonNull<u8>,
    left: usize,
}

impl Parts {
    fn room<T>(&mut self, len: usize) -> Room<T> {
        const { assert!(std::mem::align_of::<T>() <= 8) };
        let size = Parts::size::<T>(len);
        assert!(size <= self.left, "a node is larger than it was counted");
        let at = self.at.cast();
        // SAFETY: that many bytes are left.
        self.at = unsafe { self.at.add(size) };
        self.left -= size;
        Room {
            at,
            len: len as u32,
            used: 0,
        }
    }

    fn size<T>(len: usize) -> usize {
        (len * std::mem::size_of::<T>()).next_multiple_of(8)
    }
}

type Group = Box<[AtomicPtr<Node>]>;

/// A graph being built.
pub struct Builder {
    params: Params,
    memory_total: usize,
    memory_used: AtomicUsize,
    /// It goes on in a file.
    in_file: bool,
    arena: Arena,
    nodes: [OnceLock<Group>; 22],
    len: AtomicUsize,
    entry: RwLock<Option<Entry>>,
    rows: AtomicUsize,
}

/// A finished graph's node.
pub struct Built<'a> {
    pub level: usize,
    pub vector: &'a [u8],
    pub rows: Vec<RowId>,
    /// By layer, from 0.
    pub neighbors: Vec<Vec<NodeId>>,
}

fn read<T>(lock: &RwLock<T>) -> std::sync::RwLockReadGuard<'_, T> {
    lock.read().unwrap_or_else(|e| e.into_inner())
}

fn write<T>(lock: &RwLock<T>) -> std::sync::RwLockWriteGuard<'_, T> {
    lock.write().unwrap_or_else(|e| e.into_inner())
}

impl Builder {
    /// A graph that takes up to `memory_total` bytes.
    pub fn new(params: Params, memory_total: usize) -> Builder {
        Builder {
            params,
            memory_total,
            memory_used: AtomicUsize::new(0),
            in_file: false,
            arena: Arena::default(),
            nodes: Default::default(),
            len: AtomicUsize::new(0),
            entry: RwLock::new(None),
            rows: AtomicUsize::new(0),
        }
    }

    /// Go on in `file`, which is empty and nobody else's, past the memory it
    /// was given.
    pub fn go_on_in(&mut self, file: File) {
        self.in_file = true;
        self.arena.go_on_in(file);
    }

    /// The bytes its nodes take, in memory and in a file.
    pub fn memory_used(&self) -> usize {
        self.memory_used.load(Ordering::Relaxed)
    }

    /// The rows it holds.
    pub fn rows(&self) -> usize {
        self.rows.load(Ordering::Relaxed)
    }

    /// Its nodes, named from 0.
    pub fn len(&self) -> usize {
        self.len.load(Ordering::Acquire).min(MAX_NODES)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn entry(&self) -> Option<Entry> {
        *read(&self.entry)
    }

    /// The group a node's place is in, and which it is there.
    fn place(id: NodeId) -> (usize, usize) {
        let id = id as usize;
        let group = (usize::BITS - (id / FIRST).leading_zeros()) as usize;
        match group {
            0 => (0, id),
            g => (g, id - (FIRST << (g - 1))),
        }
    }

    fn node(&self, id: NodeId) -> Option<&Node> {
        let (group, at) = Builder::place(id);
        let node = self.nodes.get(group)?.get()?.get(at)?;
        // SAFETY: a node is whole before its place is set, and stays as long
        // as the arena.
        unsafe { node.load(Ordering::Acquire).as_ref() }
    }

    /// The highest layer of a node.
    pub fn level(&self, id: NodeId) -> usize {
        self.node(id).map_or(0, Node::level)
    }

    /// A node of the finished graph.
    pub fn built(&self, id: NodeId) -> Option<Built<'_>> {
        let node = self.node(id)?;
        let list = |l: &RwLock<List>| {
            let list = read(l);
            list.neighbors.values().iter().map(|n| n.node()).collect()
        };
        let rows = node.rows.lock().unwrap_or_else(|e| e.into_inner());
        Some(Built {
            level: node.level(),
            vector: node.vector.values(),
            rows: rows.ids[..rows.used].to_vec(),
            neighbors: std::iter::once(&node.base)
                .chain(node.upper.values())
                .map(list)
                .collect(),
        })
    }

    /// The finished graph's nodes so that those near each other come
    /// together, in groups of `group`: what a search visits then lies on few
    /// pages of a store that keeps them in this order.
    pub fn near_order(&self, group: usize) -> Vec<NodeId> {
        let len = self.len();
        let mut placed = vec![false; len];
        let mut order: Vec<NodeId> = Vec::with_capacity(len);
        let mut seeds: Vec<NodeId> = Vec::new();
        let mut unplaced = 0..len as NodeId;
        loop {
            let seed = match seeds.pop() {
                Some(seed) => seed,
                None => match unplaced.next() {
                    Some(first) => first,
                    None => return order,
                },
            };
            if std::mem::replace(&mut placed[seed as usize], true) {
                continue;
            }
            // The group grows from its seed by neighbours, nearest first;
            // what it did not reach seeds the next ones.
            let (start, end) = (order.len(), order.len() + group.max(1));
            order.push(seed);
            let mut at = start;
            while at < order.len() {
                let neighbors = self.node(order[at]).map(|n| read(&n.base));
                at += 1;
                for n in neighbors.iter().flat_map(|l| l.neighbors.values()) {
                    let node = n.node();
                    if placed.get(node as usize) != Some(&false) {
                        continue;
                    }
                    if order.len() == end {
                        seeds.push(node);
                        break;
                    }
                    placed[node as usize] = true;
                    order.push(node);
                }
            }
        }
    }

    /// Add `row`, whose vector (as [`crate::hnsw::Metric::stored`] gives it)
    /// gets a node of `level`. `false`, with nothing done, once the graph
    /// holds the memory it was given and has no file; an error is the file's.
    pub fn insert(
        &self,
        row: RowId,
        vector: &[u8],
        level: usize,
        scratch: &mut Scratch,
    ) -> io::Result<bool> {
        if !self.in_file && self.memory_used() >= self.memory_total {
            return Ok(false);
        }
        // Held to the end: a node that raises the entry point is placed
        // alone, as nothing else would find it meanwhile.
        let shared = read(&self.entry);
        if shared.is_some_and(|e| level <= e.level) {
            self.insert_from(*shared, row, vector, level, scratch)?;
            return Ok(true);
        }
        drop(shared);
        let mut alone = write(&self.entry);
        if let Some(node) = self.insert_from(*alone, row, vector, level, scratch)? {
            if alone.is_none_or(|e| level > e.level) {
                *alone = Some(Entry { node, level });
            }
        }
        Ok(true)
    }

    /// The node added, if one was.
    fn insert_from(
        &self,
        entry: Option<Entry>,
        row: RowId,
        vector: &[u8],
        level: usize,
        scratch: &mut Scratch,
    ) -> io::Result<Option<NodeId>> {
        let mut graph = Shared(self);
        let Ok(chosen) = choose(
            &mut graph,
            &self.params,
            entry,
            vector,
            level,
            None,
            scratch,
        );
        for c in &chosen[0] {
            let Some(near) = self.node(c.node) else {
                break;
            };
            if near.vector.values() != vector {
                break;
            }
            let mut rows = near.rows.lock().unwrap_or_else(|e| e.into_inner());
            let used = rows.used;
            if let Some(place) = rows.ids.get_mut(used) {
                *place = row;
                rows.used += 1;
                self.rows.fetch_add(1, Ordering::Relaxed);
                return Ok(None);
            }
        }
        let m = self.params.m;
        let lists: usize = (0..=level)
            .map(|layer| Parts::size::<Neighbor>(layer_m(m, layer)))
            .sum();
        let size = Parts::size::<Node>(1)
            + Parts::size::<RwLock<List>>(level)
            + lists
            + Parts::size::<u8>(vector.len());
        let mut parts = Parts {
            at: self.arena.take(size)?,
            left: size,
        };
        let mut node: Room<Node> = parts.room(1);
        let mut upper = parts.room(level);
        let mut list = |layer: usize| {
            let mut neighbors: Room<Neighbor> = parts.room(layer_m(m, layer));
            for c in &chosen[layer] {
                neighbors.push(Neighbor::new(c.node, c.distance, false));
            }
            RwLock::new(List {
                closer_set: false,
                neighbors,
            })
        };
        let base = list(0);
        (1..=level).for_each(|layer| upper.push(list(layer)));
        let mut own: Room<u8> = parts.room(vector.len());
        // SAFETY: the room has the vector's length and nothing else has it.
        unsafe { std::ptr::copy_nonoverlapping(vector.as_ptr(), own.at.as_ptr(), vector.len()) };
        own.used = own.len;
        let mut ids = [0; ELEMENT_ROWS];
        ids[0] = row;
        node.push(Node {
            rows: Mutex::new(Rows { used: 1, ids }),
            base,
            upper,
            vector: own,
        });
        let id = self.len.fetch_add(1, Ordering::AcqRel) as NodeId;
        let (group, at) = Builder::place(id);
        let Some(places) = self.nodes.get(group) else {
            return Err(io::Error::other("a graph has no place for more nodes"));
        };
        let places = places.get_or_init(|| {
            let len = FIRST << group.saturating_sub(1);
            (0..len).map(|_| AtomicPtr::default()).collect()
        });
        places[at].store(node.at.as_ptr(), Ordering::Release);
        self.memory_used.fetch_add(size + 8, Ordering::Relaxed);
        self.rows.fetch_add(1, Ordering::Relaxed);
        for (layer, chosen) in chosen.iter().enumerate().rev() {
            for c in chosen {
                self.connect(*c, layer, id, vector);
            }
        }
        Ok(Some(id))
    }

    /// `HnswUpdateConnection` in memory: `new` asks to be on `at`'s list.
    fn connect(&self, at: Candidate, layer: usize, new: NodeId, vector: &[u8]) {
        let Some(list) = self.node(at.node).and_then(|n| n.list(layer)) else {
            return;
        };
        let lm = layer_m(self.params.m, layer);
        let mut list = write(list);
        if !list.neighbors.is_full() {
            list.neighbors.push(Neighbor::new(new, at.distance, false));
            return;
        }
        let mut order: Vec<(Candidate, bool)> = list
            .neighbors
            .values()
            .iter()
            .map(|n| (n.node(), n.distance, n.closer()))
            .chain([(new, at.distance, false)])
            .map(|(node, distance, closer)| {
                let c = Candidate {
                    distance,
                    node,
                    live: true,
                };
                (c, closer)
            })
            .collect();
        order.sort_unstable_by(|a, b| {
            a.0.distance
                .total_cmp(&b.0.distance)
                .then(a.0.node.cmp(&b.0.node))
        });
        let (candidates, mut closer): (Vec<Candidate>, Vec<bool>) = order.into_iter().unzip();
        let vectors: Vec<&[u8]> = candidates
            .iter()
            .map(|c| match self.node(c.node) {
                Some(n) if c.node != new => n.vector.values(),
                _ => vector,
            })
            .collect();
        let Ok(selected) = select(
            &candidates,
            lm,
            &mut closer,
            list.closer_set,
            candidates.iter().position(|c| c.node == new),
            |a, b| {
                let d = self
                    .params
                    .metric
                    .distance(&self.params.kernels, vectors[a], vectors[b]);
                Ok::<_, std::convert::Infallible>(d)
            },
        );
        let Some(pruned) = selected.pruned else {
            return;
        };
        let pruned = candidates[pruned].node;
        // Each candidate keeps the mark this selection gave it.
        list.neighbors.used = 0;
        for (c, closer) in candidates.iter().zip(&closer) {
            if c.node != pruned {
                list.neighbors
                    .push(Neighbor::new(c.node, c.distance, *closer));
            }
        }
        list.closer_set = true;
    }
}

impl Drop for Builder {
    /// Where the system's locks are more than a number, they are its own.
    fn drop(&mut self) {
        if !std::mem::needs_drop::<RwLock<List>>() && !std::mem::needs_drop::<Mutex<Rows>>() {
            return;
        }
        for place in self.nodes.iter().filter_map(OnceLock::get).flatten() {
            let node = place.load(Ordering::Acquire);
            if node.is_null() {
                continue;
            }
            // SAFETY: a whole node, dropped once: nobody else has the builder.
            unsafe {
                let upper = (*node).upper.at.as_ptr();
                (0..(*node).level()).for_each(|l| upper.add(l).drop_in_place());
                node.drop_in_place();
            }
        }
    }
}

/// The builder as a graph to search.
struct Shared<'a>(&'a Builder);

impl Graph for Shared<'_> {
    type Error = std::convert::Infallible;

    fn neighbors(
        &mut self,
        node: NodeId,
        layer: usize,
        out: &mut Vec<NodeId>,
    ) -> Result<(), Self::Error> {
        if let Some(list) = self.0.node(node).and_then(|n| n.list(layer)) {
            out.extend(read(list).neighbors.values().iter().map(|n| n.node()));
        }
        Ok(())
    }

    fn elements(
        &mut self,
        nodes: &[NodeId],
        mut visit: impl FnMut(usize, Element<'_>),
    ) -> Result<(), Self::Error> {
        for (i, id) in nodes.iter().enumerate() {
            if let Some(ahead) = nodes.get(i + 2).and_then(|n| self.0.node(*n)) {
                crate::distance::prefetch(ahead.vector.values());
            }
            if let Some(node) = self.0.node(*id) {
                visit(
                    i,
                    Element {
                        level: node.level(),
                        live: true,
                        vector: node.vector.values(),
                    },
                );
            }
        }
        Ok(())
    }
}
