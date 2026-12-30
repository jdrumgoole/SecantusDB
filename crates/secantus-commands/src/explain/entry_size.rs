//! A plan cache entry's `estimatedSizeBytes`: the bytes mongod 8.2.11
//! estimates the entry takes in its memory
//! (`PlanCacheEntryBase::_estimateObjectSizeInBytes`, `plan_cache.h`).
//!
//! The estimate is a "deep size" over mongod's C++ objects, so it is the
//! sum of two kinds of term:
//!
//! - what the entry holds -- BSON sizes (`objsize()`), string capacities,
//!   vector capacities -- which follows from the entry this server builds;
//! - the `sizeof` of each C++ type, which follows from how mongod was
//!   built: the standard library and the CPU. Those are a [`Layout`], one
//!   per mongod build, chosen by the target this server is built for
//!   (Joe, 2026-11-08).
//!
//! The tree is mongod's, function for function:
//!
//! - the entry: `sizeof(PlanCacheEntryBase)`, its `SolutionCacheData` and
//!   its `DebugInfo`;
//! - `SolutionCacheData`: its `sizeof` and its `PlanCacheIndexTree`, one
//!   node per node of the query's match expression, each node carrying a
//!   copy of the `IndexEntry` its index tag names. mongod tags the
//!   predicates its plan assigned to an index, and then every node above
//!   them with the lowest-numbered index below it (`tagForSort`);
//! - `DebugInfo`: the BSON of the query, sort, projection, collation and
//!   distinct it was created from, and its `PlanRankingDecision` -- every
//!   candidate's `PlanStageStats` tree and the vectors of scores and of the
//!   candidates' order, by capacity.
//!
//! Measured against mongod 8.2.11 on macOS arm64 (2026-11-08) and Linux
//! x86_64 (2026-11-30, `tests/backlog/test_rm_340_342_plan_cache_gaps.py`): every term below
//! reproduces mongod's figure exactly over one and two field indexes,
//! `_id_`, multikey fields, sorts, projections, skips, limits, `$in`,
//! `$ne`, ranges, index names around the short-string limit, three
//! candidates, `AND_SORTED` and `SORT_MERGE` candidates, and the entries a
//! query run in SBE caches.

use std::collections::BTreeSet;

use bson::{Bson, Document};

/// The `sizeof` of each type the estimate counts, for one mongod build.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Layout {
    /// `PlanCacheEntryBase<SolutionCacheData, DebugInfo>`.
    pub entry: u64,
    pub solution_cache_data: u64,
    pub index_tree: u64,
    pub index_entry: u64,
    pub ranking_decision: u64,
    /// `BasePlanStageStats<CommonStats, StageType>`.
    pub stage_stats: u64,
    /// `MultikeyComponents`: one per key field of `multikeyPaths`.
    pub multikey_components: u64,
    pub index_scan_stats: u64,
    /// `DistinctScanStats`.
    pub distinct_scan_stats: u64,
    pub fetch_stats: u64,
    pub sort_stats: u64,
    pub limit_stats: u64,
    pub skip_stats: u64,
    pub projection_stats: u64,
    pub and_sorted_stats: u64,
    pub merge_sort_stats: u64,
    /// `OrStats` (measured 8.2.11: an `OR` winner adds 32 bytes).
    pub or_stats: u64,
    /// `PlanCacheIndexTree::OrPushdown`: an `IndexEntry::Identifier` (two
    /// strings), `position`, `canCombineBounds` and the `route` deque.
    pub or_pushdown: u64,
    /// `std::string::capacity()` of a string of this length, built by copy.
    pub string_capacity: fn(usize) -> u64,
    /// The capacity a full `std::vector` grows to.
    pub vector_growth: fn(usize) -> usize,
}

/// libc++ on arm64: mongod's macOS build. Each `sizeof` is the type's
/// members as `r8.2.11` declares them, laid out by the LP64 ABI with
/// libc++'s 24-byte `std::string`, `std::vector` and `std::set`; the sum
/// they make is mongod's figure (measured 8.2.11, 2026-11-08).
pub(crate) const LIBCXX_ARM64: Layout = Layout {
    entry: 88,
    solution_cache_data: 40,
    index_tree: 72,
    index_entry: 328,
    ranking_decision: 96,
    stage_stats: 160,
    multikey_components: 32,
    index_scan_stats: 320,
    // measured 8.2.11 on macOS arm64, 2026-12-06
    distinct_scan_stats: 288,
    fetch_stats: 24,
    sort_stats: 104,
    limit_stats: 16,
    skip_stats: 16,
    projection_stats: 24,
    and_sorted_stats: 32,
    merge_sort_stats: 40,
    or_stats: 32,
    or_pushdown: 112,
    string_capacity: libcxx_string_capacity,
    vector_growth: secantus_core::memlimit::doubled,
};

/// libstdc++ on x86_64: mongod's Linux build. A type differs from
/// [`LIBCXX_ARM64`] by the library types it holds: `std::string` is 32
/// bytes (libc++: 24), `std::set` 48 (24) and `std::deque` 80 (48), while
/// `std::vector` is 24 in both. So an `IndexEntry` (two strings and a set)
/// is 40 bytes larger, `IndexScanStats` (two strings) 16, and an
/// `OrPushdown` (two strings and a deque) 48; the rest are the same size
/// (measured on Linux x86_64 mongod 8.2.11, 2026-11-30).
pub(crate) const LIBSTDCXX_X86_64: Layout = Layout {
    entry: 88,
    solution_cache_data: 40,
    index_tree: 72,
    index_entry: 368,
    ranking_decision: 96,
    stage_stats: 160,
    multikey_components: 32,
    index_scan_stats: 336,
    // arm64's 288 plus 8 for its one `std::string`, `indexName` (not yet
    // measured on Linux; the RM-1088 gap test runs there in CI)
    distinct_scan_stats: 296,
    fetch_stats: 24,
    sort_stats: 104,
    limit_stats: 16,
    skip_stats: 16,
    projection_stats: 24,
    and_sorted_stats: 32,
    merge_sort_stats: 40,
    or_stats: 32,
    or_pushdown: 160,
    string_capacity: libstdcxx_string_capacity,
    vector_growth: secantus_core::memlimit::doubled,
};

/// The MSVC STL on x86_64: mongod's Windows build. `std::string` is
/// libstdc++'s 32 bytes, `std::set` 16 (48) and `std::deque` 40 (80), so an
/// `IndexEntry` is 32 bytes smaller than [`LIBSTDCXX_X86_64`]'s and an
/// `OrPushdown` 40 (measured on Windows mongod 8.2.11, 2026-12-17,
/// RM-10036).
pub(crate) const MSVC_X86_64: Layout = Layout {
    entry: 88,
    solution_cache_data: 40,
    index_tree: 72,
    index_entry: 336,
    ranking_decision: 96,
    stage_stats: 160,
    multikey_components: 32,
    index_scan_stats: 336,
    distinct_scan_stats: 296,
    fetch_stats: 24,
    sort_stats: 104,
    limit_stats: 16,
    skip_stats: 16,
    projection_stats: 24,
    and_sorted_stats: 32,
    merge_sort_stats: 40,
    or_stats: 32,
    or_pushdown: 120,
    string_capacity: msvc_string_capacity,
    vector_growth: secantus_core::memlimit::grown_by_half,
};

/// libstdc++'s `basic_string`: up to 15 characters fit in the object
/// itself; a longer string built by copy has a buffer of exactly its
/// length (measured on Linux x86_64 mongod 8.2.11: every character past
/// the 15th adds 1 byte a copy, through 70).
fn libstdcxx_string_capacity(len: usize) -> u64 {
    len.max(15) as u64
}

/// The MSVC STL's `basic_string`: up to 15 characters fit in the object
/// itself; a longer string's capacity is the next one less than a multiple
/// of 16 (measured on Windows mongod 8.2.11: index names of 16 to 31
/// characters all add 16 bytes a copy, 32 to 47 32).
fn msvc_string_capacity(len: usize) -> u64 {
    len as u64 | 15
}

/// libc++'s `basic_string::__recommend`: up to 22 characters fit in the
/// object itself; a longer string's buffer is its length and terminator
/// rounded up to 8, and never exactly the inline capacity plus one
/// (measured 8.2.11: names of 22, 23, 24, 31, 32 and 40 characters add
/// 0, 2, 9, 9, 17 and 25 bytes a copy).
fn libcxx_string_capacity(len: usize) -> u64 {
    const INLINE: u64 = 22;
    let len = len as u64;
    if len <= INLINE {
        return INLINE;
    }
    let guess = ((len + 1 + 7) & !7) - 1;
    if guess == INLINE + 1 {
        guess + 1
    } else {
        guess
    }
}

/// The layout of the mongod build this server stands in for: the
/// platform it is built for. `None` where no mongod build of the platform
/// has been measured: the field is then left out rather than given
/// another build's number.
pub(crate) const LAYOUT: Option<Layout> = if cfg!(all(target_os = "macos", target_arch = "aarch64"))
{
    Some(LIBCXX_ARM64)
} else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
    Some(LIBSTDCXX_X86_64)
} else if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
    Some(MSVC_X86_64)
} else {
    None
};

/// An index as an `IndexEntry` copy holds it.
#[derive(Clone, Debug)]
pub(crate) struct IndexCopy {
    pub name: String,
    pub key: Document,
    /// Per key field, how many path components are multikey; empty for an
    /// index without path-level multikey metadata (`_id_`).
    pub multikey: Vec<usize>,
    /// Its position among the query's relevant indexes, the catalog's
    /// order: `tagForSort` tags a node with its lowest-numbered index.
    pub number: usize,
}

/// The index tags mongod's plan put on one clause of the conjunction.
#[derive(Clone, Debug)]
pub(crate) enum ClauseTag {
    /// No index answers the clause: it is rechecked by a FETCH.
    None,
    /// The clause's predicate set the bounds of this index.
    One(IndexCopy),
    /// An `$or`: the index each branch reads, and the positions of the
    /// branch's predicates assigned to it, in the order of the branches.
    Or(Vec<(IndexCopy, BTreeSet<usize>)>),
    /// A predicate mongod pushes into branches of the clause that is the
    /// `$or` (an `OrPushdownTag`): the index each destination branch reads.
    Pushdown(Vec<IndexCopy>),
}

/// One `PlanCacheIndexTree::OrPushdown`: the index of the destination and
/// the length of its `route`, the child positions from the node the
/// predicate came from down to the branch.
#[derive(Clone, Debug)]
pub(crate) struct OrPushdown {
    pub index: IndexCopy,
    pub route: usize,
}

/// A node of the `PlanCacheIndexTree`: the match expression's node, and the
/// index its tag names, if any.
#[derive(Clone, Debug, Default)]
pub(crate) struct TreeNode {
    pub entry: Option<IndexCopy>,
    pub children: Vec<TreeNode>,
    pub or_pushdowns: Vec<OrPushdown>,
}

/// The capacity `push_back` leaves a vector of `n` elements with.
fn grown(l: &Layout, n: usize) -> u64 {
    let mut capacity = 0;
    while capacity < n {
        capacity = (l.vector_growth)(capacity);
    }
    capacity as u64
}

/// `BSONObj::objsize()`; an absent object is the empty `BSONObj` (5).
/// `None` for a document that does not encode: no size is given then.
fn objsize(d: Option<&Document>) -> Option<u64> {
    let Some(d) = d else { return Some(5) };
    crate::bsondoc::to_vec(d).ok().map(|b| b.len() as u64)
}

/// `IndexEntry::estimateObjectSizeInBytes`: `multikeyPaths` by element,
/// the identifier's two strings (the disambiguator is empty), the key
/// pattern; `infoObj` is shared with the catalog and left out.
fn index_entry(l: &Layout, ie: &IndexCopy) -> Option<u64> {
    let paths: u64 = ie.multikey.len() as u64 * l.multikey_components
        + ie.multikey.iter().map(|&n| n as u64).sum::<u64>();
    Some(
        paths
            + (l.string_capacity)(ie.name.len())
            + (l.string_capacity)(0)
            + objsize(Some(&ie.key))?
            + l.index_entry,
    )
}

/// `PlanCacheIndexTree::estimateObjectSizeInBytes`.
fn index_tree(l: &Layout, node: &TreeNode) -> Option<u64> {
    let mut size = grown(l, node.children.len()) * 8;
    for c in &node.children {
        size += index_tree(l, c)?;
    }
    if let Some(e) = &node.entry {
        size += index_entry(l, e)?;
    }
    // `orPushdowns` counts each element, not the vector's capacity.
    for p in &node.or_pushdowns {
        size += p.route as u64 * 8
            + (l.string_capacity)(p.index.name.len())
            + (l.string_capacity)(0)
            + l.or_pushdown;
    }
    Some(size + l.index_tree)
}

/// `PlanStageStats::estimateObjectSizeInBytes`, over a stage as
/// `creationExecStats` prints it. `None` for a stage whose stats this does
/// not size.
fn stage(l: &Layout, s: &Document) -> Option<u64> {
    let mut children: Vec<&Document> = Vec::new();
    if let Ok(input) = s.get_document("inputStage") {
        children.push(input);
    }
    if let Ok(inputs) = s.get_array("inputStages") {
        for i in inputs {
            children.push(i.as_document()?);
        }
    }
    let mut size = 0;
    for c in &children {
        size += stage(l, c)?;
    }
    size += grown(l, children.len()) * 8;
    size += objsize(s.get_document("filter").ok())?;
    let specific = match s.get_str("stage").ok()? {
        // `indexType`: empty for a btree index.
        "IXSCAN" => scan_size(l, s)? + (l.string_capacity)(0) + l.index_scan_stats,
        // `DistinctScanStats` keeps the same index fields, and no `indexType`.
        "DISTINCT_SCAN" => scan_size(l, s)? + l.distinct_scan_stats,
        "FETCH" => l.fetch_stats,
        "SORT" => objsize(s.get_document("sortPattern").ok())? + l.sort_stats,
        "SORT_MERGE" => objsize(s.get_document("sortPattern").ok())? + l.merge_sort_stats,
        "LIMIT" => l.limit_stats,
        "SKIP" => l.skip_stats,
        "PROJECTION_SIMPLE" | "PROJECTION_DEFAULT" | "PROJECTION_COVERED" => {
            objsize(s.get_document("transformBy").ok())? + l.projection_stats
        }
        // `failedAnd`, sized to the children.
        "AND_SORTED" => children.len() as u64 * 8 + l.and_sorted_stats,
        "OR" => l.or_stats,
        _ => return None,
    };
    Some(size + specific + l.stage_stats)
}

/// What an index scan's stats hold beyond their `sizeof`: `multiKeyPaths`
/// by element, the key pattern, collation and bounds, and the index name.
fn scan_size(l: &Layout, s: &Document) -> Option<u64> {
    let paths = s.get_document("multiKeyPaths").ok();
    let components: u64 = paths
        .map(|p| {
            p.iter()
                .map(|(_, v)| match v {
                    Bson::Array(a) => a.len() as u64,
                    _ => 0,
                })
                .sum()
        })
        .unwrap_or(0);
    Some(
        paths.map_or(0, |p| p.len() as u64) * l.multikey_components
            + components
            + objsize(s.get_document("keyPattern").ok())?
            + objsize(s.get_document("collation").ok())?
            + objsize(s.get_document("indexBounds").ok())?
            + (l.string_capacity)(s.get_str("indexName").ok()?.len()),
    )
}

/// The size of one candidate's statistics, an element of the entry's
/// `creationExecStats`. `None` for a stage this does not size.
pub(crate) fn candidate(l: &Layout, creation: &Document) -> Option<u64> {
    stage(l, creation.get_document("executionStages").ok()?)
}

/// What an entry's `DebugInfo` takes: `created_from` is its
/// `createdFromQuery`, and `candidates` the size of each candidate's
/// statistics ([`candidate`]).
pub(crate) fn debug_info(l: &Layout, created_from: &Document, candidates: &[u64]) -> Option<u64> {
    let mut created = 0;
    for f in ["query", "sort", "projection", "collation", "distinct"] {
        created += objsize(created_from.get_document(f).ok())?;
    }
    // `candidatePlanStats`, `scores` and `candidateOrder` grow one by one;
    // no candidate failed, so `failedCandidates` holds nothing.
    let decision =
        candidates.iter().sum::<u64>() + grown(l, candidates.len()) * 8 * 3 + l.ranking_decision;
    Some(created + decision)
}

/// The `estimatedSizeBytes` of an entry that keeps no `DebugInfo`. `tree` is
/// its `PlanCacheIndexTree`.
pub(crate) fn estimate(l: &Layout, tree: &TreeNode) -> Option<u64> {
    Some(l.entry + l.solution_cache_data + index_tree(l, tree)?)
}

/// The `PlanCacheIndexTree` mongod builds from the match expression
/// `canonical` (its `parsedQuery`) when its plan assigned the clauses
/// `tagged` to `index` (`QueryPlanner::cacheDataFromTaggedTree`, after
/// `tagForSort`). `None` for an expression whose tree this does not build:
/// `$jsonSchema` below the top level, a predicate of several operators.
pub(crate) fn tagged_tree(
    canonical: &Document,
    clauses: &[Document],
    tags: &[ClauseTag],
) -> Option<TreeNode> {
    let mut children = Vec::with_capacity(clauses.len());
    for (i, clause) in clauses.iter().enumerate() {
        children.push(match tags.get(i).unwrap_or(&ClauseTag::None) {
            ClauseTag::None => clause_node(clause, None)?,
            ClauseTag::One(ix) => clause_node(clause, Some(ix))?,
            ClauseTag::Or(branches) => or_node(clause, branches)?,
            ClauseTag::Pushdown(dests) => {
                let mut node = clause_node(clause, None)?;
                node.or_pushdowns = dests
                    .iter()
                    .map(|ix| OrPushdown {
                        index: ix.clone(),
                        route: ROUTE,
                    })
                    .collect();
                node
            }
        });
    }
    let rooted_and = canonical.len() == 1 && canonical.contains_key("$and");
    if !rooted_and {
        let [only] = <[TreeNode; 1]>::try_from(children).ok()?;
        return Some(only);
    }
    Some(sort_tagged(TreeNode {
        entry: None,
        children,
        ..Default::default()
    }))
}

/// One clause of the conjunction: a predicate (no children), or a `$not`
/// over one. A tagged clause's predicate carries the index.
fn clause_node(clause: &Document, tag: Option<&IndexCopy>) -> Option<TreeNode> {
    let mut fields = clause.iter();
    let (path, value) = fields.next()?;
    if fields.next().is_some() {
        return None;
    }
    let leaf = || TreeNode {
        entry: tag.cloned(),
        children: vec![],
        ..Default::default()
    };
    if path.starts_with('$') {
        return match path.as_str() {
            "$expr" | "$where" | "$alwaysTrue" | "$alwaysFalse" | "$text" | "$sampleRate" => {
                Some(leaf())
            }
            // An `$or` or a `$nor` the winner does not read: a node a branch,
            // a branch of several predicates an `AND` over them, and no tag
            // anywhere below (measured 8.2.11 on macOS arm64: 3489 for
            // `{$or: [{e: null}, {f: 5}], a: {$lt: 5}, b: {$lt: 3}}` over
            // `a_1` and `b_1`, 3732 with `g: null` in its first branch).
            // A `$not` over several predicates is canonically `{$nor:
            // [{$and: [...]}]}`, a `NOR` over an `AND` (3618 for `{a: {$lt:
            // 5}, c: {$lt: 3}, b: {$not: {$gt: 1, $lt: 90}}}` over `a_1`
            // and `c_1`).
            "$or" | "$nor" if tag.is_none() => {
                let children = value
                    .as_array()?
                    .iter()
                    .map(|b| untagged_branch(b.as_document()?))
                    .collect::<Option<Vec<_>>>()?;
                Some(TreeNode {
                    children,
                    ..Default::default()
                })
            }
            _ => None,
        };
    }
    let Bson::Document(pred) = value else {
        return Some(leaf());
    };
    let ops: Vec<&str> = pred.keys().map(String::as_str).collect();
    match ops.as_slice() {
        // An `ELEM_MATCH_VALUE` holds one node per operator; a `$not`
        // inside is a `NOT` over its predicate. Nothing below it carries a
        // tag: when the plan's index read it, mongod tags the
        // `ELEM_MATCH_VALUE` itself (`Indexability::arrayUsesIndexOnOwnField`;
        // measured 8.2.11: two copies of the index entry for `{a: {$lt: 5},
        // b: {$elemMatch: {$not: {$gt: 3}}}}` read from `b_1`, by the
        // name's length). The object form is an `ELEM_MATCH_OBJECT`
        // ([`elem_match_object`]).
        ["$elemMatch"] => {
            let inner = pred.get_document("$elemMatch").ok()?;
            // A logical operator takes queries on the element's fields, so
            // it is the object form too (measured 8.2.11: 3656 for `{a:
            // {$lt: 5}, b: {$lt: 3}, x: {$elemMatch: {$or: [{e: 1}, {f:
            // 2}]}}}` over `a_1` and `b_1` on macOS arm64).
            let object = inner.keys().next().is_some_and(|k| {
                !k.starts_with('$') || matches!(k.as_str(), "$and" | "$or" | "$nor")
            });
            if object {
                return elem_match_object(path, inner, tag);
            }
            let mut children = Vec::with_capacity(inner.len());
            for (op, v) in inner {
                if !op.starts_with('$') {
                    return None;
                }
                children.push(clause_node(&bson::doc! { path: { op: v.clone() } }, None)?);
            }
            Some(TreeNode {
                entry: tag.cloned(),
                children,
                ..Default::default()
            })
        }
        ["$not"] => {
            let one = match pred.get("$not")? {
                Bson::Document(d) => d.len() == 1 && !d.contains_key("$elemMatch"),
                Bson::RegularExpression(_) => true,
                _ => false,
            };
            if !one {
                return None;
            }
            Some(sort_tagged(TreeNode {
                entry: None,
                children: vec![leaf()],
                ..Default::default()
            }))
        }
        [_] | ["$regex", "$options"] => Some(leaf()),
        _ => None,
    }
}

/// A branch of an `$or` or `$nor` no index answers: its one predicate's
/// node, or an `AND` over several.
fn untagged_branch(branch: &Document) -> Option<TreeNode> {
    let mut children = super::plan::clauses(branch)
        .iter()
        .map(|p| clause_node(p, None))
        .collect::<Option<Vec<_>>>()?;
    match children.len() {
        0 => None,
        1 => children.pop(),
        _ => Some(TreeNode {
            children,
            ..Default::default()
        }),
    }
}

/// An `ELEM_MATCH_OBJECT` over `{path: {$elemMatch: inner}}`: one child,
/// the inner predicate on its own relative path, which carries the tag
/// when the plan read it from the index on `path.<field>`; `tagForSort`
/// then tags the `ELEM_MATCH_OBJECT` with it too (measured 8.2.11: 3230
/// for `{a: {$lt: 5}, d: {$elemMatch: {e: 3}}}` over `a_1`, `b_1` and
/// `d.e_1` on macOS arm64). An inner conjunction of several predicates
/// (canonically `{$and: [...]}`) is an `AND` over one node a predicate
/// (measured 8.2.11: 3486 for `{a: {$lt: 5}, d: {$elemMatch: {e: {$lt:
/// 2}, f: null}}}` read from `a_1`). Read from the index, the predicate on
/// the index's leading field carries the tag, and `tagForSort` tags the
/// `AND` and the `ELEM_MATCH_OBJECT` above it (measured 8.2.11: 4331 for
/// `{a: {$lt: 50}, d: {$elemMatch: {e: {$lt: 1}, f: null}}}` read from
/// `d.e_1`).
fn elem_match_object(path: &str, inner: &Document, tag: Option<&IndexCopy>) -> Option<TreeNode> {
    let preds = match inner.get_array("$and") {
        Ok(list) if inner.len() == 1 => list
            .iter()
            .map(|b| b.as_document().cloned())
            .collect::<Option<Vec<_>>>()?,
        _ => inner
            .iter()
            .map(|(k, v)| bson::doc! { k: v.clone() })
            .collect(),
    };
    let child = match preds.as_slice() {
        [] => return None,
        [one] => clause_node(one, tag)?,
        _ => {
            let leading = tag.and_then(|ix| ix.key.keys().next());
            let mut nodes = Vec::with_capacity(preds.len());
            let mut tagged = false;
            for p in &preds {
                let on_leading = !tagged
                    && p.keys()
                        .next()
                        .is_some_and(|f| leading == Some(&format!("{path}.{f}")));
                tagged |= on_leading;
                nodes.push(clause_node(p, if on_leading { tag } else { None })?);
            }
            if tag.is_some() && !tagged {
                return None;
            }
            sort_tagged(TreeNode {
                entry: None,
                children: nodes,
                ..Default::default()
            })
        }
    };
    Some(sort_tagged(TreeNode {
        entry: None,
        children: vec![child],
        ..Default::default()
    }))
}

/// An `$or` whose branches' predicates are tagged with the index the plan
/// assigned them to; the `OR` takes the lowest-numbered.
fn or_node(clause: &Document, branches: &[(IndexCopy, BTreeSet<usize>)]) -> Option<TreeNode> {
    let list = clause.get_array("$or").ok()?;
    if clause.len() != 1 || list.len() != branches.len() {
        return None;
    }
    let mut children = Vec::with_capacity(list.len());
    for (b, (ix, tagged)) in list.iter().zip(branches) {
        // A branch of several predicates is an `AND` over them, those
        // assigned to the index tagged; `tagForSort` tags the `AND`.
        let preds = super::plan::clauses(b.as_document()?);
        let mut nodes = Vec::with_capacity(preds.len());
        for (i, p) in preds.iter().enumerate() {
            let tag = tagged.contains(&i).then_some(ix);
            nodes.push(clause_node(p, tag)?);
        }
        if nodes.len() == 1 {
            children.extend(nodes);
        } else {
            children.push(sort_tagged(TreeNode {
                entry: None,
                children: nodes,
                ..Default::default()
            }));
        }
    }
    Some(sort_tagged(TreeNode {
        entry: None,
        children,
        ..Default::default()
    }))
}

/// The `route` of a pushed-down predicate's destination: one step, to the
/// branch of the `OR` beside it (measured 8.2.11: 9729 for `{$or: [{a: 3},
/// {b: 5}], c: {$lt: 3}}` over `a_1`, `b_1`, `a_1_c_1` and `b_1_c_1` on
/// macOS arm64, `c` pushed into both branches).
const ROUTE: usize = 1;

/// `tagForSort` for one internal node whose children are tagged already:
/// it takes the tag of its lowest-numbered index.
fn sort_tagged(mut node: TreeNode) -> TreeNode {
    node.entry = node
        .children
        .iter()
        .filter_map(|c| c.entry.as_ref())
        .min_by_key(|e| e.number)
        .cloned();
    node
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The whole entry, its `DebugInfo` included.
    fn whole(
        l: &Layout,
        created: &Document,
        creation: &[Document],
        tree: &TreeNode,
    ) -> Option<u64> {
        let candidates: Option<Vec<u64>> = creation.iter().map(|c| candidate(l, c)).collect();
        Some(estimate(l, tree)? + debug_info(l, created, &candidates?)?)
    }

    use bson::doc;

    fn ixscan(name: &str, key: Document, bounds: Document) -> Document {
        let paths: Document = key
            .keys()
            .map(|k| (k.clone(), Bson::Array(vec![])))
            .collect();
        doc! {
            "stage": "IXSCAN",
            "keyPattern": key,
            "indexName": name,
            "multiKeyPaths": paths,
            "indexBounds": bounds,
        }
    }

    fn fetch(filter: Option<Document>, input: Document) -> Document {
        let mut d = doc! { "stage": "FETCH" };
        if let Some(f) = filter {
            d.insert("filter", f);
        }
        d.insert("inputStage", input);
        d
    }

    /// A branch whose first predicate alone is its index's.
    fn first() -> BTreeSet<usize> {
        BTreeSet::from([0])
    }

    fn a_1(name: &str) -> IndexCopy {
        IndexCopy {
            name: name.into(),
            key: doc! { "a": 1 },
            multikey: vec![0],
            number: 1,
        }
    }

    /// `{a: {$lt: 5}, b: {$lt: 90}}` over `a_1` and `b_1`, two candidates.
    fn base(l: &Layout, name: &str) -> u64 {
        let created = doc! {
            "query": { "a": { "$lt": 5 }, "b": { "$lt": 90 } },
            "sort": {},
            "projection": {},
        };
        let creation = vec![
            doc! { "executionStages": fetch(
                Some(doc! { "b": { "$lt": 90 } }),
                ixscan(name, doc! { "a": 1 }, doc! { "a": ["[-inf, 5)"] }),
            ) },
            doc! { "executionStages": fetch(
                Some(doc! { "a": { "$lt": 5 } }),
                ixscan("b_1", doc! { "b": 1 }, doc! { "b": ["[-inf, 90)"] }),
            ) },
        ];
        let canonical = doc! { "$and": [
            { "a": { "$lt": 5 } }, { "b": { "$lt": 90 } },
        ] };
        let clauses = vec![doc! { "a": { "$lt": 5 } }, doc! { "b": { "$lt": 90 } }];
        let tags = [ClauseTag::One(a_1(name)), ClauseTag::None];
        let tree = tagged_tree(&canonical, &clauses, &tags).unwrap();
        whole(l, &created, &creation, &tree).unwrap()
    }

    #[test]
    fn mongods_figures_on_macos_arm64() {
        // mongod 8.2.11, macOS arm64 (2026-11-08): 3040, and the winning
        // index renamed to 22, 23, 24, 32 and 40 characters.
        assert_eq!(base(&LIBCXX_ARM64, "a_1"), 3040);
        assert_eq!(base(&LIBCXX_ARM64, &"x".repeat(22)), 3040);
        assert_eq!(base(&LIBCXX_ARM64, &"x".repeat(23)), 3046);
        assert_eq!(base(&LIBCXX_ARM64, &"x".repeat(24)), 3067);
        assert_eq!(base(&LIBCXX_ARM64, &"x".repeat(32)), 3091);
        assert_eq!(base(&LIBCXX_ARM64, &"x".repeat(40)), 3115);
    }

    #[test]
    fn mongods_figures_on_linux_x86_64() {
        // mongod 8.2.11, Linux x86_64 (2026-11-30): 3096, and the winning
        // index renamed, either side of the 15 inline characters.
        let figure = |n| base(&LIBSTDCXX_X86_64, &"x".repeat(n));
        assert_eq!(
            [3, 15, 16, 17, 22, 24, 40, 70].map(figure),
            [3096, 3096, 3099, 3102, 3117, 3123, 3171, 3261]
        );
    }

    #[test]
    fn an_msvc_string_rounds_its_capacity_up_to_sixteen() {
        // mongod 8.2.11 for Windows (2026-12-17): four copies of an index
        // name in one entry, 4730 bytes at 1 and 15 characters, 4794 from
        // 16 to 31, 4858 from 32 to 47, 4922 at 48.
        let cap = MSVC_X86_64.string_capacity;
        let entry = |n| 4730 + 4 * (cap(n) - 15);
        assert_eq!(
            [1, 15, 16, 31, 32, 47, 48].map(entry),
            [4730, 4730, 4794, 4794, 4858, 4858, 4922]
        );
    }

    #[test]
    fn a_single_predicate_is_the_tree_root() {
        // mongod 8.2.11: `{a: {$lt: 5}}` over `a_1` and `a_1_c_1`, 2483.
        let created = doc! { "query": { "a": { "$lt": 5 } }, "sort": {}, "projection": {} };
        let creation = vec![
            doc! { "executionStages": fetch(None, ixscan("a_1", doc! { "a": 1 }, doc! { "a": ["[-inf, 5)"] })) },
            doc! { "executionStages": fetch(None, ixscan(
                "a_1_c_1",
                doc! { "a": 1, "c": 1 },
                doc! { "a": ["[-inf, 5)"], "c": ["[MinKey, MaxKey]"] },
            )) },
        ];
        let canonical = doc! { "a": { "$lt": 5 } };
        let clauses = vec![canonical.clone()];
        let tree = tagged_tree(&canonical, &clauses, &[ClauseTag::One(a_1("a_1"))]).unwrap();
        assert_eq!(whole(&LIBCXX_ARM64, &created, &creation, &tree), Some(2483));
        // Linux x86_64: 2513.
        assert_eq!(
            whole(&LIBSTDCXX_X86_64, &created, &creation, &tree),
            Some(2513)
        );
    }

    #[test]
    fn a_not_of_several_predicates_is_a_nor_over_an_and() {
        // `{a: {$not: {$gt: 1, $lt: 5}}}` in canonical form.
        let clause = doc! { "$nor": [{ "$and": [{ "a": { "$lt": 5 } }, { "a": { "$gt": 1 } }] }] };
        let tree = tagged_tree(&clause, std::slice::from_ref(&clause), &[]).unwrap();
        assert!(tree.entry.is_none());
        assert_eq!(tree.children.len(), 1);
        let and = &tree.children[0];
        assert_eq!(and.children.len(), 2);
        assert!(and
            .children
            .iter()
            .all(|c| c.entry.is_none() && c.children.is_empty()));
    }

    #[test]
    fn an_untagged_or_is_a_node_a_branch() {
        let clause = doc! { "$or": [
            { "$and": [{ "a": 1 }, { "$or": [{ "b": 2 }, { "c": 3 }] }] },
            { "d": 4 },
        ] };
        let tree = tagged_tree(&clause, std::slice::from_ref(&clause), &[]).unwrap();
        // OR(AND(a, OR(b, c)), d): seven nodes, and three vectors of two.
        assert_eq!(
            index_tree(&LIBCXX_ARM64, &tree),
            Some(7 * LIBCXX_ARM64.index_tree + 3 * 16)
        );
        assert!(tree.entry.is_none() && tree.children.iter().all(|c| c.entry.is_none()));
    }

    #[test]
    fn trees_it_does_not_build() {
        for clause in [
            doc! { "$or": [{ "a": 1 }, { "$jsonSchema": {} }] },
            doc! { "a": { "$not": { "$gt": 1, "$lt": 5 } } },
            doc! { "$jsonSchema": {} },
        ] {
            assert!(tagged_tree(&clause, std::slice::from_ref(&clause), &[]).is_none());
        }
    }

    #[test]
    fn an_object_elem_match_of_two_predicates_tags_the_indexed_one() {
        // `{d: {$elemMatch: {e: {$lt: 1}, f: null}}}` read from `d.e_1`:
        // `e` carries the tag, and the `AND` and `ELEM_MATCH_OBJECT` too.
        let clause = doc! { "d": { "$elemMatch": { "$and": [
            { "e": { "$lt": 1 } }, { "f": null },
        ] } } };
        let ix = IndexCopy {
            key: doc! { "d.e": 1 },
            ..a_1("d.e_1")
        };
        let tags = [ClauseTag::One(ix)];
        let tree = tagged_tree(&clause, std::slice::from_ref(&clause), &tags).unwrap();
        assert_eq!(tree.entry.as_ref().unwrap().name, "d.e_1");
        let and = &tree.children[0];
        assert_eq!(and.entry.as_ref().unwrap().name, "d.e_1");
        assert_eq!(and.children[0].entry.as_ref().unwrap().name, "d.e_1");
        assert!(and.children[1].entry.is_none());
    }

    #[test]
    fn an_untagged_object_elem_match_of_two_predicates_is_an_and() {
        // `{d: {$elemMatch: {e: {$lt: 2}, f: null}}}`, canonically an
        // `$and` inside: `ELEM_MATCH_OBJECT` -> `AND` -> two predicates.
        let clause = doc! { "d": { "$elemMatch": { "$and": [
            { "e": { "$lt": 2 } }, { "f": null },
        ] } } };
        let tree = tagged_tree(&clause, std::slice::from_ref(&clause), &[]).unwrap();
        assert_eq!(tree.children.len(), 1);
        assert_eq!(tree.children[0].children.len(), 2);
    }

    #[test]
    fn an_object_elem_match_tags_its_predicate_and_itself() {
        // `{d: {$elemMatch: {e: 3}}}` read from `d.e_1`: the
        // `ELEM_MATCH_OBJECT` and its one predicate both carry the tag.
        let clause = doc! { "d": { "$elemMatch": { "e": 3 } } };
        let tags = [ClauseTag::One(a_1("d.e_1"))];
        let tree = tagged_tree(&clause, std::slice::from_ref(&clause), &tags).unwrap();
        assert_eq!(tree.entry.as_ref().unwrap().name, "d.e_1");
        assert_eq!(tree.children.len(), 1);
        assert_eq!(tree.children[0].entry.as_ref().unwrap().name, "d.e_1");
    }

    #[test]
    fn a_tagged_elem_match_holds_the_tag_itself() {
        // `{a: {$elemMatch: {$not: {$gt: 3}}}}` read from the index: the
        // `ELEM_MATCH_VALUE` carries the tag, the `NOT` and `$gt` none.
        let clause = doc! { "a": { "$elemMatch": { "$not": { "$gt": 3 } } } };
        let tags = [ClauseTag::One(a_1("a_1"))];
        let tree = tagged_tree(&clause, std::slice::from_ref(&clause), &tags).unwrap();
        assert_eq!(tree.entry.as_ref().unwrap().name, "a_1");
        let not = &tree.children[0];
        assert!(not.entry.is_none());
        assert!(not.children[0].entry.is_none());
    }

    #[test]
    fn elem_match_and_or_trees() {
        let clauses = [
            doc! { "a": { "$lt": 5 } },
            doc! { "b": { "$elemMatch": { "$gt": 1, "$lt": 90 } } },
        ];
        let canonical = doc! { "$and": clauses.to_vec() };
        let tree = tagged_tree(&canonical, &clauses, &[ClauseTag::One(a_1("a_1"))]).unwrap();
        assert_eq!(tree.children[1].children.len(), 2);
        assert!(tree.children[1].entry.is_none());
        let mut b_1 = a_1("b_1");
        b_1.number = 2;
        let clauses = [
            doc! { "$or": [{ "b": 5 }, { "a": 3 }] },
            doc! { "c": { "$lt": 3 } },
        ];
        let canonical = doc! { "$and": clauses.to_vec() };
        let tags = [
            ClauseTag::Or(vec![(b_1, first()), (a_1("a_1"), first())]),
            ClauseTag::None,
        ];
        let tree = tagged_tree(&canonical, &clauses, &tags).unwrap();
        // `tagForSort`: the lowest-numbered index below, at every level.
        assert_eq!(tree.entry.unwrap().name, "a_1");
        assert_eq!(tree.children[0].entry.as_ref().unwrap().name, "a_1");
    }

    #[test]
    fn an_or_branch_of_several_predicates_is_a_tagged_and() {
        // `{$or: [{a: 3, c: 2}, {b: 5}], c: {$lt: 3}}`, the first branch
        // read from `a_1`: its `AND` holds `a` tagged and `c` untagged.
        let mut b_1 = a_1("b_1");
        b_1.key = doc! { "b": 1 };
        b_1.number = 2;
        let clauses = [
            doc! { "$or": [{ "$and": [{ "a": 3 }, { "c": 2 }] }, { "b": 5 }] },
            doc! { "c": { "$lt": 3 } },
        ];
        let canonical = doc! { "$and": clauses.to_vec() };
        let tags = [
            ClauseTag::Or(vec![(a_1("a_1"), first()), (b_1, first())]),
            ClauseTag::None,
        ];
        let tree = tagged_tree(&canonical, &clauses, &tags).unwrap();
        let and = &tree.children[0].children[0];
        assert_eq!(and.entry.as_ref().unwrap().name, "a_1");
        assert_eq!(and.children[0].entry.as_ref().unwrap().name, "a_1");
        assert!(and.children[1].entry.is_none());
    }

    #[test]
    fn a_pushed_down_predicate_holds_its_destinations() {
        // `{$or: [{a: 3}, {b: 5}], c: {$lt: 3}}` read from `a_1_c_1` and
        // `b_1_c_1`: `c` carries no index of its own, and one `OrPushdown`
        // per branch, each the size of its identifier and its route.
        let mut a_c = a_1("a_1_c_1");
        a_c.key = doc! { "a": 1, "c": 1 };
        let mut b_c = a_1("b_1_c_1");
        b_c.key = doc! { "b": 1, "c": 1 };
        b_c.number = 2;
        let clauses = [
            doc! { "$or": [{ "a": 3 }, { "b": 5 }] },
            doc! { "c": { "$lt": 3 } },
        ];
        let canonical = doc! { "$and": clauses.to_vec() };
        let tags = [
            ClauseTag::Or(vec![(a_c.clone(), first()), (b_c.clone(), first())]),
            ClauseTag::Pushdown(vec![a_c, b_c]),
        ];
        let tree = tagged_tree(&canonical, &clauses, &tags).unwrap();
        let c = &tree.children[1];
        assert!(c.entry.is_none());
        assert_eq!(c.or_pushdowns.len(), 2);
        let plain = TreeNode::default();
        let with = TreeNode {
            or_pushdowns: c.or_pushdowns[..1].to_vec(),
            ..Default::default()
        };
        // 8 of route, two string capacities of 22, the 112-byte object.
        assert_eq!(
            index_tree(&LIBCXX_ARM64, &with).unwrap() - index_tree(&LIBCXX_ARM64, &plain).unwrap(),
            8 + 22 + 22 + 112
        );
    }

    #[test]
    fn string_capacity() {
        let cap = LIBCXX_ARM64.string_capacity;
        assert_eq!(
            [0, 22, 23, 24, 31, 32, 39, 40].map(cap),
            [22, 22, 24, 31, 31, 39, 39, 47]
        );
    }

    /// Every predicate of a branch its index was assigned carries the tag,
    /// and one it was not (a multikey field's second) does not.
    #[test]
    fn a_branch_tags_each_predicate_its_index_was_assigned() {
        let or = doc! { "$or": [
            { "$and": [{ "a": { "$gt": 3 } }, { "a": { "$lt": 5 } }] },
            { "$and": [{ "a": { "$gt": 7 } }, { "a": { "$lt": 9 } }] },
        ] };
        let branches = vec![(a_1("a_1"), BTreeSet::from([0, 1])), (a_1("a_1"), first())];
        let tree = or_node(&or, &branches).unwrap();
        let tagged = |branch: &TreeNode| -> Vec<bool> {
            branch.children.iter().map(|c| c.entry.is_some()).collect()
        };
        assert_eq!(tagged(&tree.children[0]), [true, true]);
        assert_eq!(tagged(&tree.children[1]), [true, false]);
    }
}
