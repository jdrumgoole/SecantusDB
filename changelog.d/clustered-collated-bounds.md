### A clustered read under another collation is bounded, and sorted, as mongod does it

A string `_id` under a collation the clustered collection does not have was
a scan of the whole collection. It now reads the strings alone, as `mongod`
8.2.11 does, for every command.

#### Fixed

- Under a collation that is not the collection's, an `_id` comparison to a
  value holding a string, at any depth, is a `CLUSTERED_IXSCAN` of that
  value's type; a document or array without one keeps its exact bounds. An
  `$in` spans what its members bound.
- A sort on `_id` under such a collation came back in the table's order
  (`B`, `a`, `b`), with no `SORT` in the plan, even with no filter. It is
  now sorted by the collation unless an `_id` bound no collation orders
  limits the scan, which is when `mongod` relies on the scan's order.
- `$gt`, `$gte`, `$lt` and `$lte` of an array bound a clustered scan, with
  or without a collation.
- Fixes RM-915 (`tests/backlog/test_rm_816_found.py::test_a_collated_string_id_bounds_the_clustered_scan`,
  `tests/mongod_live/test_clustered_collated_scans.py`).
