### EXPLAIN prices a GROUP BY over an indexed table

`secantusd-pg` now prices a HashAggregate over a table that has an index,
as PostgreSQL 15 does. It weighs the hash against a GroupAggregate over
each index scan already in the keys' order, and draws the scan as the
cheapest path its WHERE allows.

#### Fixed

- `explain select t, count(*) from p1 group by t` over an indexed text
  column, or a GROUP BY over any table with an index (a primary key
  included), printed its HashAggregate and scan at `cost=0.00..0.00`.
  They are now priced, with the hash compared against the GroupAggregate
  over the index in the keys' order (`add_paths_to_grouping_rel`).
- A filtered GROUP BY over an indexed table drew its scan as the index
  the storage reads by. Where most rows pass the WHERE, PostgreSQL's
  cheapest path is the Seq Scan with a Filter, and that is now drawn.
- Fixes RP-1503 (`tests/backlog/test_rp_found_rp1070.py::test_explain_prices_a_group_by_of_indexed_text`).
- Fixes RP-1543 (`tests/backlog/test_rp_explain_costs.py::test_plan[a group by over an indexed table is priced]`).
- Fixes RP-1825 (`tests/backlog/test_rp_found_rp1503.py::test_a_filtered_group_by_reads_the_cheapest_path`).
  Files RP-1826 (a key beside the primary key is kept in the Group Key),
  RP-1827 (a GroupAggregate over an ordered index range is drawn as a
  HashAggregate) and RP-1828 (a GROUP BY whose first key alone leads an
  index is not priced).
