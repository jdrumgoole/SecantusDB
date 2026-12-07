### Rust MongoDB server: a `2dsphere` `$near` keeps an inexact predicate on its FETCH

`explain` of `{pts: {$near: ...}, t: {$mod: [2, 0]}}` over
`{t: 1, pts: "2dsphere"}` returned 60 documents where mongod 8.2.11 returns
30: the plan absorbed the `$mod` into the near stage, which has no key
filter on a `2dsphere` ring. It now stays on the FETCH above the stage, as
on mongod; a `2d` ring still rechecks it on its IXSCAN.

#### Fixed

- Fixes RM-1092 (tests/backlog/test_rm_geo_wildcard_plans.py::test_a_sphere_nears_explain_filters_an_inexact_predicate)
