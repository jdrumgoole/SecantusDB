### The Rust MongoDB server explains more `$group`, `$bucket` and sorted `find` shapes as `mongod` 8.2.11's SBE does

`explain` of a `$bucket` or `$group` over an `$add`, `$multiply`, `$subtract`, `$abs`, comparison or `$cond` now comes from one expression compiler (`sbe/gen_expression.rs`) that lowers operands as `mongod`'s visitor does, instead of a case per operator. A `$group` with no accumulator is a `DISTINCT_SCAN` only when every index field before its key is a point. A `find` with a `hint` is planned and explained in SBE, and a blocking sort over the points of an `$in` under a projection is an `smerge` of an `ixseek` per point.

#### Fixed

- A sort over the points of an `$in` is merged only when it is the key fields left after the leading points, as `explodeForSort` does; `{y: 1, x: 1}` over `x_1_y_1` is a `SORT` over one scan.
- Partly fixes RM-071 (`tests/backlog/test_rm_057_084.py::test_explain_of_a_bucket_over_another_expression_in_sbe`) and RM-543 (`tests/backlog/test_rm_found_2026_11_10_rm418.py::test_sbe_sort_over_a_covered_projection_of_several_points_is_mongods`).
