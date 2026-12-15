### A `$lookup` sub-pipeline's cache counts its interrupt checks behind stages that drop or stop

A `pipeline` `$lookup` whose sequential document cache stands behind a
`$skip`, a `$match` or a `$limit`, with a `$limit`, `$skip` or `$match`
behind the correlated stage, now prints `numInterruptChecks` as mongod 8.2.11
does. The stages behind the cache are pulled as mongod's chain pulls them,
and the cache freezes only when the stages ahead of it run dry, so the count
follows how many documents they pass on.

#### Fixed

- `secantus-commands`: the unfrozen-cache model of a `$lookup`'s
  sub-pipeline handled only stages that pass one document for each. It now
  runs the stages behind the cache as a chain (`getNext` and a tick for each,
  a `$skip` taking its count on its first call, a `$limit` that has its count
  asking no more) over the documents the stages ahead pass, so a cache behind
  a `$skip`, a `$match` or a `$limit` with a `$limit` behind the correlated
  stage counts 42, 19, 16, 42 and 65 over 40 foreign documents, a `$skip` and
  a `$limit` side by side behind it 42, and a `$replaceWith` of `$$ROOT` that
  opens the pipeline 28 (the optimizer drops it only after placing the
  cache). Fixes RM-1101
  (`tests/backlog/test_rm_1101_aggregate_checks.py::test_a_pipeline_lookup_whose_cache_has_stages_that_drop_or_stop_counts_its_checks`).
- `secantus-commands`: the optimizer's order of a `$limit` a `$sort` takes
  ahead of a `$project` and a `$skip` behind them: the `$skip` moves ahead of
  the `$project` too, as mongod's does until nothing moves. A `$lookup`
  sub-pipeline `[$sort, $project, {$limit: 4}, {$skip: 2}]` counted 9 checks
  where mongod counts 8.
- `secantus-commands`: a `$lookup` sub-pipeline with a `$skip` that takes
  every document a `$limit` ahead of it passes printed a wrong count (18
  where mongod counts 14, 59 where it counts 41); it prints none now, until
  the folding mongod makes of the pair is modelled (RM-1101,
  `tests/backlog/test_rm_1101_aggregate_checks.py::test_a_pipeline_lookup_whose_skip_takes_what_a_limit_passes_counts_its_checks`).
