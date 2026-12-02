### Rust PG server: EXPLAIN prices the Sort of a join ordered by its key

`explain select e.b, k.b from e join k on e.a = k.a order by k.a` printed every
node as `cost=0.00..0.00 rows=0 width=0`. PostgreSQL 15.20 prints `Sort
(cost=94.97..97.47 rows=1000 width=10)` over the Hash Join. The cost model
declined any ORDER BY on a join key, because a merge join can deliver that
order, and it never compared that merge with sorting the cheapest join.

It now does what PostgreSQL's `create_ordered_paths` does. It sorts the join's
cheapest path, finds the cheapest path already in the key's order, and keeps
the cheaper of the two. The paths in key order are the merges over two Sorts
(`hash_join_of_with`) and, over a unique key's index, the cheapest keyed path
of the `JoinRel` that `unique_key_other_paths` builds. That `JoinRel` keeps a
path's order only when the query is ordered by the key
(`truncate_useless_pathkeys`). The Sort is priced when it is cheaper beyond
the 1.01 fuzz. If the cheapest path is itself a merge in the key's order, the
plan is that merge with no Sort above it. This covers the narrow two-table
path and joined rows: inner and LEFT joins, an output alias, an ordinal, a
comma join, and a column beside an expression key. A LEFT join's paths keep
only its preserved side's order, so ordering by the nullable side's key is
always a Sort.

The Sort Key of an inner join ordered by its key now names the column
PostgreSQL shows. `prepare_sort_from_pathkeys` picks the first member of the
key's equivalence class in the target list. So `select * from e join f on e.a
= f.a order by f.a` sorts on `e.a`, and `select k.a, e.a ... order by e.a`
sorts on `k.a`.

#### Fixed

- `secantus-pg`: `narrow_sort_column` and `joined_sort_select` price a join
  key's Sort through `key_order_of`. `narrow_order_merged` drops the Sort over
  a merge that is already in order, and `join_key_sort_member` names the
  Sort Key.

Fixes part of RP-1119 (tests/backlog/test_rp_explain_costs.py::test_plan[an order by a join key over a join prices its sort], and the other `RP-1119:fixed` scenarios).

Fixes part of RP-1615 (tests/backlog/test_rp_explain_costs.py::test_plan[a left join probing the nullable index under a sort]): the Sort over a LEFT join probing its nullable side's primary key, ordered by the preserved key.

Fixes RP-1764 (tests/backlog/test_rp_explain_costs.py::test_plan[an order by a join key sorts on the class member the target list shows first]).

RP-1119 stays open for two cases, both still printed unpriced. The first is
a keyed path that is the plan without being the join's cheapest path
(`k join f ... order by k.a`, a Merge Join in PostgreSQL). The second is a
descending order, whose merges read each input from its other end.
