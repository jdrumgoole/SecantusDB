### Rust MongoDB server: an undefined variable in a pipeline filter is refused where mongod refuses it

A `$expr` naming an undefined `$$variable` in a `$unionWith` pipeline's
`$match` or a `$geoNear` `query` was accepted (or answered a generic
`BadValue`), and in a `$match` the server named a bad argument after it
instead. The variable is now checked as the filter parses, in its place,
and the reply is mongod 8.2.11's 17276 `Use of undefined variable`.

#### Fixed

- Fixes RM-1054 (tests/backlog/test_rm_found_2026_12_01_rm911.py::test_an_undefined_variable_in_a_pipeline_filter_is_refused)
