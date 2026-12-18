### `explain` of a `$lookup` behind an `$expr`, a merged `$or` or a quoted string, and a collated index's empty-string bounds

The Rust server explains a `$lookup` behind these `$match` stages as the slot-based plan mongod 8.2.11 prints, and a collated index's bounds for `$lt: ""` and `$lte: ""` start at the empty collation key.

#### Fixed

- A `$lookup` behind a `$match` of an `$expr` comparing a top-level field to a number or string (`$eq`, `$ne`, `$gt`, `$gte`, `$lt`, `$lte`; under a collation too), behind an `$or` of one field's equalities (which the optimizer merges into an `$in`) or behind a string holding a quote or a backslash, was explained as a classic `$cursor` and `$lookup`. The collection scan's filter is the `$expr` alone, without its `$_internalExpr*` twin.
- A collated index's bounds for `{s: {$lt: ""}}` were empty and `{s: {$lte: ""}}` was the one point `[CollationKey(0x01), CollationKey(0x01)]`; mongod scans from the string bracket's start, `[CollationKey(0x), CollationKey(0x01))` and `[CollationKey(0x), CollationKey(0x01)]`. The start of that bracket is now an end of its own that orders below the empty string's key, so `{$gt: "", $lt: "a"}` starts at `0x01` as mongod's does.
- Fixes RM-10071 (`tests/backlog/test_rm_1087_collated_lookup.py::test_a_collated_index_bounds_the_empty_string_as_the_empty_collation_key`) and RM-10072 (`tests/backlog/test_rm_1087_collated_lookup.py::test_a_lookup_behind_an_expr_or_merged_or_quoted_match_is_explained_as_sbe`).
- Closes part of RM-10073: a `$lookup` behind an index seek and a `$sort` on another or a dotted key is built (`test_a_lookup_behind_an_index_seek_and_a_sort_is_explained_as_sbe`); the collated-index sort rule it still lacks is the item's remainder. Files RM-10083 (an `$expr` comparison of a string does not bound a collated index).
