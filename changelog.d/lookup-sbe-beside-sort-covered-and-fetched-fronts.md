### A `$lookup` is explained as SBE runs it behind a classic `$sort`, a covered projection and a blocking sort over a fetch

mongod 8.2.11 runs a `$lookup` in the slot-based engine in more shapes than
the Rust MongoDB server explained that way. These now print mongod's plan,
its `executionStats` and its classic stages behind the `$cursor`: a `$sort`
on the joined array (or a path in it) as the first stage after the join, with
the `$skip`, `$match`, `$addFields`, `$unset` or `$group` after it, or a final
`$project` (the scan is projected to what they read); a `$replaceRoot` or
`$replaceWith` after the join; a `$group` then a `$sort` on its groups; a
query in front that an index covers (`PROJECTION_COVERED` under the join), or
sorts with a blocking `SORT` over a `FETCH`; and a `$group` of `$$ROOT` in
front of the join. An `ixscan_generic` now prints its bounds as mongod does:
whole up to 160 characters, and cut to 160 followed by `"...` past that, which
a query of more than 1,000 point intervals needs. The classic `$sort`'s
`totalDataSizeSortedBytesEstimate` counts the joined documents as SBE built
them. The shapes measured and not built (a `$sort` on the joined array under
a `$limit`, a `$sort` behind a streaming stage, a covered projection with
paging) are listed under RM-827 with what each lacks.

#### Fixed

- `explain` of a `$lookup` beside the stages above, at every verbosity. Part
  of RM-827, which stays open for the shapes it lists
  (tests/mongod_live/test_lookup_beside_pushed_stages.py).
