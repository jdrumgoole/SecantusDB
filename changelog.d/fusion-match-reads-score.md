### A `$match` after a fusion reads no score, and one on a field copied from the score finds its documents

Two pipelines over `$rankFusion`, `$scoreFusion` and `$score` answered
differently from mongod 8.2.11.

#### Fixed

- A `$match` whose `$expr` read `{$meta: "score"}` or `"scoreDetails"` behind
  a fusion or a `$score` was answered from the score the fusion had set.
  mongod checks a `$match` against the metadata a query can supply, which has
  no score, and refuses it with 40218, as it does in a `$facet`, a `$lookup`
  and a `$unionWith` too. Fixes RM-10018
  (tests/backlog/test_rm_found_2026_12_14_rm10011.py::test_a_match_reading_the_score_in_an_expr_is_refused_after_a_fusion).
- `[{$score: ...}, {$addFields: {m: {$meta: "score"}}}, {$match: {m: ...}}]`
  returned nothing, and its `explain` overflowed the stack and ended the
  server: the hidden field the score is carried in made `m` look like a
  rename of it, so the optimizer moved the `$match` ahead of the
  `$addFields`. Fixes RM-10019
  (tests/backlog/test_rm_found_2026_12_14_rm10011.py::test_a_match_on_a_field_set_from_the_score_finds_the_documents,
  ::test_a_match_on_a_field_set_from_the_score_explains_where_it_stands).

RM-10011 and RM-10012 are worked and stay open, with what was measured; the
`$minMaxScaler` window function they need is filed as RM-10020.
