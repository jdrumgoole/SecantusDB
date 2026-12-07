### The Rust MongoDB server explains and runs an `$elemMatch` filter in SBE

An aggregation whose `$match` is the value form of an `$elemMatch` over
comparisons on one field (`{r: {$elemMatch: {$gt: 3, $lt: 6}}}`, alone,
beside other comparisons, or under `$not`) now explains as mongod 8.2.11
does: `explainVersion` "2" and the slot-based filter
`((isArray(s3) && traverseF(s3, lambda(l3.0) { ... }, false)) ?: false)`,
run by the SBE program. It was explained as a classic plan before.

#### Fixed

- Part of RM-071 (tests/backlog/test_rm_057_084.py::test_explain_of_a_count_behind_an_elem_match_in_sbe); `$sortByCount` and `$bucket` stay open.
