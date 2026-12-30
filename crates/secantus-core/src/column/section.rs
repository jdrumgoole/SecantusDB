//! Writes an object section: consecutive objects or arrays, one stream for each leaf.

use std::cmp::Reverse;
use std::collections::BinaryHeap;

use super::stream::{grown, Start, Stream, HEADER};
use super::value::{put_together, Node, Span, ARRAY};

/// The object that all objects of the section are laid over: names and first values lie in `bytes`.
#[derive(Clone, Debug)]
pub struct Section {
    nodes: Vec<Node>,
    bytes: Vec<u8>,
    /// One for each leaf, in the order of `nodes`.
    streams: Vec<Stream>,
    /// The entries so far, missing ones included.
    entries: u64,
    /// New fields may still come. Until then the server keeps the objects as they are.
    open: bool,
    /// What the server keeps of them.
    objects: usize,
    /// The bytes of the object that all are laid over, and whether it is not the first one.
    reference: usize,
    merged: bool,
}

impl Section {
    /// A section that begins with this object, which has at least one leaf.
    pub fn new(nodes: &[Node], bytes: &[u8]) -> Section {
        let first = |node: &Node| {
            let mut stream = Stream::of_leaf(node.ty, node.payload.of(bytes));
            stream.push(node.ty, node.payload.of(bytes));
            stream
        };
        Section {
            nodes: nodes.to_vec(),
            bytes: bytes.to_vec(),
            streams: nodes.iter().filter(|n| !n.tree).map(first).collect(),
            entries: 1,
            open: true,
            objects: 2 * HEADER + bytes.len(),
            reference: bytes.len(),
            merged: false,
        }
    }

    /// A command is over.
    pub fn settle(&mut self) {
        self.streams.iter_mut().for_each(Stream::settle_leaf);
    }

    /// The bytes the server keeps.
    pub fn memory(&self) -> usize {
        let reference = if self.merged {
            grown(self.reference, 512)
        } else {
            self.reference + HEADER
        };
        if !self.open {
            return reference + self.streams.iter().map(Stream::leaf_memory).sum::<usize>();
        }
        // The first object is the reference as long as nothing was added to it.
        self.objects + if self.merged { reference } else { 0 }
    }

    /// Adds a missing entry; false when the section cannot hold one.
    pub fn push_missing(&mut self) -> bool {
        if self.nodes[0].holds_empty {
            return false;
        }
        self.entries += 1;
        self.objects += HEADER;
        for stream in &mut self.streams {
            stream.push_missing();
        }
        true
    }

    /// Adds an object; false when it does not fit, and the section must end before it.
    pub fn push(&mut self, nodes: &[Node], bytes: &[u8]) -> bool {
        if self.nodes[0].ty != nodes[0].ty || nodes[0].size == 1 {
            return false;
        }
        let mut overlay = Overlay {
            old: Side {
                nodes: &self.nodes,
                bytes: &self.bytes,
            },
            new: Side { nodes, bytes },
            entries: self.entries + 1,
            may_insert: self.open,
            open: self.open,
            passed: 0,
            path: vec![0],
            leaves: Vec::with_capacity(self.streams.len()),
            inserts: Vec::new(),
            grown: Vec::new(),
        };
        if overlay.lay(0, 0).is_none() {
            return false;
        }
        let Overlay {
            open,
            leaves,
            inserts,
            grown,
            ..
        } = overlay;
        self.open = open && !too_long(self.entries + 1, self.streams.len());
        self.objects += 2 * HEADER + bytes.len();
        if !inserts.is_empty() {
            self.merged = true;
            let added = |insert: &Insert| element_len(&nodes[insert.at..], nodes[insert.at].size);
            self.reference += inserts.iter().map(added).sum::<usize>();
            self.insert_nodes(&inserts, &grown, nodes, bytes);
            self.insert_streams(&leaves, nodes, bytes);
        }
        for (stream, leaf) in self.streams.iter_mut().zip(&leaves) {
            match leaf {
                Leaf::Absent => stream.push_missing(),
                Leaf::Old(at) | Leaf::New(at) => {
                    stream.push(nodes[*at].ty, nodes[*at].payload.of(bytes));
                }
            }
        }
        self.entries += 1;
        true
    }

    fn insert_nodes(&mut self, inserts: &[Insert], grown: &[Grown], nodes: &[Node], bytes: &[u8]) {
        for grown in grown {
            self.nodes[grown.at].size += grown.size;
            self.nodes[grown.at].leaves += grown.leaves;
        }
        let mut merged = Vec::with_capacity(self.nodes.len() + inserts.len());
        let mut taken = 0;
        for insert in inserts {
            merged.extend_from_slice(&self.nodes[taken..insert.before]);
            taken = insert.before;
            for node in &nodes[insert.at..insert.at + nodes[insert.at].size] {
                let mut node = *node;
                node.name = append(&mut self.bytes, node.name.of(bytes));
                node.payload = if node.tree {
                    Span::default()
                } else {
                    append(&mut self.bytes, node.payload.of(bytes))
                };
                merged.push(node);
            }
        }
        merged.extend_from_slice(&self.nodes[taken..]);
        self.nodes = merged;
    }

    fn insert_streams(&mut self, leaves: &[Leaf], nodes: &[Node], bytes: &[u8]) {
        let mut old = std::mem::take(&mut self.streams).into_iter();
        let missing = self.entries;
        self.streams = leaves
            .iter()
            .filter_map(|leaf| match leaf {
                Leaf::New(at) => {
                    let mut stream = Stream::of_leaf(nodes[*at].ty, nodes[*at].payload.of(bytes));
                    stream.push_missing_times(missing);
                    Some(stream)
                }
                _ => old.next(),
            })
            .collect();
    }

    /// Ends the section and appends it to `out`.
    pub fn finish(mut self, out: &mut Vec<u8>) {
        out.push(if self.nodes[0].ty == ARRAY {
            0xf2
        } else {
            0xf1
        });
        let firsts: Vec<_> = self.nodes.iter().filter(|n| !n.tree).collect();
        let first = |leaf: usize| Some((firsts[leaf].ty, firsts[leaf].payload.of(&self.bytes)));
        put_together(&self.nodes, &self.bytes, first, out);

        for stream in &mut self.streams {
            stream.flush();
        }
        // The elements of all streams by the first entry they cover, then by stream.
        let start = |stream: usize, i: usize| -> Option<Start> {
            self.streams[stream].starts.as_ref()?.get(i).copied()
        };
        let mut next: BinaryHeap<_> = (0..self.streams.len())
            .filter_map(|stream| Some(Reverse((start(stream, 0)?.entry, stream, 0))))
            .collect();
        while let Some(Reverse((_, stream, i))) = next.pop() {
            let bytes = &self.streams[stream].out;
            let from = start(stream, i).map_or(bytes.len(), |s| s.at);
            let after = start(stream, i + 1);
            out.extend_from_slice(&bytes[from..after.map_or(bytes.len(), |s| s.at)]);
            if let Some(after) = after {
                next.push(Reverse((after.entry, stream, i + 1)));
            }
        }
        out.push(0);
    }
}

/// The bytes of the first of these nodes with all that it holds, `size` nodes in all.
fn element_len(nodes: &[Node], size: usize) -> usize {
    let one = |node: &Node| {
        // Type, name and its end; then the value, or length and end of an object.
        let value = if node.tree { 5 } else { node.payload.len() };
        2 + node.name.len() + value
    };
    nodes[..size].iter().map(one).sum()
}

fn append(bytes: &mut Vec<u8>, part: &[u8]) -> Span {
    let start = bytes.len();
    bytes.extend_from_slice(part);
    Span::new(start, bytes.len())
}

/// Whether a section of so many entries is too long to take new fields after so many leaves.
fn too_long(entries: u64, leaves: usize) -> bool {
    entries > 2 * leaves as u64 + 1
}

/// What the new object has for a leaf of the grown section.
enum Leaf {
    Absent,
    /// A leaf that the section had; the node of the new object.
    Old(usize),
    /// A leaf that comes with this object.
    New(usize),
}

/// Node `at` of the new object, and what it holds, comes before node `before` of the section.
struct Insert {
    before: usize,
    at: usize,
}

/// Node `at` of the section holds so much more.
struct Grown {
    at: usize,
    size: usize,
    leaves: usize,
}

#[derive(Clone, Copy)]
struct Side<'a> {
    nodes: &'a [Node],
    bytes: &'a [u8],
}

impl<'a> Side<'a> {
    fn name(&self, at: usize) -> &'a [u8] {
        self.nodes[at].name.of(self.bytes)
    }
}

/// Lays a new object over the section's.
struct Overlay<'a> {
    old: Side<'a>,
    new: Side<'a>,
    entries: u64,
    /// The section was open before this object. What closes it counts from the next object on.
    may_insert: bool,
    open: bool,
    /// The leaves of the section passed so far.
    passed: usize,
    /// The objects of the section around the present place.
    path: Vec<usize>,
    leaves: Vec<Leaf>,
    inserts: Vec<Insert>,
    grown: Vec<Grown>,
}

impl Overlay<'_> {
    /// Lays the fields of object `new` over those of `old`. `None`: they do not fit.
    fn lay(&mut self, old: usize, new: usize) -> Option<()> {
        let old_end = old + self.old.nodes[old].size;
        let new_end = new + self.new.nodes[new].size;
        let mut old_names = Names::new(self.old, old + 1, old_end);
        let mut new_names = Names::new(self.new, new + 1, new_end);
        let (mut i, mut j) = (old + 1, new + 1);
        while i < old_end {
            let field = self.old.nodes[i];
            match new_names.find(self.old.name(i), j) {
                None if field.holds_empty => return None,
                None => {
                    self.leaves.extend((0..field.leaves).map(|_| Leaf::Absent));
                    self.passed += field.leaves;
                }
                Some(found) => {
                    while j < found {
                        self.insert(i, j, &mut old_names)?;
                        j += self.new.nodes[j].size;
                    }
                    self.lay_field(i, j)?;
                    j += self.new.nodes[j].size;
                }
            }
            i += field.size;
        }
        while j < new_end {
            self.insert(old_end, j, &mut old_names)?;
            j += self.new.nodes[j].size;
        }
        Some(())
    }

    fn lay_field(&mut self, i: usize, j: usize) -> Option<()> {
        let (old, new) = (self.old.nodes[i], self.new.nodes[j]);
        if !old.tree && !new.tree {
            self.leaves.push(Leaf::Old(j));
            self.passed += 1;
            return Some(());
        }
        if !old.tree || !new.tree || old.ty != new.ty || old.is_empty_tree() != new.is_empty_tree()
        {
            return None;
        }
        if old.is_empty_tree() {
            if !self.inserts.is_empty() {
                self.close_when_too_long();
            }
            return Some(());
        }
        let nothing_inserted = self.inserts.is_empty();
        self.path.push(i);
        self.lay(i, j)?;
        self.path.pop();
        if nothing_inserted && !self.inserts.is_empty() {
            self.close_when_too_long();
        }
        Some(())
    }

    fn close_when_too_long(&mut self) {
        self.open &= !too_long(self.entries, self.passed);
    }

    /// Inserts field `j` of the new object before node `before` of the section.
    fn insert(&mut self, before: usize, j: usize, old_names: &mut Names) -> Option<()> {
        let field = self.new.nodes[j];
        if !self.may_insert || field.holds_empty || old_names.find(self.new.name(j), 0).is_some() {
            return None;
        }
        self.inserts.push(Insert { before, at: j });
        for &at in &self.path {
            self.grown.push(Grown {
                at,
                size: field.size,
                leaves: field.leaves,
            });
        }
        let nodes = &self.new.nodes[j..j + field.size];
        let leaves = nodes.iter().enumerate().filter(|(_, node)| !node.tree);
        self.leaves.extend(leaves.map(|(at, _)| Leaf::New(j + at)));
        Some(())
    }
}

/// Finds the fields of one object by name.
struct Names<'a> {
    side: Side<'a>,
    first: usize,
    end: usize,
    /// All fields by name, then place. Made once a search takes long.
    sorted: Option<Vec<usize>>,
}

impl<'a> Names<'a> {
    /// So many fields are looked at one after another.
    const FEW: usize = 16;

    fn new(side: Side<'a>, first: usize, end: usize) -> Names<'a> {
        Names {
            side,
            first,
            end,
            sorted: None,
        }
    }

    fn fields(&self, from: usize) -> impl Iterator<Item = usize> + 'a {
        let (nodes, end) = (self.side.nodes, self.end);
        std::iter::successors(Some(from), move |&at| {
            (at < end).then(|| at + nodes[at].size)
        })
        .take_while(move |&at| at < end)
    }

    /// The first field of this name from place `from` on.
    fn find(&mut self, name: &[u8], from: usize) -> Option<usize> {
        let from = from.max(self.first);
        let side = self.side;
        if self.sorted.is_none() {
            let mut fields = self.fields(from);
            for at in fields.by_ref().take(Names::FEW) {
                if side.name(at) == name {
                    return Some(at);
                }
            }
            fields.next()?;
        }
        let first = self.first;
        let all = self.fields(first);
        let sorted = self.sorted.get_or_insert_with(|| {
            let mut sorted: Vec<usize> = all.collect();
            sorted.sort_unstable_by_key(|&at| (side.name(at), at));
            sorted
        });
        let place = sorted.partition_point(|&at| (side.name(at), at) < (name, from));
        let at = *sorted.get(place)?;
        (side.name(at) == name).then_some(at)
    }
}
