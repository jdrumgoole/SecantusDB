//! mongod's Boolean expression simplifier over a parsed query
//! (`internalQueryEnableBooleanExpressionsSimplifier`, on by default in
//! 8.2; `src/mongo/db/query/boolean_simplification/` and
//! `expression_simplifier.cpp`).
//!
//! mongod reads the optimised match expression as a tree of `$and` / `$or`
//! / `$nor` over leaf predicates, gives each distinct leaf a bit, and
//! rewrites the tree through its disjunctive normal form: a `Maxterm` is a
//! set of `Minterm`s, each a pair of bitsets (which predicates the term
//! names, and the value each must have), and `Quine-McCluskey` merges the
//! terms that differ in one bit. What it prints is the result, when the
//! result is smaller than the tree it started from.
//!
//! The steps, as mongod r8.2.11's source has them (`query/compiler/rewrites/
//! boolean_simplification/` and `matcher/expression_{simplifier,
//! bitset_tree_converter,restorer}.cpp`), checked against a live 8.2.11 by
//! `tools/probes/boolean_simplifier.py` (RM-774, RM-778):
//!
//! * `Reader` is the converter: a leaf is a bit (its `$not` the same bit,
//!   negated), and two leaves are one bit when mongod compares them equal;
//!   the first one met names the bit in the result. A node's own leaves
//!   share one bitset, so an `$or` naming a bit both ways is always true
//!   and an `$and` always false; the walk STOPS there, so the size of the
//!   tree counts only what it had reached;
//! * `dnf` expands the whole tree, pushing negations down, and simplifies
//!   nothing on the way. Absorption then runs once, over the result;
//! * Quine-McCluskey runs once, and only when a term holds a negation. It
//!   keeps which input terms each prime implicant covers, and Petrick's
//!   method picks the cheapest cover. When the essential implicants cover
//!   every term, Petrick's method returns only that one cover, and mongod
//!   then keeps EVERY implicant, redundant ones included;
//! * with `internalQueryDoNotOpenContainedOrsInSimplifier` (true), a tree
//!   whose root is an `$and` has the predicates every term shares taken out;
//! * the result replaces the tree only when it is SMALLER. A result's size
//!   is its bitset tree's, where a lone predicate is an `$and` of one leaf
//!   (size 2); the original's counts nodes and leaves, and no `$not`.
//!
//! The result is not optimised again (an `$or` of equalities is not folded
//! into an `$in`), only sorted as every `parsedQuery` is.

use bson::{doc, Bson, Document};
use std::collections::{BTreeMap, HashSet};

/// `internalQueryMaximumNumberOfUniquePredicatesToSimplify`: reaching it
/// aborts, so 63 predicates are the most that are simplified.
const MAX_PREDICATES: usize = 64;
/// `internalQueryMaximumNumberOfMintermsInSimplifier`.
const MAX_MINTERMS: usize = 1000;
/// `internalQueryMaxNumPrimeImplicants`.
const MAX_PRIME_IMPLICANTS: usize = 10_000;
/// `Maxterm::numberOfBits()`: a bitset's size is its storage's, whole
/// 64-bit blocks, however few predicates there are.
const NUMBER_OF_BITS: usize = 64;

/// A `BitsetTerm`: the bits a term names, and the value each must have.
/// The field order is mongod's `operator<`: the mask first.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct Term {
    mask: u64,
    vals: u64,
}

impl Term {
    fn set(&mut self, bit: usize, value: bool) {
        self.mask |= 1 << bit;
        self.vals = (self.vals & !(1 << bit)) | (u64::from(value) << bit);
    }

    fn flipped(self) -> Term {
        Term {
            mask: self.mask,
            vals: !self.vals & self.mask,
        }
    }

    /// Every bit `self` names, `other` names the same way (equal included).
    fn absorbs(self, other: Term) -> bool {
        self.mask & !other.mask == 0 && other.vals & self.mask == self.vals
    }

    /// The term's literals, one term each.
    fn literals(self) -> impl Iterator<Item = (usize, bool)> {
        (0..MAX_PREDICATES)
            .filter(move |i| self.mask >> i & 1 == 1)
            .map(move |i| (i, self.vals >> i & 1 == 1))
    }
}

/// A `BitsetTreeNode`.
#[derive(Debug, Default)]
struct Node {
    is_or: bool,
    negated: bool,
    leaves: Term,
    children: Vec<Node>,
}

impl Node {
    fn new(is_or: bool, negated: bool) -> Node {
        Node {
            is_or,
            negated,
            ..Node::default()
        }
    }

    /// `calculateSize`.
    fn size(&self) -> usize {
        1 + self.leaves.mask.count_ones() as usize
            + self.children.iter().map(Node::size).sum::<usize>()
    }
}

/// What a node's children settled (`BitConflict`).
#[derive(Clone, Copy, PartialEq)]
enum Conflict {
    AlwaysTrue,
    AlwaysFalse,
}

/// Whether `value` holds a match type the simplifier does not read: the
/// `$_internalSchema*` predicates `$jsonSchema` parses into, and the
/// bucket and hashed-key ones. One of them, where the walk meets it, leaves
/// the whole tree as it was (measured 8.2.11, 2026-11-24).
fn unsupported(value: &Bson) -> bool {
    match value {
        Bson::Document(d) => d.iter().any(|(k, v)| {
            k.starts_with("$_internalSchema")
                || k.starts_with("$_internalBucket")
                || k == "$_internalEqHashedKey"
                || unsupported(v)
        }),
        Bson::Array(items) => items.iter().any(unsupported),
        _ => false,
    }
}

/// Whether `d` is a leaf this server does not read as a bit.
fn opaque(d: &Document) -> bool {
    d.values().any(|v| {
        v.as_document().is_some_and(|p| {
            p.keys()
                .any(|op| matches!(op.as_str(), "$near" | "$nearSphere" | "$geoNear"))
        })
    }) || unsupported(&Bson::Document(d.clone()))
}

/// The converter's walk (`BitsetVisitor` and its `Context`).
#[derive(Default)]
struct Reader {
    leaves: Vec<Document>,
    /// Each leaf's place in `leaves`, by its [`clause_key`](super::parsed::clause_key).
    bits: std::collections::HashMap<Vec<u8>, usize>,
    size: usize,
    conflict: Option<Conflict>,
    aborted: bool,
}

impl Reader {
    /// Reads `d` into `parent`, or over it when it is the root (which a
    /// node below a `$not` never is).
    fn visit(&mut self, d: &Document, parent: &mut Node, negated: bool, root: bool) {
        if d.is_empty() {
            return self.node(&[], Node::new(false, negated), parent, root);
        }
        if let (1, Some((key, value))) = (d.len(), d.iter().next()) {
            match (key.as_str(), value) {
                // A `$nor` of one child is its `$not`, which has no size.
                ("$nor", Bson::Array(items)) if items.len() == 1 => {
                    let Some(child) = items[0].as_document() else {
                        self.aborted = true;
                        return;
                    };
                    return self.visit(child, parent, !negated, false);
                }
                ("$and", Bson::Array(items)) => {
                    return self.node(items, Node::new(false, negated), parent, root)
                }
                ("$or", Bson::Array(items)) => {
                    return self.node(items, Node::new(true, negated), parent, root)
                }
                ("$nor", Bson::Array(items)) => {
                    return self.node(items, Node::new(true, !negated), parent, root)
                }
                ("$alwaysTrue" | "$alwaysFalse", _) => {
                    self.size += 1;
                    self.conflict = Some(if (key == "$alwaysTrue") != negated {
                        Conflict::AlwaysTrue
                    } else {
                        Conflict::AlwaysFalse
                    });
                    return;
                }
                (path, Bson::Document(pred)) if !path.starts_with('$') => {
                    if let (1, Some(Bson::Document(inner))) = (pred.len(), pred.get("$not")) {
                        let mut positive = Document::new();
                        positive.insert(path, inner.clone());
                        return self.leaf(positive, parent, !negated);
                    }
                }
                _ => {}
            }
        }
        self.leaf(d.clone(), parent, negated);
    }

    fn node(&mut self, items: &[Bson], mut node: Node, parent: &mut Node, root: bool) {
        self.size += 1;
        // The value of a child that decides the node; the other leaves it.
        let decisive = if node.is_or {
            Conflict::AlwaysTrue
        } else {
            Conflict::AlwaysFalse
        };
        for item in items {
            let Some(child) = item.as_document() else {
                self.aborted = true;
                return;
            };
            self.visit(child, &mut node, false, false);
            if self.conflict == Some(decisive) {
                self.conflict = Some(if node.is_or != node.negated {
                    Conflict::AlwaysTrue
                } else {
                    Conflict::AlwaysFalse
                });
                return;
            }
            self.conflict = None;
            if self.aborted {
                return;
            }
        }
        if root {
            *parent = node;
        } else {
            parent.children.push(node);
        }
    }

    fn leaf(&mut self, leaf: Document, parent: &mut Node, negated: bool) {
        self.size += 1;
        if opaque(&leaf) {
            self.aborted = true;
            return;
        }
        let next = self.leaves.len();
        let bit = *self
            .bits
            .entry(super::parsed::clause_key(&leaf))
            .or_insert(next);
        if bit == next {
            self.leaves.push(leaf);
        }
        if self.leaves.len() >= MAX_PREDICATES {
            self.aborted = true;
            return;
        }
        if parent.leaves.mask >> bit & 1 == 1 && (parent.leaves.vals >> bit & 1 == 1) == negated {
            self.conflict = Some(if parent.is_or {
                Conflict::AlwaysTrue
            } else {
                Conflict::AlwaysFalse
            });
        } else {
            parent.leaves.set(bit, !negated);
        }
    }
}

/// `convertToDNF`: the tree's terms, in the order the expansion makes them.
fn dnf(node: &Node, negated: bool) -> Option<Vec<Term>> {
    let negated = node.negated != negated;
    let leaves = if negated {
        node.leaves.flipped()
    } else {
        node.leaves
    };
    if node.is_or != negated {
        let mut all: Vec<Term> = leaves
            .literals()
            .map(|(bit, value)| {
                let mut t = Term::default();
                t.set(bit, value);
                t
            })
            .collect();
        for child in &node.children {
            let theirs = dnf(child, negated)?;
            if all.len() + theirs.len() > MAX_MINTERMS {
                return None;
            }
            all.extend(theirs);
        }
        return Some(all);
    }
    let mut all = vec![leaves];
    for child in &node.children {
        let theirs = dnf(child, negated)?;
        if all.len() * theirs.len() > MAX_MINTERMS {
            return None;
        }
        let mut next = Vec::with_capacity(all.len() * theirs.len());
        for x in &all {
            for y in &theirs {
                if (x.vals ^ y.vals) & x.mask & y.mask == 0 {
                    next.push(Term {
                        mask: x.mask | y.mask,
                        vals: x.vals | y.vals,
                    });
                }
            }
        }
        all = next;
    }
    Some(all)
}

/// `removeRedundancies`: the terms no other absorbs, one of each, in order.
fn remove_redundancies(terms: &[Term]) -> Vec<Term> {
    let mut order: Vec<usize> = (0..terms.len()).collect();
    order.sort_by_key(|&i| terms[i].mask.count_ones());
    let mut kept: Vec<usize> = Vec::new();
    for i in order {
        if !kept.iter().any(|&k| terms[k].absorbs(terms[i])) {
            kept.push(i);
        }
    }
    kept.sort_unstable();
    kept.into_iter().map(|i| terms[i]).collect()
}

/// A set of term or implicant numbers (`DynamicBitset`), of a fixed size.
#[derive(Clone, Debug, PartialEq)]
struct Bits(Vec<u64>);

impl Bits {
    fn new(size: usize) -> Bits {
        Bits(vec![0; size.div_ceil(64)])
    }

    fn one(size: usize, bit: usize) -> Bits {
        let mut b = Bits::new(size);
        b.0[bit / 64] |= 1 << (bit % 64);
        b
    }

    fn union(&self, other: &Bits) -> Bits {
        Bits(self.0.iter().zip(&other.0).map(|(a, b)| a | b).collect())
    }

    fn intersects(&self, other: &Bits) -> bool {
        self.0.iter().zip(&other.0).any(|(a, b)| a & b != 0)
    }

    fn is_subset(&self, other: &Bits) -> bool {
        self.0.iter().zip(&other.0).all(|(a, b)| a & !b == 0)
    }

    fn count(&self) -> u32 {
        self.0.iter().map(|b| b.count_ones()).sum()
    }

    fn members(&self) -> Vec<usize> {
        (0..self.0.len() * 64)
            .filter(|i| self.0[i / 64] >> (i % 64) & 1 == 1)
            .collect()
    }
}

/// A row of `QmcTable`: the terms with one number of true predicates, each
/// with the input terms it covers and whether it was combined.
type Row = BTreeMap<Term, (Bits, bool)>;

fn qmc_insert(table: &mut Vec<Row>, term: Term, covered: Bits) {
    let count = term.vals.count_ones() as usize;
    if table.len() <= count {
        table.resize_with(count + 1, Row::new);
    }
    // The first cover found for a term stays (`emplace`).
    table[count].entry(term).or_insert((covered, false));
}

/// `combine`: the terms with one mask that differ in one bit, without it.
fn combine(table: &mut [Row]) -> Vec<Row> {
    let mut result = Vec::new();
    for i in 1..table.len() {
        let (low, high) = table.split_at_mut(i);
        for (l, (l_covered, l_combined)) in &mut low[i - 1] {
            for (r, (r_covered, r_combined)) in &mut high[0] {
                let diff = l.vals ^ r.vals;
                if l.mask != r.mask || diff.count_ones() != 1 {
                    continue;
                }
                *l_combined = true;
                *r_combined = true;
                let term = Term {
                    mask: l.mask & !diff,
                    vals: l.vals & r.vals,
                };
                qmc_insert(&mut result, term, l_covered.union(r_covered));
            }
        }
    }
    result
}

/// `findPrimeImplicants`: each with the input terms it covers.
fn prime_implicants(terms: &[Term]) -> (Vec<Term>, Vec<Bits>) {
    let mut table = Vec::new();
    for (i, term) in terms.iter().enumerate() {
        qmc_insert(&mut table, *term, Bits::one(terms.len(), i));
    }
    let mut seen = HashSet::new();
    let (mut primes, mut covers) = (Vec::new(), Vec::new());
    while !table.is_empty() {
        let next = combine(&mut table);
        for (term, (covered, combined)) in table.into_iter().flatten() {
            if !combined && seen.insert(term) {
                primes.push(term);
                covers.push(covered);
            }
        }
        table = next;
    }
    (primes, covers)
}

/// `ImplicantSum::insert`: adds `new` unless a member absorbs it, and
/// drops the members it absorbs. The order decides ties between covers, so
/// the removal swaps with the last member as mongod's does.
fn sum_insert(sum: &mut Vec<Bits>, new: Bits) {
    let mut pos = 0;
    while pos < sum.len() {
        if sum[pos].count() <= new.count() && sum[pos].is_subset(&new) {
            return;
        }
        if new.is_subset(&sum[pos]) {
            sum.swap_remove(pos);
        } else {
            pos += 1;
        }
    }
    sum.push(new);
}

/// `petricksMethod`: the covers to choose from; only the essential
/// implicants when they cover every term, none when there are too many.
fn petrick(covers: &[Bits]) -> Vec<Vec<usize>> {
    let n = covers.len();
    let mut table: Vec<Vec<Bits>> = Vec::new();
    for (implicant, covered) in covers.iter().enumerate() {
        for term in covered.members() {
            if table.len() <= term {
                table.resize_with(term + 1, Vec::new);
            }
            table[term].push(Bits::one(n, implicant));
        }
    }
    let mut essential = Bits::new(n);
    for sum in &table {
        if let [only] = sum.as_slice() {
            essential = essential.union(only);
        }
    }
    table.retain(|sum| !sum.iter().any(|i| i.intersects(&essential)));
    let mut made = 0;
    while table.len() > 1 {
        let (Some(last), Some(before)) = (table.pop(), table.pop()) else {
            break;
        };
        made += last.len() * before.len();
        if made > MAX_PRIME_IMPLICANTS {
            return Vec::new();
        }
        let mut product = Vec::new();
        for l in &last {
            for r in &before {
                sum_insert(&mut product, l.union(r));
            }
        }
        table.push(product);
    }
    match table.pop() {
        None => vec![essential.members()],
        Some(sum) => sum.iter().map(|i| i.union(&essential).members()).collect(),
    }
}

/// `quineMcCluskey`.
fn quine_mccluskey(terms: &[Term]) -> Vec<Term> {
    let (primes, covers) = prime_implicants(terms);
    let choices = petrick(&covers);
    // One cover is no choice, and mongod keeps every implicant.
    if choices.len() < 2 {
        return primes;
    }
    let cost = |cover: &Vec<usize>| {
        cover
            .iter()
            .map(|&i| NUMBER_OF_BITS + primes[i].mask.count_ones() as usize)
            .sum::<usize>()
    };
    match choices.iter().min_by_key(|c| cost(c)) {
        Some(best) => best.iter().map(|&i| primes[i]).collect(),
        None => primes,
    }
}

/// `convertToBitsetTree`.
fn tree(terms: &[Term]) -> Node {
    if let [only] = terms {
        return Node {
            leaves: *only,
            ..Node::default()
        };
    }
    let mut node = Node::new(true, false);
    for term in terms {
        if term.mask.count_ones() == 1 {
            node.leaves.mask |= term.mask;
            node.leaves.vals = (node.leaves.vals & !term.mask) | term.vals;
        } else {
            node.children.push(tree(&[*term]));
        }
    }
    node
}

/// `handleRootedAndCase`: the predicates every term shares, ANDed outside
/// what is left of the terms.
fn rooted_and(mut terms: Vec<Term>) -> Node {
    let Some(first) = terms.first().copied() else {
        return tree(&terms);
    };
    let mask = terms
        .iter()
        .fold(first.mask, |m, t| m & t.mask & !(t.vals ^ first.vals));
    if mask == 0 {
        return tree(&terms);
    }
    let mut top = tree(&[Term {
        mask,
        vals: first.vals & mask,
    }]);
    for t in &mut terms {
        t.mask &= !mask;
        t.vals &= !mask;
    }
    if terms.iter().all(|t| t.mask != 0) {
        top.children.push(tree(&terms));
    }
    top
}

/// `simplifyBitsetTree`.
fn simplify_tree(root: Node) -> Option<Node> {
    if root.children.is_empty() {
        // One term: only its negation is pushed down (`applyDeMorgan`).
        return Some(if root.negated {
            Node {
                is_or: !root.is_or,
                leaves: root.leaves.flipped(),
                ..Node::default()
            }
        } else {
            root
        });
    }
    let mut terms = remove_redundancies(&dnf(&root, false)?);
    if terms.iter().any(|t| t.mask != t.vals) {
        terms = quine_mccluskey(&terms);
    }
    Some(if root.is_or {
        tree(&terms)
    } else {
        rooted_and(terms)
    })
}

/// `restoreOneLeaf`.
fn write_leaf(positive: &Document, value: bool) -> Document {
    if value {
        return positive.clone();
    }
    match positive.iter().next() {
        Some((path, inner)) if positive.len() == 1 && !path.starts_with('$') => {
            let mut out = Document::new();
            out.insert(path.clone(), doc! { "$not": inner.clone() });
            out
        }
        _ => doc! { "$nor": [Bson::Document(positive.clone())] },
    }
}

/// `restore`: a node of one child is that child.
fn write(n: &Node, leaves: &[Document]) -> Document {
    let mut children: Vec<Document> = n
        .leaves
        .literals()
        .map(|(bit, value)| write_leaf(&leaves[bit], value))
        .chain(n.children.iter().map(|c| write(c, leaves)))
        .collect();
    match (children.len(), n.is_or) {
        (1, _) => children.remove(0),
        (0, true) => doc! { "$alwaysFalse": 1 },
        (0, false) => Document::new(),
        (_, true) => doc! { "$or": children },
        (_, false) => doc! { "$and": children },
    }
}

/// `parsed` (a `parsedQuery`'s tree) simplified as mongod simplifies it,
/// or `None` where mongod leaves the tree as it is.
pub(crate) fn simplify(parsed: &Document) -> Option<Document> {
    if !matches!(
        parsed.keys().next().map(String::as_str),
        Some("$and" | "$or" | "$nor")
    ) {
        return None;
    }
    let mut reader = Reader::default();
    let mut root = Node::default();
    reader.visit(parsed, &mut root, false, true);
    if reader.aborted {
        return None;
    }
    match reader.conflict {
        Some(Conflict::AlwaysTrue) => root = Node::default(),
        Some(Conflict::AlwaysFalse) => root = Node::new(true, false),
        None => {}
    }
    let result = simplify_tree(root)?;
    if reader.size <= result.size() {
        return None;
    }
    let written = write(&result, &reader.leaves);
    // A query has one `$text`, so a form that repeats it is not taken
    // (measured 8.2.11, 2026-12-29).
    (searches(&written) < 2).then_some(written)
}

/// How many `$text`s `filter` holds.
fn searches(filter: &Document) -> usize {
    filter
        .iter()
        .map(|(key, value)| match value {
            _ if key == "$text" => 1,
            Bson::Array(entries) if matches!(key.as_str(), "$and" | "$or" | "$nor") => entries
                .iter()
                .filter_map(Bson::as_document)
                .map(searches)
                .sum(),
            _ => 0,
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absorption() {
        let d = doc! { "$or": [
            { "$and": [{ "a": { "$eq": 1 } }, { "b": { "$eq": 1 } }] },
            { "a": { "$eq": 1 } },
        ] };
        assert_eq!(simplify(&d), Some(doc! { "a": { "$eq": 1 } }));
    }

    #[test]
    fn contradiction() {
        let d = doc! { "$and": [{ "a": { "$eq": 1 } }, { "a": { "$not": { "$eq": 1 } } }] };
        assert_eq!(simplify(&d), Some(doc! { "$alwaysFalse": 1 }));
    }

    #[test]
    fn no_gain_is_unchanged() {
        let d = doc! { "$or": [
            { "$and": [{ "a": { "$eq": 1 } }, { "b": { "$eq": 1 } }] },
            { "c": { "$eq": 1 } },
        ] };
        assert_eq!(simplify(&d), None);
    }

    #[test]
    fn a_not_of_an_and_is_left_alone() {
        // `$not` of one node is no node of its own, so the `$or` of negated
        // leaves it simplifies to is no smaller (measured 8.2.11).
        let d = doc! { "$nor": [{ "$and": [{ "a": { "$eq": 1 } }, { "b": { "$eq": 1 } }] }] };
        assert_eq!(simplify(&d), None);
    }

    #[test]
    fn a_text_is_not_repeated() {
        // Measured 8.2.11, 2026-12-29: with `k` for the `$text` it is
        // distributed over the `$or`.
        let of = |last: Document| {
            doc! { "$or": [
                { "$and": [
                    { "$or": [{ "m": { "$eq": 1 } }, { "n": { "$not": { "$eq": 1 } } }] },
                    last,
                ] },
                { "$and": [{ "n": { "$exists": true } }, { "n": { "$exists": true } }] },
                { "m": { "$eq": 2 } },
            ] }
        };
        assert!(simplify(&of(doc! { "k": { "$eq": 5 } })).is_some());
        assert_eq!(simplify(&of(doc! { "$text": { "$search": "x" } })), None);
    }

    /// Terms over `a`, `b`, `c` as bits 0, 1 and 2: `(mask, vals)`.
    fn terms(of: &[(u64, u64)]) -> Vec<Term> {
        of.iter().map(|&(mask, vals)| Term { mask, vals }).collect()
    }

    #[test]
    fn essential_implicants_that_cover_everything_prune_nothing() {
        // a&b | !a&c | b&c: no merge, each essential, so all three stay.
        let input = terms(&[(0b011, 0b011), (0b101, 0b100), (0b110, 0b110)]);
        assert_eq!(quine_mccluskey(&input).len(), 3);
    }

    #[test]
    fn petrick_picks_a_smallest_cover() {
        // The cyclic core: six minterms, six primes, three are enough.
        let input = terms(&[(7, 0), (7, 1), (7, 2), (7, 5), (7, 6), (7, 7)]);
        assert_eq!(prime_implicants(&input).0.len(), 6);
        assert_eq!(quine_mccluskey(&input).len(), 3);
    }

    #[test]
    fn sixty_four_predicates_are_too_many() {
        let query = |n: usize| {
            let mut all: Vec<Document> = (0..n).map(|i| doc! { format!("f{i}"): 1 }).collect();
            all.push(doc! { "$or": [{ "f0": 1 }, { "f1": 1 }] });
            doc! { "$and": all }
        };
        assert!(simplify(&query(63)).is_some());
        assert_eq!(simplify(&query(64)), None);
    }
}
