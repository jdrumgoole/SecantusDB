### Rust MongoDB server: a regex's options compare as the text they are

A regex compared equal to another with the same options in another order or
repeated, so `{s: {$regex: "ab", $options: "mi"}}` matched a stored `/ab/im`.
mongod 8.2.11 compares the option string as written, in equality, `$addToSet`
membership and the BSON sort order; so does this server now. An index entry
for a regex whose options were not written in sorted order now keys on them
as written.

#### Fixed

- Fixes RM-929 (tests/backlog/test_rm_found_2026_11_30_rm071_regex.py::test_a_regex_equals_only_one_with_its_options_as_written)
