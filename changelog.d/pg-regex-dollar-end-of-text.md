### A `$` in a PostgreSQL WHERE is the end of the text again

The Rust PostgreSQL server reads a regex match in a table's WHERE through
the scan's filter, which the shared core compiles with mongod's PCRE
meaning. There a `$` also matches before a final newline, so `x ~ 'a$'`
found a row holding `E'a\n'`, which PostgreSQL does not: a regex that is not
newline-sensitive reads `$` as the end of the text alone. The same reading
made a foreign key over an unsized `bpchar` column treat a key ending in a
newline as equal to the key without it, in both directions: a child row was
accepted against a parent that did not hold its key, and a parent's delete
was refused for a child that did not reference it.

#### Fixed

- `secantus-pgplan` (`regex_flavour::compile_source`): a regex's
  end-of-text anchors are spelled `\z` (a `$` unless the regex is
  newline-sensitive, and an ARE's `\Z` always), which the `regex` crate and
  the core's PCRE reading both take as the end of the text. A
  newline-sensitive `$` is left as written.
- `secantus-pg` (`insert_key_eq`): the foreign-key lookup over a written
  `bpchar` value ends its pattern in `\z`.

Fixes RP-1235 (tests/backlog/test_rp_found_rp1122.py::test_a_dollar_in_a_where_is_the_end_of_the_text)
Fixes RP-1849 (tests/backlog/test_rp_found_rp1235.py::test_a_bpchar_foreign_key_is_not_found_before_a_newline)
