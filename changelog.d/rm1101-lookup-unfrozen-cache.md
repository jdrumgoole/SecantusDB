### Interrupt-check counts for a `$lookup` whose limit leaves its cache unfrozen

`numInterruptChecks` now prints `mongod` 8.2.11's count for a `$lookup` whose sub-pipeline has a `$limit` behind its first correlated stage that takes its count before the source runs dry, which printed none.

#### Fixed

- The sub-pipeline's sequential document cache is frozen only when its source answers the end (`DocumentSourceSequentialDocumentCache::doGetNext`), and a `$limit` that has its count answers the end without asking again, so the cache never freezes and each local document runs every stage again. The stages ahead of the cache ask the cursor stage for only as many documents as the limit takes (a refill, a lock grant and a check, for each buffer of 32, 64, ... past the first), and the cache and every stage behind it are asked for each of them: a run is `(stages + 2) * limit + 1` calls of the one checker, plus one for each stage behind the limit. A limit of 5 over 30 local documents counts 101 (this server's earlier model counted the cache stage once and gave 100), a limit of 40 over a 40-document source 172 (it gave 133).

#### Still open

- A union's `$match` with no mixed-schema guard beside a `$project`, a multi-key time-series `$top` and a grouped transaction that needs a `getMore` still print none; the backlog records what each costs on `mongod` and how far each was traced.

Partly fixes RM-1101 (`tests/backlog/test_rm_1101_aggregate_checks.py::test_a_pipeline_lookup_whose_cache_never_freezes_counts_its_interrupt_checks`).
