# Plan: port mongod's `PlanEnumerator` (RM-852)

**Status:** plan, 2026-12-09. No code yet.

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
