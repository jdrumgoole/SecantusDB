### A replica-set deleteMany through a geo region or an `$in` of regexes keeps what it deleted, and a `$regex` compiles once

A `deleteMany` of an ordinary collection in a replica set, through a
`$geoWithin` over a `2d` / `2dsphere` index or an `$in` holding a regex,
read every match before it deleted one, so a `maxTimeMS` spent there left
the collection untouched where `mongod` 8.2.11 has deleted part of it
(3,490 to 5,020 of 100,000 within 8 ms). It now deletes as the store pages
the index, which is the order `mongod`'s plan removes in.

#### Fixed

- A `deleteMany` through those plans no longer reads every match first to
  learn the order it removes them in: the store's paged read of the one
  index is that order (compared with `mongod`'s change stream over 2d
  `$box` / `$center` / `$polygon`, 2dsphere polygon, multipolygon and
  `$centerSphere` regions and `$in` of regexes over documents holding
  several keys). Fixes RM-390
  (`tests/backlog/test_rm_found_2026_11_10_rm390.py::test_a_delete_of_many_through_a_plan_that_cannot_stream_out_of_time_keeps_what_it_wrote`,
  `tests/mongod_live/test_delete_order_through_geo_and_regex_plans.py`).
- `$regex`, a bare regex, an `$in` of regexes and `$regexMatch` /
  `$regexFind` / `$regexFindAll` compiled their pattern again for every
  document. `mongod` compiles it once, in the parsed match expression; the
  matcher reads the filter afresh per document, so the compiled regex is
  now kept per thread by pattern and flags. 200,000 documents against
  `^s4.*7$` with `i`: 14.3 s before, 35 ms after; the same through an `$in`
  of two regexes, 16.4 s before, 42 ms after (release build of
  `secantus-core`, `crates/secantus-core/tests/regex_compile_bench.rs`).
- Files RM-10045: a `$geoWithin: {$centerSphere}` over a `2d` index selects
  five fewer documents than `mongod`.
