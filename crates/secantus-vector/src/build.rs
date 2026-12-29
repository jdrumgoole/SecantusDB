//! An HNSW graph built in memory (`hnswbuild.c`): what `CREATE INDEX` makes
//! before it writes the graph out, by as many threads as share the
//! [`Builder`]. It stops taking rows once it holds the memory it was given;
//! the caller writes out what it has and inserts the rest one by one.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock, RwLock};

use crate::hnsw::{
    choose, layer_m, select, Candidate, Element, Entry, Graph, NodeId, Params, Scratch,
    ELEMENT_ROWS,
};

/// A row, as the caller names it.
pub type RowId = i64;

/// Nodes in one allocation.
const CHUNK: usize = 1024;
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

struct List {
    /// The `closer` marks describe this list.
    closer_set: bool,
    neighbors: Vec<Neighbor>,
}

struct Node {
    rows: Mutex<Vec<RowId>>,
    base: RwLock<List>,
    /// Layers 1 and up.
    upper: Box<[RwLock<List>]>,
    vector: Box<[u8]>,
}

impl Node {
    fn list(&self, layer: usize) -> Option<&RwLock<List>> {
        match layer {
            0 => Some(&self.base),
            l => self.upper.get(l - 1),
        }
    }
}

type Chunk = Box<[OnceLock<Node>]>;

/// A graph being built.
pub struct Builder {
    params: Params,
    memory_total: usize,
    memory_used: AtomicUsize,
    nodes: Box<[OnceLock<Chunk>]>,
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
        // No node is smaller than its lists.
        let least = std::mem::size_of::<Node>() + layer_m(params.m, 0) * 8;
        let most = (memory_total / least + CHUNK * 2).min(MAX_NODES);
        Builder {
            params,
            memory_total,
            memory_used: AtomicUsize::new(0),
            nodes: (0..most.div_ceil(CHUNK)).map(|_| OnceLock::new()).collect(),
            len: AtomicUsize::new(0),
            entry: RwLock::new(None),
            rows: AtomicUsize::new(0),
        }
    }

    /// The bytes it holds.
    pub fn memory_used(&self) -> usize {
        self.memory_used.load(Ordering::Relaxed)
    }

    /// The rows it holds.
    pub fn rows(&self) -> usize {
        self.rows.load(Ordering::Relaxed)
    }

    /// Its nodes, named from 0.
    pub fn len(&self) -> usize {
        let given = self.len.load(Ordering::Acquire);
        given.min(self.nodes.len() * CHUNK)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn entry(&self) -> Option<Entry> {
        *read(&self.entry)
    }

    fn node(&self, id: NodeId) -> Option<&Node> {
        let id = id as usize;
        self.nodes.get(id / CHUNK)?.get()?.get(id % CHUNK)?.get()
    }

    /// The highest layer of a node.
    pub fn level(&self, id: NodeId) -> usize {
        self.node(id).map_or(0, |n| n.upper.len())
    }

    /// A node of the finished graph.
    pub fn built(&self, id: NodeId) -> Option<Built<'_>> {
        let node = self.node(id)?;
        let list = |l: &RwLock<List>| read(l).neighbors.iter().map(|n| n.node()).collect();
        Some(Built {
            level: node.upper.len(),
            vector: &node.vector,
            rows: node.rows.lock().unwrap_or_else(|e| e.into_inner()).clone(),
            neighbors: std::iter::once(&node.base)
                .chain(node.upper.iter())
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
                for n in neighbors.iter().flat_map(|l| l.neighbors.iter()) {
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
    /// holds the memory it was given.
    pub fn insert(&self, row: RowId, vector: &[u8], level: usize, scratch: &mut Scratch) -> bool {
        if self.memory_used() >= self.memory_total {
            return false;
        }
        // Held to the end: a node that raises the entry point is placed
        // alone, as nothing else would find it meanwhile.
        let shared = read(&self.entry);
        if shared.is_some_and(|e| level <= e.level) {
            return self
                .insert_from(*shared, row, vector, level, scratch)
                .is_some();
        }
        drop(shared);
        let mut alone = write(&self.entry);
        let Some(node) = self.insert_from(*alone, row, vector, level, scratch) else {
            return false;
        };
        if let Some(node) = node {
            if alone.is_none_or(|e| level > e.level) {
                *alone = Some(Entry { node, level });
            }
        }
        true
    }

    /// `None` when there is no room, else the node added, if one was.
    fn insert_from(
        &self,
        entry: Option<Entry>,
        row: RowId,
        vector: &[u8],
        level: usize,
        scratch: &mut Scratch,
    ) -> Option<Option<NodeId>> {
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
            let near = self.node(c.node)?;
            if *near.vector != *vector {
                break;
            }
            let mut rows = near.rows.lock().unwrap_or_else(|e| e.into_inner());
            if rows.len() < ELEMENT_ROWS {
                rows.push(row);
                self.rows.fetch_add(1, Ordering::Relaxed);
                self.memory_used.fetch_add(8, Ordering::Relaxed);
                return Some(None);
            }
        }
        let id = self.len.fetch_add(1, Ordering::AcqRel);
        if id >= self.nodes.len() * CHUNK {
            return None;
        }
        let list = |layer: usize| {
            let mut neighbors = Vec::with_capacity(layer_m(self.params.m, layer));
            neighbors.extend(
                chosen[layer]
                    .iter()
                    .map(|c| Neighbor::new(c.node, c.distance, false)),
            );
            RwLock::new(List {
                closer_set: false,
                neighbors,
            })
        };
        let node = Node {
            rows: Mutex::new(vec![row]),
            base: list(0),
            upper: (1..=level).map(list).collect(),
            vector: vector.into(),
        };
        let per_layer = |layer: usize| {
            std::mem::size_of::<RwLock<List>>() + 16 + layer_m(self.params.m, layer) * 8
        };
        // What the allocator takes for each block is counted too.
        let size = std::mem::size_of::<OnceLock<Node>>()
            + 48
            + vector.len()
            + (0..=level).map(per_layer).sum::<usize>();
        self.memory_used.fetch_add(size, Ordering::Relaxed);
        let chunk =
            self.nodes[id / CHUNK].get_or_init(|| (0..CHUNK).map(|_| OnceLock::new()).collect());
        let set = chunk[id % CHUNK].set(node);
        debug_assert!(set.is_ok(), "a node's place is its own");
        self.rows.fetch_add(1, Ordering::Relaxed);
        let id = id as NodeId;
        for (layer, chosen) in chosen.iter().enumerate().rev() {
            for c in chosen {
                self.connect(*c, layer, id, vector);
            }
        }
        Some(Some(id))
    }

    /// `HnswUpdateConnection` in memory: `new` asks to be on `at`'s list.
    fn connect(&self, at: Candidate, layer: usize, new: NodeId, vector: &[u8]) {
        let Some(list) = self.node(at.node).and_then(|n| n.list(layer)) else {
            return;
        };
        let lm = layer_m(self.params.m, layer);
        let mut list = write(list);
        if list.neighbors.len() < lm {
            list.neighbors.push(Neighbor::new(new, at.distance, false));
            return;
        }
        let mut order: Vec<(Candidate, bool)> = list
            .neighbors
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
                Some(n) if c.node != new => &*n.vector,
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
        list.neighbors.clear();
        list.neighbors.extend(
            candidates
                .iter()
                .zip(&closer)
                .filter(|(c, _)| c.node != pruned)
                .map(|(c, closer)| Neighbor::new(c.node, c.distance, *closer)),
        );
        list.closer_set = true;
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
            out.extend(read(list).neighbors.iter().map(|n| n.node()));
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
                crate::distance::prefetch(&ahead.vector);
            }
            if let Some(node) = self.0.node(*id) {
                visit(
                    i,
                    Element {
                        level: node.upper.len(),
                        live: true,
                        vector: &node.vector,
                    },
                );
            }
        }
        Ok(())
    }
}
