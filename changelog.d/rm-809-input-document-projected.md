### A `$replaceRoot` error names the document mongod's read projected

A `$replaceRoot` / `$replaceWith` whose new root is not a document now names,
as mongod 8.2.11 does, the stored document narrowed to the paths it reads
(`"$x.b"` over `{_id: 1, x: {a: 1, b: 1}}` names `{x: {b: 1}}`), and behind an
earlier `$replaceRoot` the whole root that stage built.

#### Fixed

- The `Input document:` of error 40228 in `aggregate` and `explain` named the
  whole top-level fields of the stored document, and behind an earlier
  `$replaceRoot` only the fields the failing stage read.

Fixes RM-809 (tests/backlog/test_rm_found_2026_11_14_rm536.py::test_a_run_time_error_names_the_document_the_read_projected)
