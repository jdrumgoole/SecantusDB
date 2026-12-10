# Plan: port mongod's `PlanEnumerator` (RM-852)

**Status (2026-12-09, end of the first session):** slices 0, 2 and 6 (for a
contained `$or`) are done; 1, 3, 4 and 5 are partly or not done, each below.
The source was read at r8.2.11 and the plan corrected in "Corrections from
the source". The code is `crates/secantus-commands/src/explain/enumerator.rs`.

**Decided (Joe, 2026-12-09):** port mongod's `PlanEnumerator`
(`$or` enumeration and index intersection) as one planner project, rather
than patch `or_variants`. This also unblocks RM-1102 (the per-plan
interrupt-check count of a `find` with more than one candidate plan, split
from RM-360): mongod checks once per index scan of every plan the
enumerator builds, so the count is only faithful once the plan list is.

Read the `rust-mongodb-explain` skill before any slice: the router, the
planner, the plan cache and the document order are one machine, and the
sweeps `tools/probes/explain_commands.py` and `tools/probes/find_order.py`
are the regression net.

## Corrections from the source (r8.2.11, read 2026-12-09)

The files are `src/mongo/db/query/plan_enumerator/{plan_enumerator,
enumerator_memo,memo_prune}.{h,cpp}`, `query_planner.cpp` (the `getNext`
loop), `index_tag.cpp` (OR pushdown). Where the plan above was wrong:

- **The oracle is mongod's own log.** `setParameter logComponentVerbosity
  {query: {verbosity: 5}}` makes it log `Enumerator: memo just before
  moving` (every node's choices and counters), `About to build solntree
  from tagged tree` and `Planner: adding solution` for each state, and
  `plan enumerator exceeded threshold for OR enumerations`. Every claim
  below was checked against it; `tests::the_memo_mongod_logged_for_an_or_of_
  two_branches` is that dump.
- **Choice order is a `std::map` over `IndexID`** (the position in the
  relevant-index list, catalog order), not an `unordered_map`. Only the
  outside predicates (`unordered_map` keyed by `MatchExpression*`) have a
  pointer-hash order, which no test can pin; the port takes tree order.
- **`enumerateAndIntersect` takes pairs only**, and `_intersectLimit` (3) is
  a cap on the choices that function adds (it stops once more than three are
  there, so up to four), not a bound on triples. It has a slip: it reads
  `firstIndex = (*_indices)[secondIt->first]`, so the two key patterns always
  compare equal and `it1` is always `secondIt` (choice `[b_1, a_1]` for the
  pair `(a_1, b_1)`). The port reproduces it.
- **Intersection is on by default** (`internalQueryPlannerEnableIndexIntersection`
  true), **hash intersection is off**: an `AND_SORTED` over scans whose keys
  are not all points is not built (`buildIndexedDataAccess` returns null and
  `QueryPlanner::plan` `continue`s). That is why `{$or: [{a: 3, b: 1}, {b:
  5}], c: {$lt: 3}}` lists eight plans, not ten: the odometer visits ten
  states, three are such intersections. The enumerator keeps their slots.
- **The OR cap counts states**: `LockstepOrAssignment::totalEnumerated >= 10`,
  one per `nextMemo` call, so ten states is the most an `$or` yields; the
  old `or_lockstep_order` plus a cap of ten was the same walk, now one code
  path (`enumerator::lockstep_order`).
- **Index pruning exists** (`memo_prune.cpp`, `pruneMemoOfDupIndexes`) but
  `internalQueryPlannerEnableIndexPruning` defaults to **false** in 8.2.11;
  not ported, and `explain` prints `prunedSimilarIndexes: false`.
- **Outside predicates join only an index the node already has a
  predicate for** (`idxToFirst.find(index) != end || idxToNotFirst...`), and
  a choice made only of outside predicates is not output. `getNext` also
  hands the tree to `tagForSort`, `cacheDataFromTaggedTree` and
  `resolveOrPushdowns` (a pushed predicate is trimmed from the top only when
  every branch took it): the plan-cache slice reads those too.
- The "children in canonical order, the leaf before the AND" remark has no
  effect on the walk: branches advance in the order of the `$or`'s children;
  the tag sort happens after, and only orders the `OR`'s inputs.

## Done in the first session

- Slice 0: `enumerator.rs`: `and_choices` (`enumerateOneIndex`,
  `enumerateAndIntersect`, `compound`, the multikey assignment rules with and
  without path-level information, `getPossibleFirstAssignments`,
  `alreadyCompounded`) and `Memo` (`OrAssignment`, `LockstepOrAssignment`,
  `ArrayAssignment`, `AndAssignment`; `nextMemo`, `tagMemo`). `$text` /
  `$near` (mandatory predicates) are not ported. The multikey, `$elemMatch`
  and `ArrayAssignment` code is ported and unit-reachable but not yet fed
  from queries: `branch_choices` declines derived (`$elemMatch`) leaves.
- Slice 2: `or_access_as` takes each branch's choice COUNT from the
  enumerator (`branch_choices`) and maps a choice to the planner's own
  access (`choice_access`); a choice whose intersection is not buildable
  drops its plan. RM-852 closed (`tests/backlog/test_rm_found_2026_11_28_
  rm826.py`, `tests/mongod_live/test_plan_enumerator.py`).
- Slice 6, contained `$or`s and leaves: `plan::enumerated_scans` walks the
  whole memo and counts one check per scan of every plan (the unbuildable
  intersections included, an `OR` stopping at its first branch it cannot
  build). mongod: total = scans + 4 for `find`; it matched six shapes.
  RM-1102 stays open for the rest (rooted `$or`, sort, hint, ...).

## Second session (2026-12-09)

Done: RM-1105 (both shapes: `choice_access` honours `buildable`, an outside
clause on a multikey branch field is rechecked above the `OR`); the root
`AND`'s pairs are filtered through the enumerator's buildable pairs
(`retain_enumerated_intersections`, a step of slice 1/4: the planner still
generates the candidates, the enumerator vetoes); RM-1102's rooted `$or`
(`rooted_or_scans`: branch scans + composed scans, 450 random shapes match
mongod) and a sorted `AND`. Randomised plan-list comparison
(`.scratch/fuzz_plans.py`-style): 9 diffs per 120 shapes before, 0-2 after;
left as RM-1106. Not done, with reasons: slice 3 (`$elemMatch` leaves and
`ArrayAssignment` from queries) and slice 5 (plan cache and trial through the
list) need the same sweep work again as slice 1 and no shape in the fuzz
exercised them; replacing `index_plans`' generation by the enumerator's
(slice 1/4 proper) is a rewrite of the root candidate builder for
no remaining measured difference but RM-1106's.

## What is left

- Slice 1: the root `AND`'s candidate list (`index_plans`: singles, then
  `AND_SORTED` pairs by the planner's own `in_order` / `decided` rules) is
  still not the enumerator's `and_choices`; a randomised comparison
  (`.scratch/fuzz.py`-style: random indexes and `$or` shapes, explain plan
  multisets against mongod) is clean for pure ANDs but leaves two shapes
  with an outside clause on a branch's field (RM-1105).
- Slice 3: feed `$elemMatch` (derived) leaves and multikey `multikeyPaths`
  through `branch_choices`; probe `ArrayAssignment`.
- Slice 4: retire the ad-hoc `AND_SORTED` code in `index_plans` for the root.
- Slice 5: plan cache keys and trial through the enumerator's list.

## The gap, from a probe

mongod 8.2.11 lists eight candidate plans for `{$or: [{a: 3, b: 1}, {b: 5}],
c: {$lt: 3}}` over `a_1`, `b_1`, `a_1_c_1`, `b_1_c_1`, `c_1_a_1`; this server
lists eleven (`or_variants` in
`crates/secantus-commands/src/explain/plan.rs`, RM-826 / RM-851 / RM-899,
offers each branch's every index and combines them in lockstep order up to
`MAX_OR_SOLUTIONS` 10). The measured pairs are in RM-852's text. The rule
that drops pairs is `PlanEnumerator`'s, which this server does not have.

## What mongod does (`src/mongo/db/query/plan_enumerator/`, r8.2.x)

To be re-read from the source in slice 0 (not on this box):

- **Input:** the canonical query's `MatchExpression` tree tagged by
  `QueryPlannerIXSelect` with `RelevantTag`s (first / not-first indexes per
  predicate), and the `IndexEntry` list.
- **`prepMemo`:** builds a memo of `MemoID`-keyed `NodeAssignment`s: an
  `AndAssignment` (for an `AND` or a leaf: the `OneIndexAssignment`s per
  index that can serve the predicates, plus `AndEnumerableState`s for
  intersection), an `OrAssignment` (one sub-`MemoID` per `$or` child) and
  an `ArrayAssignment` (`$elemMatch`). Predicates outside an `$or` are
  routed to every branch ("outside preds") so a compound index may take
  them.
- **`enumerateOneIndex`:** for each index, the set of predicates it can
  cover as a compound prefix (`_compound` assignments with
  `internalQueryPlannerEnableIndexIntersection`-independent single-index
  choices); `enumerateAndIntersect` adds pairs/triples of single-index
  choices for `AND_HASH` / `AND_SORTED`, under
  `internalQueryEnumerationMaxIntersectPerAnd` (3) and the intersection
  enable flag.
- **`nextMemo`:** an odometer over the memo's enumerable nodes. For an `$or`
  node, `OrAssignment` advances its children in `internalQueryEnumerationPreferLockstepOrEnumeration`
  order (this server's `or_lockstep_order` already models the lockstep
  part), capped at `internalQueryEnumerationMaxOrSolutions` (10) per
  `$or`, and the whole enumeration at `internalQueryEnumerationMaxIntersectPerAnd`
  / the planner's `maxIndexedSolutions` (64).
- **Order:** choice order comes from `unordered_map`s keyed by index ids
  (`IndexID`, the position in the `IndexEntry` list): iteration order is
  determined by the id order, not by name. The `$or`'s children are in
  canonical (sorted) order (the leaf `{b: 5}` before the AND, so it
  changes fastest in the odometer).
- Then `QueryPlannerAccess::buildIndexedDataAccess` turns each assignment
  into a solution tree (`OR` / `AND_HASH` / `AND_SORTED` / `FETCH` / `IXSCAN`,
  with the not-covered predicates as filters), `SORT` is added where the
  index does not serve it, and the multi-planner trials them.

## What this server has

`access()` / `candidates()` / `or_access_as()` / `or_variants()` in
`explain/plan.rs`: per-clause `use_index`, a lockstep odometer for `$or` and
`AND_SORTED` only where earlier measurements demanded it. It is a
planner shaped by probes, not by the memo; each new shape that differed
got a patch. The memo port replaces `or_variants` and the AND-side choice
of candidates, keeping the downstream builders (bounds, `explode`,
`merge_branches`, plan cache keys, trial) as they are.

## Slices (each with its own gap test and probe)

0. **Read the source, write the memo's data types.** Correct this section.
   Add `explain/enumerator.rs` with `MemoId`, `NodeAssignment`
   (`And`/`Or`/`Array`), `OneIndexAssignment`, `AndEnumerableState` and the
   `RelevantTag` tagging that `QueryPlannerIXSelect` does (this server's
   `Leaf` / `IndexUse` are the nearest). No behaviour change, unit-tested
   against hand-derived memos for the item's shape.
1. **`prepMemo` + single-index `enumerateOneIndex` for a pure AND.** The
   enumerator's candidate list for an `AND` of leaves equals today's
   `candidates()` on the existing sweeps (`explain_commands.py`,
   `find_order.py`: zero new diffs, or each diff is a bug the probe says
   which side). Gap test: a shape where the single-index choice order
   differs (to be found by the sweep).
2. **`$or` enumeration (`OrAssignment` + lockstep + `_orLimit`).** Replace
   `or_variants`; outside predicates routed per branch. Gap test: RM-852's
   own (8 plans for the item's query; the `(b_1, b_1)` pair present, no
   plan pushing `c` into both branches). Re-run RM-826 / RM-851 / RM-899's
   tests (they stay as regressions).
3. **Compound-index choices (`_compound` prefix assignment, `$elemMatch`
   `ArrayAssignment`).** Gap tests: the `a_1_c_1` / `c_1_a_1` / `b_1_c_1`
   combinations of the item; a multikey `$elemMatch` shape.
4. **Index intersection (`enumerateAndIntersect`: `AND_SORTED`,
   `AND_HASH`).** Under mongod's parameters and per-AND cap. Gap test: a
   plan list that includes an intersection, which `explain` must show
   (`allPlansExecution`) and the multi-planner must trial. Retire the
   ad-hoc `AND_SORTED` candidate code.
5. **Plan cache and trial through the enumerator.** Cache-key shapes, the
   `plan_cache.rs` entries and `multi_planner.rs` trial run on the
   enumerator's list: a cached plan is not re-enumerated (as mongod: no
   interrupt checks for it).
6. **RM-1102: per-plan interrupt-check counting.** Once the list is
   mongod's, count one check per index scan of every enumerated plan
   (mongod: `{x: {$gt: 1}, y: 1}` over `x`, `y`: 8; three indexes: 13) in
   the planner's `planning_checks`
   (`explain/plan.rs`), none for a cached plan. RM-1102's gap test
   (`tests/backlog/test_rm_355_364.py::test_a_find_with_two_candidate_plans_counts_its_interrupt_checks`)
   becomes its regression test. Also `getMore` / subplanned-`$or` cases of
   RM-1101's list.
7. **Close.** Delete RM-852 (and RM-1102), regression tests re-marked,
   changelog fragment naming each, `rust-mongodb-explain` skill updated.

## Risks

- Order and tie-breaking are the whole point and lie in
  `unordered_map` iteration order and index-id order; probe each slice on
  `mongod` 8.2.11 on Linux x86-64 (the exemplar build, per CLAUDE.md
  memory: where macOS differs, Linux is right) before believing a macOS
  order.
- The planner feeds explain, the plan cache and document order: run both
  sweeps and `tests/mongod_live/` explain tests after every slice.
- Size: several days for slices 0-3; slice 4 and 5 add a similar amount.
  Sequence by value: 2 first closes RM-852's visible gap.
