### A read of `{$meta: "score"}` no longer counts as a field read in memory figures

A stage that read a document's score (`{$meta: "score"}`, and so a
`$score` normalized by `minMaxScaler`, which mongod desugars into such
reads) cached the hidden field that carries the score as if it were one of
the document's fields. That could double the document's field cache, so a
`$_internalSetWindowFields` behind it reported 128 bytes a document more in
`explain`'s memory figures than mongod 8.2.11. mongod reads metadata and
caches nothing; this server now does the same for every hidden metadata
field.

#### Fixed

- Fixes RM-10030 (tests/backlog/test_rm_found_2026_12_14_rm10011.py::test_a_score_normalized_by_min_max_scaler_counts_the_window_it_runs).
