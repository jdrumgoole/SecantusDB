### A compound wildcard index is planned, read and refused as `mongod` does

`secantusd-mdb` now reads `{y: 1}` through a compound wildcard index `{y: 1,
$**: 1}` as `mongod` 8.2.11 does (a `FETCH` over an `IXSCAN` with `y` bounded
and `$_path` unbounded), and expands the index into one entry per queried
path with its other fields where they were (`{y, $_path, x}`), where it read
the collection for the first and scanned `{$_path, x}` for the second. The
plan lists of a sorted `$or` beside other clauses match `mongod` in two more
shapes.

#### Fixed

- A compound wildcard index on every field (`{y: 1, $**: 1}`) that gives no
  `wildcardProjection` is refused with code 67, as `mongod` refuses it; an
  exclusion projection that leaves a regular field out is refused with
  7246210 (7246209 for a path below it), and one that mixes inclusion and
  exclusion with 7246211.
- A compound wildcard index is read through its entries for the paths the
  query names, through the one that names no path, and not at all when the
  index leads with the wildcard field and the query names none; its scans
  count the keys and seeks `mongod` counts, a document with nothing under the
  wildcard field is read too, and `explain` prints `$_path` as `mongod` does.
- Leaves of one path under a contained `$or` that one scan serves (`{$or:
  [{c: {$gt: 0}}, {c: {$gt: 4}}], d: 3}` sorted by `c` over `c_1_a_1`) no
  longer list a `SORT` of that scan beside the walk that returns the sort.
- An outside range on a multikey field, which one predicate's bounds take and
  the rest is left to a filter, is rechecked above the `OR`, not in a `FETCH`
  of the branch.
- Fixes RM-1111 (`tests/backlog/test_rm_plan_enumerator_leftovers.py::test_a_compound_wildcard_index_serves_its_non_wildcard_prefix`),
  RM-1112 (`...::test_leaves_of_one_path_beside_a_clause_list_no_sort_of_their_merged_scan`)
  and RM-1113 (`...::test_an_outside_range_a_multikey_branch_scan_decides_is_rechecked_above_the_or`).
