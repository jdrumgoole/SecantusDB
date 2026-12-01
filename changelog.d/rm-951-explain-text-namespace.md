### Rust MongoDB server: a `$text` refusal names the right collection

A `$text` query needs a text index, which this server does not build, and is
refused. The refusal now matches mongod 8.2.11's, explained or not.

#### Fixed

- Explain of a `$text` read named an internal collection,
  `explain.dry.run`. It now names the one the command reads, or none when
  it exists. A tailable `$text` find of a view or a time-series collection
  is 27, not 168. Fixes RM-951
  (tests/backlog/test_rm_found_rm823.py::test_explain_of_a_text_find_names_its_own_collection).
- A `$text` read of a view or a time-series collection: `find` and
  `distinct` name it as missing; `count` and `aggregate` are refused over
  what it resolves to (27, or 17313 behind other stages). A time-series
  `delete` or removing `findAndModify` is 2. Fixes RM-1013
  (tests/backlog/test_rm_found_rm951.py::test_a_text_command_of_a_resolved_namespace_is_refused_as_mongods).
- Explain of a `$text` `count`, `update`, `delete` or `findAndModify`
  answered a plan; it is refused. Fixes RM-1014
  (tests/backlog/test_rm_found_rm951.py::test_explain_of_a_text_count_or_write_is_refused).
- A `find` with several faults reports the one mongod does: its `$natural`
  hint, then `let`, filter, projection and sort. Explain of a `count`
  checks its `$natural` hint. Fixes RM-1015
  (tests/backlog/test_rm_found_rm951.py::test_a_find_is_parsed_in_mongods_order).
