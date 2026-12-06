### Rust MongoDB server: `explain` of a `$near` applies every predicate its plan absorbs

`explain` of a `$near` over a `2dsphere` index now scans the bounds the
planner built for the index's other fields. It read them from the query
instead, declined some (`$eq` beside `$gt`, `$ne`, two clauses of an
`$and`, an equality to a document), and then reported every document as
returned: 60 where mongod 8.2.11 reports 30, 15, 30 or 0. A multikey
field's second predicate now stays on the FETCH, as mongod keeps it.

#### Fixed

- Fixes RM-1056 (tests/backlog/test_rm_geo_wildcard_plans.py::test_a_sphere_nears_explain_applies_every_predicate_it_absorbs)
