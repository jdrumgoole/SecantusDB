//! The graph algorithms over a plain map of nodes, which writes what
//! [`place`] answers as a store does.

use std::collections::{BTreeMap, BTreeSet};

use super::*;
use crate::build::Builder;
use crate::distance::kernels;

struct Rng(u64);

impl Rng {
    fn unit(&mut self) -> f64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        ((self.0 >> 11) + 1) as f64 / (1u64 << 53) as f64
    }
}

/// Points around a few hundred centres.
fn clustered(n: usize, dim: usize, seed: u64) -> Vec<Vec<u8>> {
    let mut rng = Rng(seed);
    let centres: Vec<Vec<f64>> = (0..200)
        .map(|_| (0..dim).map(|_| rng.unit() * 10.0).collect())
        .collect();
    (0..n)
        .map(|_| {
            let c = &centres[(rng.unit() * 199.0) as usize];
            let v: Vec<f32> = c.iter().map(|x| (x + rng.unit() * 6.0) as f32).collect();
            to_bytes(&v)
        })
        .collect()
}

#[derive(Default)]
struct Node {
    level: usize,
    rows: Vec<i64>,
    vector: Vec<u8>,
    lists: Vec<Vec<NodeId>>,
}

#[derive(Default)]
struct Store {
    nodes: BTreeMap<NodeId, Node>,
    entry: Option<Entry>,
    next: NodeId,
}

impl Graph for Store {
    type Error = std::convert::Infallible;
    fn neighbors(
        &mut self,
        node: NodeId,
        layer: usize,
        out: &mut Vec<NodeId>,
    ) -> Result<(), Self::Error> {
        if let Some(l) = self.nodes.get(&node).and_then(|n| n.lists.get(layer)) {
            out.extend(l);
        }
        Ok(())
    }
    fn elements(
        &mut self,
        nodes: &[NodeId],
        mut visit: impl FnMut(usize, Element<'_>),
    ) -> Result<(), Self::Error> {
        for (i, n) in nodes.iter().enumerate() {
            if let Some(n) = self.nodes.get(n) {
                visit(
                    i,
                    Element {
                        level: n.level,
                        live: !n.rows.is_empty(),
                        vector: &n.vector,
                    },
                );
            }
        }
        Ok(())
    }
}

impl Store {
    fn insert(&mut self, p: &Params, row: i64, v: &[u8], rng: &mut Rng, s: &mut Scratch) {
        let Some(v) = p.metric.stored(v) else { return };
        let level = level_of(rng.unit(), p.m);
        let id = self.next;
        let entry = self.entry;
        let Ok(placed) = place(&mut *self, p, entry, (id, &v, level), false, s);
        for d in &placed.duplicates {
            let rows = &mut self.nodes.get_mut(d).unwrap().rows;
            if (1..ELEMENT_ROWS).contains(&rows.len()) {
                rows.push(row);
                return;
            }
        }
        self.next += 1;
        self.nodes.insert(
            id,
            Node {
                level,
                rows: vec![row],
                vector: v.to_vec(),
                lists: placed.neighbors,
            },
        );
        self.write(placed.links);
        if self.entry.is_none_or(|e| level > e.level) {
            self.entry = Some(Entry { node: id, level });
        }
    }

    fn write(&mut self, links: Vec<Link>) {
        for l in links {
            let list = &mut self.nodes.get_mut(&l.node).unwrap().lists[l.layer];
            assert_eq!(*list, l.was);
            *list = l.list;
        }
    }

    fn of(b: &Builder) -> Store {
        let nodes = (0..b.len() as NodeId).map(|id| {
            let n = b.built(id).unwrap();
            let node = Node {
                level: n.level,
                rows: n.rows,
                vector: n.vector.to_vec(),
                lists: n.neighbors,
            };
            (id, node)
        });
        Store {
            nodes: nodes.collect(),
            entry: b.entry(),
            next: b.len() as NodeId,
        }
    }

    /// Lists no longer than they may be, of nodes there are, each once.
    fn check(&self, m: usize) {
        for (id, n) in &self.nodes {
            assert_eq!(n.lists.len(), n.level + 1);
            for (layer, l) in n.lists.iter().enumerate() {
                assert!(l.len() <= layer_m(m, layer), "{} at {layer}", l.len());
                assert_eq!(l.iter().collect::<BTreeSet<_>>().len(), l.len());
                for o in l {
                    assert_ne!(o, id);
                    assert!(self.nodes[o].level >= layer);
                }
            }
        }
    }

    fn recall(&mut self, p: &Params, data: &[(i64, &Vec<u8>)], queries: &[Vec<u8>]) -> f64 {
        let mut s = Scratch::default();
        let mut hits = 0;
        for q in queries {
            let q = p.metric.query(q);
            let mut exact: Vec<(f32, i64)> = data
                .iter()
                .filter_map(|(r, v)| Some((p.distance(&q, &p.metric.stored(v)?), *r)))
                .collect();
            exact.sort_by(|a, b| a.0.total_cmp(&b.0));
            let cut = exact[9].0;
            let entry = self.entry.unwrap();
            let Ok(found) = search(&mut *self, p, entry, &q, 40, &mut s);
            assert!(found.is_sorted_by(|a, b| a.distance <= b.distance));
            let rows = found.iter().flat_map(|c| {
                let rows = self.nodes[&c.node].rows.len();
                std::iter::repeat_n(c.distance, rows)
            });
            hits += rows.take(10).filter(|d| *d <= cut).count();
        }
        hits as f64 / (queries.len() * 10) as f64
    }
}

fn params(metric: Metric) -> Params {
    Params {
        m: 16,
        ef_construction: 64,
        metric,
        kernels: kernels(),
    }
}

/// Float vectors of [`clustered`] as `metric` reads them.
fn as_read(metric: Metric, of: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
    let signed = |x: f32| ((x - 8.0) * 15.0) as i8;
    let convert = |v: Vec<u8>| -> Vec<u8> {
        let mut values = crate::distance::elements(&v);
        match metric {
            Metric::L2 | Metric::InnerProduct | Metric::Cosine => v.clone(),
            Metric::L2Int8 | Metric::InnerProductInt8 | Metric::CosineInt8 => {
                values.map(|x| signed(x) as u8).collect()
            }
            Metric::Hamming => (0..values.len() / 8)
                .map(|_| {
                    let bits = values.by_ref().take(8);
                    bits.fold(0, |b, x| b << 1 | u8::from(x > 8.0))
                })
                .collect(),
        }
    };
    of.into_iter().map(convert).collect()
}

#[test]
fn a_graph_built_one_by_one_finds_the_nearest() {
    for metric in Metric::ALL {
        let dim = if metric == Metric::Hamming { 256 } else { 16 };
        let data = as_read(metric, clustered(1200, dim, 7));
        let queries = as_read(metric, clustered(30, dim, 8));
        assert_eq!(data[0].len(), metric.width(dim));
        assert_eq!(metric.dimensions(data[0].len()), dim);
        assert_eq!(Metric::from_name(metric.name()), Some(metric));
        let p = params(metric);
        let (mut store, mut rng, mut s) = (Store::default(), Rng(3), Scratch::default());
        for (i, v) in data.iter().enumerate() {
            store.insert(&p, i as i64, v, &mut rng, &mut s);
        }
        store.check(p.m);
        let rows: Vec<(i64, &Vec<u8>)> = (0..).zip(&data).collect();
        let recall = store.recall(&p, &rows, &queries);
        // The largest inner products are far from their own nodes, which
        // pgvector's graph finds less well too.
        let inner = matches!(metric, Metric::InnerProduct | Metric::InnerProductInt8);
        let least = if inner { 0.7 } else { 0.95 };
        assert!(recall > least, "{metric:?}: {recall}");
    }
}

#[test]
fn a_graph_built_in_memory_by_several_threads_is_as_good() {
    let data = clustered(2400, 16, 9);
    let queries = clustered(30, 16, 10);
    let p = params(Metric::L2);
    let b = Builder::new(p, 1 << 30);
    std::thread::scope(|scope| {
        for t in 0..4 {
            let (b, data) = (&b, &data);
            scope.spawn(move || {
                let (mut rng, mut s) = (Rng(100 + t as u64), Scratch::default());
                for (i, v) in data.iter().enumerate().skip(t).step_by(4) {
                    assert!(b
                        .insert(i as i64, v, level_of(rng.unit(), 16), &mut s)
                        .unwrap());
                }
            });
        }
    });
    assert_eq!(b.rows(), data.len());
    let mut store = Store::of(&b);
    store.check(p.m);
    let rows: Vec<(i64, &Vec<u8>)> = (0..).zip(&data).collect();
    let recall = store.recall(&p, &rows, &queries);
    assert!(recall > 0.95, "{recall}");
    // And it goes on taking rows.
    let more = clustered(200, 16, 11);
    let (mut rng, mut s) = (Rng(5), Scratch::default());
    for (i, v) in more.iter().enumerate() {
        store.insert(&p, 2400 + i as i64, v, &mut rng, &mut s);
    }
    store.check(p.m);
}

#[test]
fn a_builder_stops_at_its_memory() {
    let data = clustered(2000, 24, 9);
    let b = Builder::new(params(Metric::L2), 200_000);
    let (mut rng, mut s) = (Rng(5), Scratch::default());
    let taken = data
        .iter()
        .take_while(|v| b.insert(0, v, level_of(rng.unit(), 16), &mut s).unwrap())
        .count();
    assert!((200..1000).contains(&taken), "{taken}");
    assert!(b.memory_used() < 210_000);
    assert_eq!(b.rows(), taken);
}

#[test]
fn a_graph_goes_on_in_a_file_past_its_memory_and_is_the_same() {
    let data = clustered(3000, 24, 9);
    let p = params(Metric::L2);
    let build = |memory: usize| {
        let mut b = Builder::new(p, memory);
        let (mut rng, mut s) = (Rng(5), Scratch::default());
        let mut fell = None;
        for (i, v) in data.iter().enumerate() {
            let level = level_of(rng.unit(), 16);
            if !b.insert(i as i64, v, level, &mut s).unwrap() {
                assert!(fell.replace(i).is_none(), "twice");
                b.go_on_in(tempfile::tempfile().unwrap());
                assert!(b.insert(i as i64, v, level, &mut s).unwrap());
            }
        }
        (b, fell)
    };
    let ((whole, none), (in_file, fell)) = (build(1 << 30), build(200_000));
    assert!(none.is_none() && fell.is_some_and(|n| n < 1000), "{fell:?}");
    assert_eq!(
        (whole.len(), whole.entry()),
        (in_file.len(), in_file.entry())
    );
    for id in 0..whole.len() as NodeId {
        let (a, b) = (whole.built(id).unwrap(), in_file.built(id).unwrap());
        assert_eq!(
            (a.level, a.vector, a.rows, a.neighbors),
            (b.level, b.vector, b.rows, b.neighbors)
        );
    }
    Store::of(&in_file).check(p.m);
}

#[test]
fn a_file_with_no_room_is_an_error_of_the_insert() {
    let mut b = Builder::new(params(Metric::L2), 0);
    let mut s = Scratch::default();
    // A file nothing can be written to stands in for one.
    let read_only = std::fs::File::open(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"));
    b.go_on_in(read_only.unwrap());
    assert!(b.insert(1, &to_bytes(&[1.0, 2.0]), 0, &mut s).is_err());
    assert_eq!(b.len(), 0);
}

#[test]
fn equal_vectors_share_an_element_ten_at_a_time() {
    let p = params(Metric::L2);
    let v = to_bytes(&[1.0, 2.0]);
    let (mut store, mut rng, mut s) = (Store::default(), Rng(5), Scratch::default());
    for i in 0..25 {
        store.insert(&p, i, &v, &mut rng, &mut s);
    }
    let rows: Vec<usize> = store.nodes.values().map(|n| n.rows.len()).collect();
    assert_eq!(rows.iter().sum::<usize>(), 25);
    assert!(rows.iter().all(|r| *r <= ELEMENT_ROWS), "{rows:?}");
    assert!(rows.len() <= 4, "{rows:?}");
    let b = Builder::new(p, 1 << 20);
    for i in 0..25 {
        assert!(b.insert(i, &v, 0, &mut s).unwrap());
    }
    assert_eq!((b.len(), b.rows()), (3, 25));
}

#[test]
fn repairing_every_node_that_lost_a_neighbour_keeps_the_rest_reachable() {
    let data = clustered(1200, 16, 21);
    let queries = clustered(30, 16, 22);
    let p = params(Metric::L2);
    let (mut store, mut rng, mut s) = (Store::default(), Rng(3), Scratch::default());
    for (i, v) in data.iter().enumerate() {
        store.insert(&p, i as i64, v, &mut rng, &mut s);
    }
    let gone: BTreeSet<NodeId> = (0..1200).filter(|n| n % 3 != 1).collect();
    for n in &gone {
        store.nodes.get_mut(n).unwrap().rows.clear();
    }
    // The highest that stays is the entry point, as vacuum makes it.
    let (node, level) = store
        .nodes
        .iter()
        .filter(|(id, _)| !gone.contains(id))
        .map(|(id, n)| (*id, n.level))
        .max_by_key(|(_, l)| *l)
        .unwrap();
    store.entry = Some(Entry { node, level });
    let ids: Vec<NodeId> = store.nodes.keys().copied().collect();
    for id in ids.into_iter().filter(|n| !gone.contains(n)) {
        let n = &store.nodes[&id];
        if id == node || !needs_repair(&n.lists, 16, |n| gone.contains(&n)) {
            continue;
        }
        let (v, level) = (n.vector.clone(), n.level);
        let entry = store.entry;
        let Ok(placed) = place(&mut store, &p, entry, (id, &v, level), true, &mut s);
        store.nodes.get_mut(&id).unwrap().lists = placed.neighbors;
        store.write(placed.links);
    }
    let lists = std::mem::take(&mut store.nodes.get_mut(&node).unwrap().lists);
    store.nodes.get_mut(&node).unwrap().lists = lists
        .into_iter()
        .map(|l| l.into_iter().filter(|n| !gone.contains(n)).collect())
        .collect();
    for n in &gone {
        store.nodes.remove(n);
    }
    store.check(p.m);
    let rows: Vec<(i64, &Vec<u8>)> = (0i64..).zip(&data).filter(|(i, _)| i % 3 == 1).collect();
    let recall = store.recall(&p, &rows, &queries);
    assert!(recall > 0.95, "{recall}");
}

#[test]
fn levels_and_limits_are_pgvectors() {
    assert_eq!(max_level(16), 82);
    assert_eq!(max_level(100), 11);
    assert_eq!(level_of(1.0, 16), 0);
    assert_eq!(level_of(0.062, 16), 1);
    assert_eq!(level_of(f64::MIN_POSITIVE, 100), 11);
}
