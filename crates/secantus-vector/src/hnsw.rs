//! The hierarchical navigable small world index of pgvector 0.6.0
//! (`hnswutils.c`, `hnswinsert.c`, `hnswscan.c`, `hnswvacuum.c`), over nodes
//! read through [`Graph`].
//!
//! Nothing here writes: an insert or a repair is worked out against the
//! graph as it stands and returned as a [`Placed`] (the node's own neighbours
//! and the [`Link`]s its neighbours take), which the store writes in one
//! step. A neighbour whose list has changed since it was read is worked out
//! again with [`link`]. A graph built in memory is in [`crate::build`].

use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::hash::{BuildHasherDefault, Hasher};

use crate::distance::{hamming, int8, norm, to_bytes, Kernels};

pub const MIN_M: usize = 2;
pub const MAX_M: usize = 100;
pub const DEFAULT_M: usize = 16;
pub const MIN_EF_CONSTRUCTION: usize = 4;
pub const MAX_EF_CONSTRUCTION: usize = 1000;
pub const DEFAULT_EF_CONSTRUCTION: usize = 64;
pub const MIN_EF_SEARCH: usize = 1;
pub const MAX_EF_SEARCH: usize = 1000;
pub const DEFAULT_EF_SEARCH: usize = 40;
/// The most dimensions an indexed vector may have.
pub const MAX_DIMENSIONS: usize = 2000;
/// The nodes a walk brings down from each layer above the ones it is for.
/// `HnswSearchLayer` brings one, which between clusters of vectors is often
/// in the wrong one: of 100,000 vectors in 200 clusters, a search keeping 10
/// found 78 % of the nearest from one and 87 % from four, for a tenth more
/// vectors read, and one keeping 40 found 94.5 % and 98.7 %.
const DESCENT: usize = 4;
/// The rows one element stands for, when their vectors are equal.
pub const ELEMENT_ROWS: usize = 10;

/// A node's name in its store.
pub type NodeId = u64;

/// What an index orders by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Metric {
    /// `<->`, ordered by its square.
    L2,
    /// `<#>`.
    InnerProduct,
    /// `<=>`: the inner product of normalised vectors, as they are stored.
    Cosine,
    /// [`Metric::L2`] of vectors of signed bytes.
    L2Int8,
    /// [`Metric::InnerProduct`] of vectors of signed bytes.
    InnerProductInt8,
    /// One less the cosine of vectors of signed bytes, stored as they are.
    CosineInt8,
    /// The bits two packed bit vectors differ in, which is the square of
    /// their L2 distance.
    Hamming,
}

impl Metric {
    pub const ALL: [Metric; 7] = [
        Metric::L2,
        Metric::InnerProduct,
        Metric::Cosine,
        Metric::L2Int8,
        Metric::InnerProductInt8,
        Metric::CosineInt8,
        Metric::Hamming,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Metric::L2 => "l2",
            Metric::InnerProduct => "ip",
            Metric::Cosine => "cosine",
            Metric::L2Int8 => "l2Int8",
            Metric::InnerProductInt8 => "ipInt8",
            Metric::CosineInt8 => "cosineInt8",
            Metric::Hamming => "hamming",
        }
    }

    pub fn from_name(name: &str) -> Option<Metric> {
        Metric::ALL.into_iter().find(|m| m.name() == name)
    }

    /// The bytes of a vector of `dimensions`.
    pub fn width(self, dimensions: usize) -> usize {
        match self {
            Metric::L2 | Metric::InnerProduct | Metric::Cosine => dimensions * 4,
            Metric::L2Int8 | Metric::InnerProductInt8 | Metric::CosineInt8 => dimensions,
            Metric::Hamming => dimensions.div_ceil(8),
        }
    }

    /// The dimensions of a vector of `width` bytes.
    pub fn dimensions(self, width: usize) -> usize {
        match self {
            Metric::L2 | Metric::InnerProduct | Metric::Cosine => width / 4,
            Metric::L2Int8 | Metric::InnerProductInt8 | Metric::CosineInt8 => width,
            Metric::Hamming => width * 8,
        }
    }

    /// The distance the index compares.
    #[inline]
    pub fn distance(self, kernels: &Kernels, a: &[u8], b: &[u8]) -> f32 {
        match self {
            Metric::L2 => kernels.l2_squared(a, b),
            Metric::InnerProduct | Metric::Cosine => -kernels.inner_product(a, b),
            Metric::L2Int8 => int8::l2_squared(a, b) as f32,
            Metric::InnerProductInt8 => -(int8::inner_product(a, b) as f32),
            Metric::CosineInt8 => 1.0 - int8::cosine(a, b),
            Metric::Hamming => hamming(a, b) as f32,
        }
    }

    /// `v` as the index stores it, or `None` for one it does not hold (a
    /// zero vector has no cosine).
    pub fn stored(self, v: &[u8]) -> Option<std::borrow::Cow<'_, [u8]>> {
        match self {
            Metric::CosineInt8 => return v.iter().any(|b| *b != 0).then(|| v.into()),
            Metric::Cosine => {}
            _ => return Some(v.into()),
        }
        let norm = norm(v);
        if norm > 0.0 {
            let unit: Vec<f32> = crate::distance::elements(v)
                .map(|x| (f64::from(x) / norm) as f32)
                .collect();
            Some(to_bytes(&unit).into())
        } else {
            None
        }
    }

    /// `v` as a search compares it: as it is when it cannot be normalised.
    pub fn query(self, v: &[u8]) -> std::borrow::Cow<'_, [u8]> {
        self.stored(v).unwrap_or_else(|| v.into())
    }
}

/// `HnswGetLayerM`: the neighbours a node has at `layer`.
pub fn layer_m(m: usize, layer: usize) -> usize {
    if layer == 0 {
        m * 2
    } else {
        m
    }
}

/// `HnswGetMl`.
pub fn level_factor(m: usize) -> f64 {
    1.0 / (m as f64).ln()
}

/// `HnswGetMaxLevel`: the levels whose neighbours fit one of pgvector's
/// pages.
pub fn max_level(m: usize) -> usize {
    ((8192 - 24 - 8 - 4 - 4) / 6 / m).saturating_sub(2).min(255)
}

/// A new node's level, from `random` in (0, 1].
pub fn level_of(random: f64, m: usize) -> usize {
    ((-random.ln() * level_factor(m)) as usize).min(max_level(m))
}

/// One node as a store hands it over.
pub struct Element<'a> {
    pub level: usize,
    /// It stands for some row. One that does not is about to be vacuumed.
    pub live: bool,
    pub vector: &'a [u8],
}

/// The nodes of a graph, read as they are needed.
pub trait Graph {
    type Error;

    /// Append `node`'s neighbours at `layer` to `out`.
    fn neighbors(
        &mut self,
        node: NodeId,
        layer: usize,
        out: &mut Vec<NodeId>,
    ) -> Result<(), Self::Error>;

    /// Call `visit` with each of `nodes` the store holds, in any order, and
    /// its position in `nodes`.
    fn elements(
        &mut self,
        nodes: &[NodeId],
        visit: impl FnMut(usize, Element<'_>),
    ) -> Result<(), Self::Error>;
}

/// The node every search starts from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    pub node: NodeId,
    pub level: usize,
}

/// A node met by a search, and how far it is.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Candidate {
    pub distance: f32,
    pub node: NodeId,
    pub live: bool,
}

impl Candidate {
    fn order(&self, other: &Self) -> Ordering {
        self.distance
            .total_cmp(&other.distance)
            .then(self.node.cmp(&other.node))
    }
}

/// Nearest first out of a heap.
struct Nearest(Candidate);
/// Furthest first out of a heap.
struct Furthest(Candidate);

macro_rules! heap_order {
    ($t:ident, $a:ident, $b:ident, $e:expr) => {
        impl Ord for $t {
            fn cmp(&self, other: &Self) -> Ordering {
                let ($a, $b) = (&self.0, &other.0);
                $e
            }
        }
        impl PartialOrd for $t {
            fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
                Some(self.cmp(other))
            }
        }
        impl PartialEq for $t {
            fn eq(&self, other: &Self) -> bool {
                self.cmp(other).is_eq()
            }
        }
        impl Eq for $t {}
    };
}
heap_order!(Nearest, a, b, b.order(a));
heap_order!(Furthest, a, b, a.order(b));

/// The nodes a search has met: an open-addressed set emptied without
/// touching its slots.
#[derive(Default)]
struct Visited {
    slots: Vec<(u32, NodeId)>,
    round: u32,
    len: usize,
}

impl Visited {
    fn start(&mut self, expected: usize) {
        let want = (expected * 2).next_power_of_two().max(256);
        if self.slots.len() < want || self.round == u32::MAX {
            self.slots = vec![(0, 0); want.max(self.slots.len())];
            self.round = 0;
        }
        self.round += 1;
        self.len = 0;
    }

    /// Add `node`; whether it is new.
    #[inline]
    fn insert(&mut self, node: NodeId) -> bool {
        if (self.len + 1) * 2 > self.slots.len() {
            self.grow();
        }
        let mask = self.slots.len() - 1;
        let mut at = (node.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 32) as usize & mask;
        loop {
            let slot = &mut self.slots[at];
            if slot.0 != self.round {
                *slot = (self.round, node);
                self.len += 1;
                return true;
            }
            if slot.1 == node {
                return false;
            }
            at = (at + 1) & mask;
        }
    }

    fn grow(&mut self) {
        let old = std::mem::take(&mut self.slots);
        self.slots = vec![(0, 0); old.len() * 2];
        let round = std::mem::replace(&mut self.round, 1);
        self.len = 0;
        for (r, node) in old {
            if r == round {
                self.insert(node);
            }
        }
    }
}

/// What a search needs besides the graph, kept from one to the next.
#[derive(Default)]
pub struct Scratch {
    visited: Visited,
    near: BinaryHeap<Nearest>,
    found: BinaryHeap<Furthest>,
    neighbors: Vec<NodeId>,
    fresh: Vec<NodeId>,
    distances: Vec<Option<(f32, usize, bool)>>,
    vectors: Vectors,
}

/// An index's shape and how its vectors are compared.
#[derive(Clone, Copy)]
pub struct Params {
    pub m: usize,
    pub ef_construction: usize,
    pub metric: Metric,
    pub kernels: Kernels,
}

impl Params {
    fn distance(&self, a: &[u8], b: &[u8]) -> f32 {
        self.metric.distance(&self.kernels, a, b)
    }
}

/// How a layer is searched.
struct Layer {
    layer: usize,
    ef: usize,
    /// Nodes that stand for no row do not count towards `ef`: a repair's
    /// search, which must find enough nodes that will stay.
    live_only: bool,
}

/// `HnswSearchLayer`: the `ef` nodes nearest to `q` that a walk from `from`
/// finds, nearest first.
fn search_layer<G: Graph>(
    graph: &mut G,
    params: &Params,
    q: &[u8],
    from: &[Candidate],
    how: Layer,
    scratch: &mut Scratch,
) -> Result<Vec<Candidate>, G::Error> {
    let Layer {
        layer,
        ef,
        live_only,
    } = how;
    let Scratch {
        visited,
        near,
        found,
        neighbors,
        fresh,
        distances,
        ..
    } = scratch;
    visited.start(ef * params.m * 2);
    near.clear();
    found.clear();
    let mut counted = 0;
    for c in from {
        visited.insert(c.node);
        near.push(Nearest(*c));
        found.push(Furthest(*c));
        counted += usize::from(!live_only || c.live);
    }
    while let Some(Nearest(c)) = near.pop() {
        if found.peek().is_some_and(|f| c.distance > f.0.distance) {
            break;
        }
        neighbors.clear();
        graph.neighbors(c.node, layer, neighbors)?;
        fresh.clear();
        fresh.extend(neighbors.iter().copied().filter(|n| visited.insert(*n)));
        distances.clear();
        distances.resize(fresh.len(), None);
        graph.elements(fresh, |i, e| {
            distances[i] = Some((params.distance(q, e.vector), e.level, e.live));
        })?;
        for (node, met) in fresh.iter().zip(distances.iter()) {
            let Some((distance, level, live)) = *met else {
                continue;
            };
            if level < layer {
                continue;
            }
            let furthest = found.peek().map_or(f32::INFINITY, |f| f.0.distance);
            if distance < furthest || counted < ef {
                let e = Candidate {
                    distance,
                    node: *node,
                    live,
                };
                near.push(Nearest(e));
                found.push(Furthest(e));
                if !live_only || live {
                    counted += 1;
                    if counted > ef {
                        found.pop();
                    }
                }
            }
        }
    }
    let mut out: Vec<Candidate> = found.drain().map(|f| f.0).collect();
    out.sort_unstable_by(Candidate::order);
    Ok(out)
}

/// The entry point as a candidate, `None` when the store has lost it.
fn enter<G: Graph>(
    graph: &mut G,
    params: &Params,
    q: &[u8],
    entry: Entry,
) -> Result<Option<Candidate>, G::Error> {
    let mut at = None;
    graph.elements(&[entry.node], |_, e| {
        at = Some(Candidate {
            distance: params.distance(q, e.vector),
            node: entry.node,
            live: e.live,
        });
    })?;
    Ok(at)
}

/// `GetScanItems`: the nodes nearest to `q` (see [`Metric::query`]) a search
/// keeping `ef_search` of them finds, nearest first.
pub fn search<G: Graph>(
    graph: &mut G,
    params: &Params,
    entry: Entry,
    q: &[u8],
    ef_search: usize,
    scratch: &mut Scratch,
) -> Result<Vec<Candidate>, G::Error> {
    let Some(start) = enter(graph, params, q, entry)? else {
        return Ok(Vec::new());
    };
    let mut at = vec![start];
    for layer in (1..=entry.level).rev() {
        let how = Layer {
            layer,
            ef: DESCENT.min(ef_search),
            live_only: false,
        };
        at = search_layer(graph, params, q, &at, how, scratch)?;
    }
    let how = Layer {
        layer: 0,
        ef: ef_search,
        live_only: false,
    };
    search_layer(graph, params, q, &at, how, scratch)
}

/// The outcome of [`select`].
pub(crate) struct Selected {
    /// Positions in the candidates.
    pub(crate) kept: Vec<usize>,
    /// The one left out that an existing list gives up.
    pub(crate) pruned: Option<usize>,
}

/// `SelectNeighbors`: `lm` of `candidates` (nearest first), those closer to
/// the node than to one another before the rest.
///
/// `closer` is what the last selection over the same list found, `cached`
/// whether it still holds but for the candidate `new`.
pub(crate) fn select<E>(
    candidates: &[Candidate],
    lm: usize,
    closer: &mut [bool],
    cached: bool,
    new: Option<usize>,
    mut distance: impl FnMut(usize, usize) -> Result<f32, E>,
) -> Result<Selected, E> {
    let n = candidates.len();
    if n <= lm {
        return Ok(Selected {
            kept: (0..n).collect(),
            pruned: None,
        });
    }
    let mut check = |e: usize, among: &[usize]| -> Result<bool, E> {
        for r in among {
            if distance(e, *r)? <= candidates[e].distance {
                return Ok(false);
            }
        }
        Ok(true)
    };
    let mut kept: Vec<usize> = Vec::with_capacity(lm);
    let mut discarded: Vec<usize> = Vec::new();
    let mut added: Vec<usize> = Vec::new();
    let mut removed_any = false;
    let mut at = 0;
    while at < n && kept.len() < lm {
        let e = at;
        at += 1;
        if !cached {
            closer[e] = check(e, &kept)?;
        } else if !added.is_empty() {
            if closer[e] {
                closer[e] = check(e, &added)?;
                removed_any |= !closer[e];
            } else if removed_any {
                closer[e] = check(e, &kept)?;
                if closer[e] {
                    added.push(e);
                }
            }
        } else if Some(e) == new {
            closer[e] = check(e, &kept)?;
            if closer[e] {
                added.push(e);
            }
        }
        if closer[e] {
            kept.push(e);
        } else {
            discarded.push(e);
        }
    }
    let mut rest = discarded.into_iter();
    while kept.len() < lm {
        let Some(e) = rest.next() else { break };
        kept.push(e);
    }
    let pruned = rest.next().or((at < n).then_some(n - 1));
    Ok(Selected { kept, pruned })
}

/// Vectors copied out of a graph, each once.
#[derive(Default)]
struct Vectors {
    width: usize,
    bytes: Vec<u8>,
    at: std::collections::HashMap<NodeId, (usize, bool), BuildHasherDefault<ByNumber>>,
}

/// A hash of one node's id, which nobody chose.
#[derive(Default)]
struct ByNumber(u64);

impl Hasher for ByNumber {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        bytes.iter().for_each(|b| self.write_u64((*b).into()));
    }
    fn write_u64(&mut self, n: u64) {
        // The table looks at both ends of a hash.
        let h = (self.0 ^ n).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        self.0 = h ^ h >> 32;
    }
}

impl Vectors {
    /// The most bytes of them kept for another graph's.
    const KEPT: usize = 1 << 20;

    /// Forget them.
    fn clear(&mut self) {
        if self.bytes.capacity() > Self::KEPT {
            *self = Vectors::default();
        }
        self.width = 0;
        self.bytes.clear();
        self.at.clear();
    }

    fn load<G: Graph>(&mut self, graph: &mut G, nodes: &[NodeId]) -> Result<(), G::Error> {
        let missing: Vec<NodeId> = nodes
            .iter()
            .copied()
            .filter(|n| !self.at.contains_key(n))
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        let Vectors { bytes, at, width } = self;
        graph.elements(&missing, |i, e| {
            if *width == 0 {
                *width = e.vector.len();
            }
            if e.vector.len() == *width {
                at.insert(missing[i], (bytes.len(), e.live));
                bytes.extend_from_slice(e.vector);
            }
        })
    }

    fn get(&self, node: NodeId) -> Option<(&[u8], bool)> {
        self.at
            .get(&node)
            .map(|(at, live)| (&self.bytes[*at..*at + self.width], *live))
    }
}

/// A neighbour's new list at one layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    pub node: NodeId,
    pub layer: usize,
    /// Its list as it was read, which it must still be when `list` is
    /// written.
    pub was: Vec<NodeId>,
    pub list: Vec<NodeId>,
}

/// Where a node goes in the graph.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Placed {
    /// Its neighbours, by layer from 0, nearest first.
    pub neighbors: Vec<Vec<NodeId>>,
    /// What those of its neighbours that take it as theirs become.
    pub links: Vec<Link>,
    /// Neighbours at layer 0 whose vector is the same: the node's row may
    /// join the first of them that has room instead ([`ELEMENT_ROWS`]).
    pub duplicates: Vec<NodeId>,
}

/// `HnswUpdateConnection`: `node`'s list `was` at `layer` once `new` (a
/// neighbour of its own) asks to be on it. `None` when it stays as it is.
fn relist<G: Graph>(
    graph: &mut G,
    params: &Params,
    vectors: &mut Vectors,
    (node, layer): (NodeId, usize),
    was: &[NodeId],
    new: (NodeId, &[u8]),
) -> Result<Option<Vec<NodeId>>, G::Error> {
    if was.contains(&new.0) {
        return Ok(None);
    }
    let lm = layer_m(params.m, layer);
    if was.len() < lm {
        let mut list = was.to_vec();
        list.push(new.0);
        return Ok(Some(list));
    }
    vectors.load(graph, &[node])?;
    vectors.load(graph, was)?;
    let Some((own, _)) = vectors.get(node) else {
        return Ok(None);
    };
    let mut candidates = Vec::with_capacity(was.len() + 1);
    let mut gone = None;
    for (i, n) in was.iter().enumerate() {
        match vectors.get(*n) {
            // One that is going makes way at once.
            None | Some((_, false)) => {
                gone = Some(i);
                break;
            }
            Some((v, live)) => candidates.push(Candidate {
                distance: params.distance(own, v),
                node: *n,
                live,
            }),
        }
    }
    let pruned = match gone {
        Some(i) => Some(was[i]),
        None => {
            candidates.push(Candidate {
                distance: params.distance(own, new.1),
                node: new.0,
                live: true,
            });
            candidates.sort_unstable_by(Candidate::order);
            let vector: Vec<&[u8]> = candidates
                .iter()
                .map(|c| vectors.get(c.node).map_or(new.1, |v| v.0))
                .collect();
            let mut closer = vec![false; candidates.len()];
            let selected = select(&candidates, lm, &mut closer, false, None, |a, b| {
                Ok::<_, G::Error>(params.distance(vector[a], vector[b]))
            })?;
            selected.pruned.map(|p| candidates[p].node)
        }
    };
    let Some(pruned) = pruned.filter(|p| *p != new.0) else {
        return Ok(None);
    };
    Ok(Some(
        was.iter()
            .map(|n| if *n == pruned { new.0 } else { *n })
            .collect(),
    ))
}

/// Ask `node` to take `new` on its list at `layer`, as the graph now is.
pub fn link<G: Graph>(
    graph: &mut G,
    params: &Params,
    node: NodeId,
    layer: usize,
    new: (NodeId, &[u8]),
) -> Result<Option<Link>, G::Error> {
    let mut was = Vec::new();
    graph.neighbors(node, layer, &mut was)?;
    let list = relist(
        graph,
        params,
        &mut Vectors::default(),
        (node, layer),
        &was,
        new,
    )?;
    Ok(list.map(|list| Link {
        node,
        layer,
        was,
        list,
    }))
}

/// `HnswFindElementNeighbors`: the neighbours of a node of this level and
/// (stored) vector, by layer from 0. With `existing` it is that node of the
/// graph, which is not its own neighbour. `scratch` is left with the vectors
/// of those it chose from.
pub(crate) fn choose<G: Graph>(
    graph: &mut G,
    params: &Params,
    entry: Option<Entry>,
    vector: &[u8],
    level: usize,
    existing: Option<NodeId>,
    scratch: &mut Scratch,
) -> Result<Vec<Vec<Candidate>>, G::Error> {
    let mut chosen: Vec<Vec<Candidate>> = vec![Vec::new(); level + 1];
    scratch.vectors.clear();
    let Some(entry) = entry else {
        return Ok(chosen);
    };
    let Some(start) = enter(graph, params, vector, entry)? else {
        return Ok(chosen);
    };
    let live_only = existing.is_some();
    let mut at = vec![start];
    for layer in (level + 1..=entry.level).rev() {
        let how = Layer {
            layer,
            ef: DESCENT,
            live_only,
        };
        at = search_layer(graph, params, vector, &at, how, scratch)?;
    }
    // One more, for the node itself.
    let ef = params.ef_construction + usize::from(live_only);
    for layer in (0..=level.min(entry.level)).rev() {
        let how = Layer {
            layer,
            ef,
            live_only,
        };
        at = search_layer(graph, params, vector, &at, how, scratch)?;
        // Nodes that are going help the search but are no neighbours.
        let stay: Vec<Candidate> = at
            .iter()
            .copied()
            .filter(|c| c.live && existing != Some(c.node))
            .collect();
        let lm = layer_m(params.m, layer);
        if stay.len() <= lm {
            chosen[layer] = stay;
            continue;
        }
        let nodes: Vec<NodeId> = stay.iter().map(|c| c.node).collect();
        scratch.vectors.load(graph, &nodes)?;
        let vector_of: Vec<&[u8]> = nodes
            .iter()
            .map(|n| scratch.vectors.get(*n).map_or(vector, |v| v.0))
            .collect();
        let mut closer = vec![false; stay.len()];
        let selected = select(&stay, lm, &mut closer, false, None, |a, b| {
            Ok::<_, G::Error>(params.distance(vector_of[a], vector_of[b]))
        })?;
        chosen[layer] = selected.kept.into_iter().map(|i| stay[i]).collect();
    }
    Ok(chosen)
}

/// Where a node of this level and (stored) vector goes: its neighbours
/// ([`choose`]) and what they take of it (`HnswUpdateNeighborsOnDisk`). With
/// `existing` it is a node of the graph already, being given new neighbours.
pub fn place<G: Graph>(
    graph: &mut G,
    params: &Params,
    entry: Option<Entry>,
    (node, vector, level): (NodeId, &[u8], usize),
    existing: bool,
    scratch: &mut Scratch,
) -> Result<Placed, G::Error> {
    let own = existing.then_some(node);
    let chosen = choose(graph, params, entry, vector, level, own, scratch)?;
    let mut placed = Placed::default();
    let vectors = &mut scratch.vectors;
    if !existing {
        let nearest: Vec<NodeId> = chosen[0].iter().map(|c| c.node).collect();
        vectors.load(graph, &nearest)?;
        placed.duplicates = nearest
            .into_iter()
            .take_while(|n| vectors.get(*n).is_some_and(|(v, _)| v == vector))
            .collect();
    }
    let mut was = Vec::new();
    for (layer, chosen) in chosen.iter().enumerate().rev() {
        for c in chosen {
            was.clear();
            graph.neighbors(c.node, layer, &mut was)?;
            let to = (c.node, layer);
            if let Some(list) = relist(graph, params, vectors, to, &was, (node, vector))? {
                placed.links.push(Link {
                    node: c.node,
                    layer,
                    was: was.clone(),
                    list,
                });
            }
        }
    }
    placed.neighbors = chosen
        .into_iter()
        .map(|l| l.into_iter().map(|c| c.node).collect())
        .collect();
    Ok(placed)
}

/// `NeedsUpdated`: whether vacuum gives a node new neighbours. One whose
/// layer 0 is not full may have had too many of its candidates deleted while
/// it was inserted.
pub fn needs_repair(lists: &[Vec<NodeId>], m: usize, deleted: impl Fn(NodeId) -> bool) -> bool {
    lists.first().is_none_or(|l| l.len() < layer_m(m, 0))
        || lists.iter().flatten().any(|n| deleted(*n))
}

#[cfg(test)]
mod tests;
