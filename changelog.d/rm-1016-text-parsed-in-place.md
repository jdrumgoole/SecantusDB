### Rust MongoDB server: a `$text` is parsed where it stands in the filter

A filter holding `$text` is now parsed as mongod parses it: in order, stopping at the `$text`.

#### Fixed

- The `$text` argument is checked before the search for a text index: no `$search` is 4 "Missing expected field "$search"", an argument that is not an object is 2 "$text expects an object", an option of the wrong type is 14, and a field it does not know is 2 "extra fields in $text". Each of these used to answer 27.
- A fault after the `$text` (an unknown operator, a bad `$expr`) is no longer reported ahead of its 27, and neither is "index hint not allowed with $natural sort order". A fault ahead of the `$text` is still reported first.
- A `count` with a `$text` and a hint, of a view, a time-series collection or no collection, is refused with 2 "text and hint not allowed in same query". The explain of one over a view still answers 27.

Fixes RM-1016 (tests/backlog/test_rm_found_rm951.py::test_a_text_expression_is_parsed_in_its_place, tests/backlog/test_rm_found_rm951.py::test_a_text_argument_is_parsed_as_mongods)
