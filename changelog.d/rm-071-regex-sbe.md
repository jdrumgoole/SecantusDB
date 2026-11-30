### An aggregate behind a `$regex` explains and runs in SBE

The Rust MongoDB server now builds mongod 8.2.11's slot-based filter for a
`$regex`: an equality with the regex itself or a `regexMatch` of its
compiled pattern, on one field or a dotted path and under a `$not` too. An
`$in` or `$nin` of one regex is that regex.

#### Changed

- RM-071 in part (tests/mongod_live/test_sbe_filtered_front_explain.py).

#### Fixed

- A slot-based plan prints the first 160 bytes of a longer string or field
  name, and the first 150 of an `InList` string of 160 or more. Fixes RM-930
  (tests/backlog/test_rm_found_2026_11_30_rm071_regex.py::test_a_long_constant_of_a_slot_program_is_cut).
- `explain`'s `parsedQuery` lists a `$regex` given a regex as its pattern
  and options, leaves out empty options, and lists a `$nin` of one regex as
  its `$not`. Fixes RM-931
  (tests/backlog/test_rm_found_2026_11_30_rm071_regex.py::test_parsed_query_takes_a_regex_apart).
