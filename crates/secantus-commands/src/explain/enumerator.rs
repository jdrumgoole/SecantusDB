//! A port of mongod 8.2's `PlanEnumerator` (`src/mongo/db/query/plan_enumerator/
//! plan_enumerator.cpp`, `enumerator_memo.cpp`, r8.2.11): the memo of choices
//! each node of a query's match tree can take, and the odometer that walks
//! them. Read from the source on 2026-12-09 (RM-852,
//! `tasks/plan-plan-enumerator-port.md`) and checked against the memo mongod
//! itself logs at `query` verbosity 5 ("Enumerator: memo just before
//! moving"), which is the oracle of the tests below.
//!
//! What it models, as mongod does: every `AND` (and every predicate, which
//! is a one-child `AND` that outside predicates may join) holds a list of
//! `choices`, in the order `enumerateOneIndex` and `enumerateAndIntersect`
//! append them; an `$or` holds one such node per branch, advanced by
//! `LockstepOrAssignment` (`internalQueryEnumerationPreferLockstepOr
//! Enumeration` is on) and capped at `internalQueryEnumerationMaxOr
//! Solutions` (10); an `$elemMatch` object holds its children one at a
//! time. A choice that the access planner cannot build (an `AND_SORTED`
//! over scans whose keys are not in `RecordId` order, with hash intersection
//! off) still takes its slot in the odometer and its plan is dropped
//! afterwards, which is why mongod lists fewer plans than the product.
//!
//! The pruning of `memo_prune.cpp` is not ported: its knob,
//! `internalQueryPlannerEnableIndexPruning`, defaults to false in 8.2.11.
//! `$text` and `$near` (mandatory predicates) are not modelled; a caller
//! that has one keeps the planner's own choice.

use std::collections::{BTreeMap, BTreeSet};

/// A position in the relevant-index list (`IndexID`): catalog order.
pub(crate) type IndexId = usize;
/// A position in the predicate list the memo was built over.
pub(crate) type PredId = usize;

/// `internalQueryEnumerationMaxOrSolutions`.
pub(crate) const OR_LIMIT: usize = 10;
/// `internalQueryEnumerationMaxIntersectPerAnd`.
pub(crate) const INTERSECT_LIMIT: usize = 3;
/// `kMaxSelfIntersections` in `enumerateAndIntersect`.
const MAX_SELF_INTERSECTIONS: usize = 10;

/// What the enumerator knows of an index (`IndexEntry`).
#[derive(Clone, Debug)]
pub(crate) struct EIndex {
    /// The key pattern's field names, in order.
    pub key: Vec<String>,
    /// An entry of a wildcard index: `$**` indexes may not take part in an
    /// `AND_SORTED` or `AND_HASH` (`buildIndexedAnd`).
    pub wildcard: bool,
    pub multikey: bool,
    /// Per key field, the components of its path that make the index
    /// multikey; empty when the index has no path-level information.
    pub multikey_paths: Vec<BTreeSet<usize>>,
}

/// The `$elemMatch` a predicate sits in (`RelevantTag::elemMatchExpr`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ElemCtx {
    pub id: usize,
    /// The number of components of the `$elemMatch`'s own path.
    pub root_len: usize,
}

/// A predicate and the indexes that can serve it (`RelevantTag`).
#[derive(Clone, Debug)]
pub(crate) struct EPred {
    /// The full path.
    pub path: String,
    /// Indexes whose first field is this predicate's path.
    pub first: Vec<IndexId>,
    /// Indexes that hold it past their first field.
    pub not_first: Vec<IndexId>,
    pub elem_match: Option<ElemCtx>,
    /// The first component of the path inside the `$elemMatch`, or of the
    /// full path outside one.
    pub path_prefix: String,
    /// The predicate bounds its field to one value (`$eq`): a scan whose
    /// every field is so bounded returns its documents in `RecordId` order,
    /// which `AND_SORTED` needs.
    pub point: bool,
}

/// `getPathPrefix`: the path up to its first dot.
pub(crate) fn path_prefix(path: &str) -> String {
    path.split('.').next().unwrap_or(path).to_string()
}

/// One index's share of a choice (`OneIndexAssignment`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OneIndex {
    pub index: IndexId,
    pub preds: Vec<PredId>,
    pub positions: Vec<usize>,
    pub can_combine: bool,
    /// Outside predicates pushed down through an `$or` to this index.
    pub or_pushdowns: Vec<PredId>,
}

impl OneIndex {
    fn new(index: IndexId) -> Self {
        OneIndex {
            index,
            preds: Vec::new(),
            positions: Vec::new(),
            can_combine: true,
            or_pushdowns: Vec::new(),
        }
    }
}

/// `AndEnumerableState`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Choice {
    pub assignments: Vec<OneIndex>,
    /// Memo ids of the subnodes (`$or`s, `$elemMatch`es) this choice reads.
    pub subnodes: Vec<usize>,
}

impl Choice {
    fn singleton(one: OneIndex) -> Self {
        Choice {
            assignments: vec![one],
            subnodes: Vec::new(),
        }
    }
}

type IndexToPreds = BTreeMap<IndexId, Vec<PredId>>;

/// The inputs `enumerateOneIndex` / `enumerateAndIntersect` work from for
/// one `AND` (or leaf) node.
pub(crate) struct AndInput<'a> {
    pub preds: &'a [EPred],
    pub indexes: &'a [EIndex],
    /// The node's own indexable predicates, in tree order (`getIndexedPreds`).
    pub indexed: &'a [PredId],
    /// Predicates beside an enclosing indexed `$or`, which may be pushed
    /// into it, in the order of `outsidePreds`.
    pub outside: &'a [PredId],
    /// Memo ids of the node's `$or` / `$elemMatch` subnodes.
    pub subnodes: &'a [usize],
    /// `PlanEnumeratorParams::intersect`.
    pub intersect: bool,
}

/// The choices of an `AND`: `prepMemo`'s `enumerateOneIndex`, then
/// `enumerateAndIntersect`. Empty when the node cannot be indexed.
pub(crate) fn and_choices(input: &AndInput) -> Vec<Choice> {
    let mut first: IndexToPreds = BTreeMap::new();
    let mut not_first: IndexToPreds = BTreeMap::new();
    for &p in input.indexed {
        for &i in &input.preds[p].first {
            first.entry(i).or_default().push(p);
        }
        for &i in &input.preds[p].not_first {
            not_first.entry(i).or_default().push(p);
        }
    }
    // "If none of our children can use indices, bail out."
    if first.is_empty() && not_first.is_empty() && input.subnodes.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    enumerate_one_index(input, first.clone(), not_first.clone(), &mut out);
    if input.intersect {
        enumerate_and_intersect(input, &first, &not_first, &mut out);
    }
    out
}

fn enumerate_one_index(
    input: &AndInput,
    mut first: IndexToPreds,
    mut not_first: IndexToPreds,
    out: &mut Vec<Choice>,
) {
    // The state of using each subnode.
    for &s in input.subnodes {
        out.push(Choice {
            assignments: Vec::new(),
            subnodes: vec![s],
        });
    }
    // Outside predicates join an index's lists only where the node already
    // has a predicate for that index.
    for &p in input.outside {
        let tag = &input.preds[p];
        for &i in &tag.first {
            if first.contains_key(&i) || not_first.contains_key(&i) {
                first.entry(i).or_default().push(p);
            }
        }
        for &i in &tag.not_first {
            if first.contains_key(&i) || not_first.contains_key(&i) {
                not_first.entry(i).or_default().push(p);
            }
        }
    }
    for (&index_id, firsts) in &first {
        let this = &input.indexes[index_id];
        if this.multikey && !this.multikey_paths.is_empty() {
            for assignment in possible_first_assignments(input, this, firsts) {
                let mut one = OneIndex::new(index_id);
                for &p in &assignment {
                    assign_predicate(input, p, 0, &mut one);
                }
                if let Some(rest) = not_first.get(&index_id) {
                    assign_multikey_safe(input, rest, &mut one);
                }
                if !one.preds.is_empty() {
                    out.push(Choice::singleton(one));
                }
            }
        } else if this.multikey {
            for &p in firsts {
                let mut one = OneIndex::new(index_id);
                assign_predicate(input, p, 0, &mut one);
                if let Some(could) = not_first.get(&index_id) {
                    let mut assigned = one.preds.clone();
                    assigned.extend(one.or_pushdowns.iter().copied());
                    for q in multikey_compoundable(input, &assigned, could) {
                        assign_predicate(input, q, position(this, &input.preds[q]), &mut one);
                    }
                }
                if !one.preds.is_empty() {
                    out.push(Choice::singleton(one));
                }
            }
        } else {
            let mut one = OneIndex::new(index_id);
            for &p in firsts {
                assign_predicate(input, p, 0, &mut one);
            }
            if let Some(rest) = not_first.get(&index_id) {
                for &p in rest {
                    assign_predicate(input, p, position(this, &input.preds[p]), &mut one);
                }
            }
            out.push(Choice::singleton(one));
        }
    }
}

fn enumerate_and_intersect(
    input: &AndInput,
    first: &IndexToPreds,
    not_first: &IndexToPreds,
    out: &mut Vec<Choice>,
) {
    let before = out.len();
    let entries: Vec<(&IndexId, &Vec<PredId>)> = first.iter().collect();
    for (at, &(&first_id, first_preds)) in entries.iter().enumerate() {
        let one_index = &input.indexes[first_id];
        // "We create a scan per predicate so if we have >1 predicate we'll
        // already have at least 2 scans."
        if one_index.multikey && first_preds.len() > 1 {
            let mut one = OneIndex::new(first_id);
            one.preds = first_preds.clone();
            one.positions = vec![0; one.preds.len()];
            one.can_combine = false;
            if one.preds.len() > MAX_SELF_INTERSECTIONS {
                one.preds.truncate(MAX_SELF_INTERSECTIONS);
                one.positions.truncate(MAX_SELF_INTERSECTIONS);
            }
            out.push(Choice::singleton(one));
            continue;
        }
        // (subnode, first assignment) pairs.
        for &sub in input.subnodes {
            let mut one = OneIndex::new(first_id);
            one.preds = first_preds.clone();
            one.positions = vec![0; one.preds.len()];
            out.push(Choice {
                assignments: vec![one],
                subnodes: vec![sub],
            });
            if out.len() - before > INTERSECT_LIMIT {
                return;
            }
        }
        for &(&second_id, second_preds) in &entries[at + 1..] {
            // Both indexes below are `secondIt`'s: mongod reads
            // `firstIndex = (*_indices)[secondIt->first]`, so the key
            // patterns compare equal, `ordering` is 0 and `it1` is always
            // `secondIt` (a long-standing slip the order of choices
            // depends on).
            let second_index = &input.indexes[second_id];
            if out.len() - before > INTERSECT_LIMIT {
                return;
            }
            // A multikey index with several predicates is its own self
            // intersection above.
            if second_index.multikey && second_preds.len() > 1 {
                continue;
            }
            let (it1, it2) = ((second_id, second_preds), (first_id, first_preds));
            let ie1 = &input.indexes[it1.0];
            let ie2 = &input.indexes[it2.0];
            let mut first_assign = OneIndex::new(it1.0);
            first_assign.preds = it1.1.clone();
            first_assign.positions = vec![0; first_assign.preds.len()];
            let mut assigned: BTreeSet<PredId> = first_assign.preds.iter().copied().collect();
            let mut second_assign = OneIndex::new(it2.0);
            for &p in it2.1 {
                if assigned.insert(p) {
                    second_assign.preds.push(p);
                    second_assign.positions.push(0);
                }
            }
            if second_assign.preds.is_empty() {
                continue;
            }
            if !ie1.multikey {
                if let Some(could) = not_first.get(&first_assign.index) {
                    let try_compound: Vec<PredId> = could
                        .iter()
                        .copied()
                        .filter(|p| !assigned.contains(p))
                        .collect();
                    if !try_compound.is_empty() {
                        compound(input, &try_compound, ie1, &mut first_assign);
                    }
                }
            }
            assigned.extend(first_assign.preds.iter().copied());
            if !ie2.multikey {
                if let Some(could) = not_first.get(&second_assign.index) {
                    let try_compound: Vec<PredId> = could
                        .iter()
                        .copied()
                        .filter(|p| !assigned.contains(p))
                        .collect();
                    if !try_compound.is_empty() {
                        compound(input, &try_compound, ie2, &mut second_assign);
                    }
                }
            }
            assigned.extend(second_assign.preds.iter().copied());
            if already_compounded(&assigned, out) {
                continue;
            }
            out.push(Choice {
                assignments: vec![first_assign, second_assign],
                subnodes: Vec::new(),
            });
        }
    }
}

/// Whether the access planner can build the intersection `choice` makes:
/// `AND_SORTED` needs every scan's documents in `RecordId` order (hash
/// intersection is off), so each key field of each scan must be bounded
/// to a point; a subnode beside an index, or any other shape, has no
/// sorted form.
pub(crate) fn buildable(choice: &Choice, preds: &[EPred], indexes: &[EIndex]) -> bool {
    match choice.assignments.as_slice() {
        [] | [_] if choice.subnodes.is_empty() => true,
        [_, _, ..] if choice.subnodes.is_empty() => choice.assignments.iter().all(|a| {
            let key = &indexes[a.index].key;
            !indexes[a.index].wildcard
                && (0..key.len()).all(|pos| {
                    a.preds
                        .iter()
                        .zip(&a.positions)
                        .chain(a.or_pushdowns.iter().zip(std::iter::repeat(&0)))
                        .any(|(&p, &at)| {
                            preds[p].point
                                && if a.or_pushdowns.contains(&p) {
                                    key[pos] == preds[p].path
                                } else {
                                    at == pos
                                }
                        })
                })
        }),
        _ => false,
    }
}

/// `alreadyCompounded`: a single-index choice already holds every
/// predicate of the intersection.
fn already_compounded(assigned: &BTreeSet<PredId>, choices: &[Choice]) -> bool {
    choices.iter().any(|c| {
        let [one] = c.assignments.as_slice() else {
            return false;
        };
        assigned.len() <= one.preds.len()
            && one.preds.iter().filter(|p| assigned.contains(p)).count() == assigned.len()
    })
}

/// `getPosition`: where the predicate's path sits in the key pattern.
fn position(index: &EIndex, pred: &EPred) -> usize {
    index
        .key
        .iter()
        .position(|f| *f == pred.path)
        .expect("a predicate tagged for an index names one of its fields")
}

/// `assignPredicate`: an outside predicate becomes an OR pushdown.
fn assign_predicate(input: &AndInput, pred: PredId, position: usize, one: &mut OneIndex) {
    if input.outside.contains(&pred) {
        one.or_pushdowns.push(pred);
    } else {
        one.preds.push(pred);
        one.positions.push(position);
    }
}

/// `compound`: predicates over the index's later fields, which the first
/// field's assignment leaves out. (mongod pushes a predicate once for each
/// key field of its name.)
fn compound(input: &AndInput, try_compound: &[PredId], index: &EIndex, one: &mut OneIndex) {
    for (pos, field) in index.key.iter().enumerate().skip(1) {
        for &p in try_compound {
            if input.preds[p].path == *field {
                one.preds.push(p);
                one.positions.push(pos);
            }
        }
    }
}

type PossibleFirst = Vec<PredId>;

/// `getPossibleFirstAssignments`.
fn possible_first_assignments(
    input: &AndInput,
    index: &EIndex,
    over_leading: &[PredId],
) -> Vec<PossibleFirst> {
    if index.multikey_paths[0].is_empty() {
        return vec![over_leading.to_vec()];
    }
    let mut by_elem_match: BTreeMap<usize, Vec<PredId>> = BTreeMap::new();
    let mut out: Vec<PossibleFirst> = Vec::new();
    for &p in over_leading {
        match input.preds[p].elem_match {
            None => out.push(vec![p]),
            Some(ctx) => by_elem_match.entry(ctx.id).or_default().push(p),
        }
    }
    for preds in by_elem_match.values() {
        let root = input.preds[preds[0]]
            .elem_match
            .expect("grouped by an $elemMatch")
            .root_len;
        // `lower_bound(root)` is the end: no longer prefix makes it multikey.
        if index.multikey_paths[0].range(root..).next().is_none() {
            out.push(preds.clone());
        } else {
            out.extend(preds.iter().map(|&p| vec![p]));
        }
    }
    out
}

/// `getMultikeyCompoundablePreds`.
fn multikey_compoundable(
    input: &AndInput,
    assigned: &[PredId],
    could_compound: &[PredId],
) -> Vec<PredId> {
    // `None` is the top-level scope.
    let mut used: BTreeMap<Option<usize>, BTreeSet<String>> = BTreeMap::new();
    for &a in assigned {
        let tag = &input.preds[a];
        let mut top = BTreeSet::new();
        top.insert(path_prefix(&tag.path));
        used.insert(None, top);
        if let Some(ctx) = tag.elem_match {
            let mut inner = BTreeSet::new();
            inner.insert(tag.path_prefix.clone());
            used.insert(Some(ctx.id), inner);
        }
    }
    let mut out = Vec::new();
    for &c in could_compound {
        let tag = &input.preds[c];
        let scope = tag.elem_match.map(|e| e.id);
        if !used.contains_key(&scope) {
            let top = used.entry(None).or_default();
            if !top.contains(&path_prefix(&tag.path)) {
                top.insert(path_prefix(&tag.path));
                let mut inner = BTreeSet::new();
                inner.insert(tag.path_prefix.clone());
                used.insert(scope, inner);
                out.push(c);
            }
        } else {
            let inner = used.entry(scope).or_default();
            if !inner.contains(&tag.path_prefix) {
                inner.insert(tag.path_prefix.clone());
                out.push(c);
            }
        }
    }
    out
}

/// `isPathOutsideElemMatch`.
fn outside_elem_match(tag: &EPred, component: usize) -> bool {
    tag.elem_match.is_some_and(|e| component < e.root_len)
}

/// `canAssignPredToIndex`: `used` maps a multikey path prefix to the
/// `$elemMatch` that joined the predicate holding it (`None`: no join).
fn can_assign(
    tag: &EPred,
    multikey_components: &BTreeSet<usize>,
    used: &mut BTreeMap<String, Option<usize>>,
) -> bool {
    let parts: Vec<&str> = tag.path.split('.').collect();
    for &component in multikey_components {
        let prefix = parts[..(component + 1).min(parts.len())].join(".");
        match used.get(&prefix) {
            None => {
                if outside_elem_match(tag, component) {
                    used.insert(prefix, tag.elem_match.map(|e| e.id));
                } else {
                    used.insert(prefix, None);
                    break;
                }
            }
            Some(seen) => {
                if seen.is_none() || *seen != tag.elem_match.map(|e| e.id) {
                    return false;
                }
            }
        }
    }
    true
}

/// `assignMultikeySafePredicates`.
fn assign_multikey_safe(input: &AndInput, could_assign: &[PredId], one: &mut OneIndex) {
    let this = &input.indexes[one.index];
    let mut used: BTreeMap<String, Option<usize>> = BTreeMap::new();
    for (i, &p) in one.preds.clone().iter().enumerate() {
        let tag = &input.preds[p];
        can_assign(tag, &this.multikey_paths[one.positions[i]], &mut used);
    }
    for &p in &one.or_pushdowns.clone() {
        can_assign(&input.preds[p], &this.multikey_paths[0], &mut used);
    }
    for (pos, field) in this.key.iter().enumerate() {
        for &p in could_assign {
            let tag = &input.preds[p];
            if tag.path != *field {
                continue;
            }
            if this.multikey_paths[pos].is_empty() {
                assign_predicate(input, p, pos, one);
                continue;
            }
            if can_assign(tag, &this.multikey_paths[pos], &mut used) {
                assign_predicate(input, p, pos, one);
            }
        }
    }
}

// ---------------------------------------------------------------------
// The memo and its odometer.
// ---------------------------------------------------------------------

#[derive(Clone, Debug)]
struct Lock {
    memo_id: usize,
    iteration_count: usize,
    max_iter_count: Option<usize>,
}

#[derive(Clone, Debug)]
#[allow(dead_code)] // `Or` and `Array` are built by `add_or` / `add_array`
enum Assign {
    /// An `AND` (or a leaf): the choices and the one it is on.
    And {
        choices: Vec<Choice>,
        counter: usize,
    },
    /// An `$or` without the lockstep order: every child, odometer-style.
    Or {
        subnodes: Vec<usize>,
        counter: usize,
    },
    /// An `$or` in lockstep order.
    Lockstep {
        subnodes: Vec<Lock>,
        exhausted: bool,
        total: usize,
    },
    /// An `$elemMatch` object: one child at a time.
    Array {
        subnodes: Vec<usize>,
        counter: usize,
    },
}

/// The memo of one query (`_memo`), numbered from 1 as mongod's is.
#[derive(Default)]
pub(crate) struct Memo {
    nodes: Vec<Assign>,
    or_limit: usize,
    /// `_explainInfo.hitIndexedOrLimit`.
    pub hit_or_limit: bool,
}

impl Memo {
    pub(crate) fn new() -> Self {
        Memo {
            nodes: Vec::new(),
            or_limit: OR_LIMIT,
            hit_or_limit: false,
        }
    }

    fn at(&mut self, id: usize) -> &mut Assign {
        &mut self.nodes[id - 1]
    }

    /// `allocateAssignment` for an `AND` node; returns its memo id.
    pub(crate) fn add_and(&mut self, choices: Vec<Choice>) -> usize {
        self.nodes.push(Assign::And {
            choices,
            counter: 0,
        });
        self.nodes.len()
    }

    /// An `$or` over `subnodes` memo ids, in lockstep order.
    pub(crate) fn add_lockstep_or(&mut self, subnodes: Vec<usize>) -> usize {
        self.nodes.push(Assign::Lockstep {
            subnodes: subnodes
                .into_iter()
                .map(|memo_id| Lock {
                    memo_id,
                    iteration_count: 0,
                    max_iter_count: None,
                })
                .collect(),
            exhausted: false,
            total: 0,
        });
        self.nodes.len()
    }

    /// An `$or` that is not enumerated in lockstep order.
    #[allow(dead_code)] // `ENUMERATE_OR_CHILDREN_LOCKSTEP` is always on here
    pub(crate) fn add_or(&mut self, subnodes: Vec<usize>) -> usize {
        self.nodes.push(Assign::Or {
            subnodes,
            counter: 0,
        });
        self.nodes.len()
    }

    /// An `$elemMatch` object's `ArrayAssignment`.
    #[allow(dead_code)] // for the `$elemMatch` slice
    pub(crate) fn add_array(&mut self, subnodes: Vec<usize>) -> usize {
        self.nodes.push(Assign::Array {
            subnodes,
            counter: 0,
        });
        self.nodes.len()
    }

    /// The choice `choice` of the `AND` `id`.
    pub(crate) fn choice(&self, id: usize, choice: usize) -> &Choice {
        match &self.nodes[id - 1] {
            Assign::And { choices, .. } => &choices[choice],
            _ => panic!("memo node {id} is not an AND"),
        }
    }

    /// `tagMemo`: the `(memo id, choice)` of every `AND` the current state
    /// reads, from `id` down.
    pub(crate) fn tag(&self, id: usize, out: &mut Vec<(usize, usize)>) {
        match &self.nodes[id - 1] {
            Assign::Or { subnodes, .. } => {
                for &s in subnodes {
                    self.tag(s, out);
                }
            }
            Assign::Array { subnodes, counter } => self.tag(subnodes[*counter], out),
            Assign::Lockstep { subnodes, .. } => {
                for s in subnodes {
                    self.tag(s.memo_id, out);
                }
            }
            Assign::And { choices, counter } => {
                for &s in &choices[*counter].subnodes {
                    self.tag(s, out);
                }
                out.push((id, *counter));
            }
        }
    }

    /// `nextMemo`: true when the subtree has no further state (a carry) and
    /// has restarted at its beginning.
    pub(crate) fn next(&mut self, id: usize) -> bool {
        let or_limit = self.or_limit;
        match self.at(id).clone() {
            Assign::Or {
                subnodes,
                mut counter,
            } => {
                counter += 1;
                if let Assign::Or { counter: c, .. } = self.at(id) {
                    *c = counter;
                }
                if counter >= or_limit {
                    self.hit_or_limit = true;
                    return true;
                }
                for s in subnodes {
                    if !self.next(s) {
                        return false;
                    }
                }
                true
            }
            Assign::Lockstep { .. } => {
                let total = {
                    let Assign::Lockstep { total, .. } = self.at(id) else {
                        unreachable!()
                    };
                    *total += 1;
                    *total
                };
                if total >= or_limit {
                    self.hit_or_limit = true;
                    return true;
                }
                self.next_lockstep(id)
            }
            Assign::Array {
                subnodes,
                mut counter,
            } => {
                if !self.next(subnodes[counter]) {
                    return false;
                }
                counter += 1;
                let carry = counter >= subnodes.len();
                if let Assign::Array { counter: c, .. } = self.at(id) {
                    *c = if carry { 0 } else { counter };
                }
                carry
            }
            Assign::And { choices, counter } => {
                for &s in &choices[counter].subnodes {
                    if !self.next(s) {
                        return false;
                    }
                }
                let carry = counter + 1 >= choices.len();
                if let Assign::And { counter: c, .. } = self.at(id) {
                    *c = if carry { 0 } else { counter + 1 };
                }
                carry
            }
        }
    }

    /// `_nextMemoForLockstepOrAssignment`.
    fn next_lockstep(&mut self, id: usize) -> bool {
        let or_limit = self.or_limit;
        let lock = |m: &mut Memo| -> (Vec<Lock>, bool, usize) {
            let Assign::Lockstep {
                subnodes,
                exhausted,
                total,
            } = m.at(id)
            else {
                unreachable!()
            };
            (subnodes.clone(), *exhausted, *total)
        };
        let store = |m: &mut Memo, subs: Vec<Lock>, ex: bool| {
            if let Assign::Lockstep {
                subnodes,
                exhausted,
                ..
            } = m.at(id)
            {
                *subnodes = subs;
                *exhausted = ex;
            }
        };
        let (mut subs, mut exhausted, total) = lock(self);
        if !exhausted {
            let mut everyone_rolled_over = true;
            for node in subs.iter_mut() {
                node.iteration_count += 1;
                if self.next(node.memo_id) {
                    node.max_iter_count = Some(node.iteration_count);
                    node.iteration_count = 0;
                    exhausted = true;
                } else {
                    everyone_rolled_over = false;
                }
            }
            if should_reset(&subs, exhausted, total, or_limit) {
                store(self, subs, false);
                return true;
            }
            if !everyone_rolled_over {
                store(self, subs, exhausted);
                return false;
            }
        }
        // `advanceOnce`.
        let advance_once = |m: &mut Memo, subs: &mut Vec<Lock>| {
            for node in subs.iter_mut() {
                node.iteration_count += 1;
                if !m.next(node.memo_id) {
                    return;
                }
                node.max_iter_count = Some(node.iteration_count);
                node.iteration_count = 0;
            }
        };
        advance_once(self, &mut subs);
        if subs
            .iter()
            .all(|s| s.iteration_count == subs[0].iteration_count)
        {
            advance_once(self, &mut subs);
        }
        if !should_reset(&subs, exhausted, total, or_limit) {
            store(self, subs, exhausted);
            return false;
        }
        for node in subs.iter_mut() {
            if node.iteration_count != 0 {
                while !self.next(node.memo_id) {}
                node.iteration_count = 0;
            }
        }
        store(self, subs, false);
        true
    }
}

/// `LockstepOrAssignment::shouldResetBeforeProceeding`.
fn should_reset(subs: &[Lock], exhausted: bool, total: usize, or_limit: usize) -> bool {
    if total == 0 || !exhausted {
        return false;
    }
    let mut possible: usize = 1;
    for s in subs {
        let Some(max) = s.max_iter_count else {
            return false;
        };
        possible = possible.saturating_mul(max);
        if possible >= or_limit {
            return false;
        }
    }
    total.is_multiple_of(possible)
}

/// The plans of a query whose root is `root`, as mongod's `getNext` loop
/// yields them: each plan is the `(memo id, choice)` of every `AND` it
/// reads. `max` is `internalQueryPlannerMaxIndexedSolutions`.
pub(crate) fn plans(memo: &mut Memo, root: usize, max: usize) -> Vec<Vec<(usize, usize)>> {
    let mut out = Vec::new();
    loop {
        let mut tags = Vec::new();
        memo.tag(root, &mut tags);
        out.push(tags);
        if memo.next(root) || out.len() >= max {
            return out;
        }
    }
}

/// The combinations of branch choices `nextMemo` visits for an `$or` whose
/// branches have `counts` choices each, in lockstep order and capped as
/// mongod caps it: one entry per plan, one choice index per branch.
pub(crate) fn lockstep_order(counts: &[usize]) -> Vec<Vec<usize>> {
    let mut memo = Memo::new();
    let ids: Vec<usize> = counts
        .iter()
        .map(|&n| memo.add_and(vec![Choice::default(); n.max(1)]))
        .collect();
    let or = memo.add_lockstep_or(ids.clone());
    let root = memo.add_and(vec![Choice {
        assignments: Vec::new(),
        subnodes: vec![or],
    }]);
    plans(&mut memo, root, usize::MAX)
        .into_iter()
        .map(|tags| {
            ids.iter()
                .map(|id| tags.iter().find(|(i, _)| i == id).map_or(0, |t| t.1))
                .collect()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A leaf predicate on `path` with the given index ids.
    fn pred(path: &str, first: &[usize], not_first: &[usize]) -> EPred {
        EPred {
            path: path.into(),
            first: first.to_vec(),
            not_first: not_first.to_vec(),
            elem_match: None,
            path_prefix: path_prefix(path),
            point: false,
        }
    }

    fn index(fields: &[&str]) -> EIndex {
        EIndex {
            wildcard: false,
            key: fields.iter().map(|f| f.to_string()).collect(),
            multikey: false,
            multikey_paths: Vec::new(),
        }
    }

    /// mongod 8.2.11, `{$or: [{a: 3, b: 1}, {b: 5}], e: 1}` over `a_1`,
    /// `b_1`, `a_1_d_1`, `b_1_d_1`: the memo it logged at verbosity 5, node
    /// by node (choice 4 is `b_1` then `a_1`: `it1` is `secondIt`).
    #[test]
    fn the_memo_mongod_logged_for_an_or_of_two_branches() {
        let indexes = [
            index(&["a"]),
            index(&["b"]),
            index(&["a", "d"]),
            index(&["b", "d"]),
        ];
        // Predicates: 0 `a: 3`, 1 `b: 1`, 2 `b: 5`.
        let preds = [
            pred("a", &[0, 2], &[]),
            pred("b", &[1, 3], &[]),
            pred("b", &[1, 3], &[]),
        ];
        let branch0 = and_choices(&AndInput {
            preds: &preds,
            indexes: &indexes,
            indexed: &[0, 1],
            outside: &[],
            subnodes: &[],
            intersect: true,
        });
        let shape = |c: &Choice| -> Vec<(usize, Vec<usize>)> {
            c.assignments
                .iter()
                .map(|a| (a.index, a.preds.clone()))
                .collect()
        };
        let got: Vec<_> = branch0.iter().map(shape).collect();
        assert_eq!(
            got,
            vec![
                vec![(0, vec![0])],
                vec![(1, vec![1])],
                vec![(2, vec![0])],
                vec![(3, vec![1])],
                vec![(1, vec![1]), (0, vec![0])],
                vec![(3, vec![1]), (0, vec![0])],
                vec![(2, vec![0]), (1, vec![1])],
                vec![(3, vec![1]), (2, vec![0])],
            ]
        );
        let branch1 = and_choices(&AndInput {
            preds: &preds,
            indexes: &indexes,
            indexed: &[2],
            outside: &[],
            subnodes: &[],
            intersect: true,
        });
        assert_eq!(branch1.len(), 2);
        // The odometer: ten states, as `nextMemo` logged them.
        let mut memo = Memo::new();
        let n1 = memo.add_and(branch0);
        let n2 = memo.add_and(branch1);
        let or = memo.add_lockstep_or(vec![n1, n2]);
        let root = memo.add_and(vec![Choice {
            assignments: Vec::new(),
            subnodes: vec![or],
        }]);
        let seen: Vec<(usize, usize)> = plans(&mut memo, root, 64)
            .iter()
            .map(|p| {
                let at = |id| p.iter().find(|(i, _)| *i == id).unwrap().1;
                (at(n1), at(n2))
            })
            .collect();
        assert_eq!(
            seen,
            vec![
                (0, 0),
                (1, 1),
                (2, 0),
                (3, 0),
                (4, 0),
                (5, 0),
                (6, 0),
                (7, 0),
                (0, 1),
                (2, 1)
            ]
        );
        assert!(memo.hit_or_limit);
    }

    #[test]
    fn lockstep_order_is_what_measured_before_the_port() {
        let got: Vec<String> = lockstep_order(&[2, 3])
            .iter()
            .map(|v| v.iter().map(|d| d.to_string()).collect())
            .collect();
        assert_eq!(got, ["00", "11", "02", "12", "10", "01"]);
        // Twelve combinations, ten states: `internalQueryEnumerationMaxOrSolutions`.
        assert_eq!(lockstep_order(&[2, 2, 3]).len(), 10);
        assert_eq!(
            &lockstep_order(&[2, 2, 3])[..2],
            &[vec![0, 0, 0], vec![1, 1, 1]]
        );
    }

    /// The odometer over plain branches, as measured on mongod 8.2.11 by
    /// counting the plans `explain` lists.
    #[test]
    fn the_lockstep_odometer_counts_what_mongod_lists() {
        let count = |n0: usize, n1: usize| {
            let mut memo = Memo::new();
            let leaf = |m: &mut Memo, n: usize| {
                m.add_and(vec![
                    Choice {
                        assignments: Vec::new(),
                        subnodes: Vec::new()
                    };
                    n
                ])
            };
            let a = leaf(&mut memo, n0);
            let b = leaf(&mut memo, n1);
            let or = memo.add_lockstep_or(vec![a, b]);
            let root = memo.add_and(vec![Choice {
                assignments: Vec::new(),
                subnodes: vec![or],
            }]);
            plans(&mut memo, root, 64).len()
        };
        for (n0, n1, want) in [
            (2, 2, 4),
            (3, 3, 9),
            (4, 2, 8),
            (4, 3, 10),
            (4, 4, 10),
            (5, 2, 10),
            (6, 2, 10),
        ] {
            assert_eq!(count(n0, n1), want, "{n0}x{n1}");
        }
    }
}
