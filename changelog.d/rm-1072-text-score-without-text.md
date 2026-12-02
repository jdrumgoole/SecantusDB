### A pipeline reading the text score with no `$text` is refused as it parses

The Rust MongoDB server now refuses an aggregation that reads `{$meta:
"textScore"}` with no `$text` query when it parses the pipeline, as mongod
8.2.11 does: over an empty collection, and under `explain`, which had
answered a plan.

#### Fixed

- `aggregate` and its `explain` answer 40218 (query requires text score
  metadata, but it is not available) for a `$project`, `$addFields` or
  `$sort` that reads the text score with no `$text` `$match`; a `$sort`
  behind only `$match` stages carries mongod's query-system prefix.

Fixes RM-1072 (tests/backlog/test_rm_found_rm920.py::test_explain_refuses_text_score_without_text,
tests/backlog/test_rm_found_rm920.py::test_text_score_without_text_is_refused_over_no_documents)
