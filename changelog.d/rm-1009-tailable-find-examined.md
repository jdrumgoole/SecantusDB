### A tailable find's profile entry counts what it examined

The Rust MongoDB server's profile and slow-query entry for a tailable
`find` of a capped collection now carries `keysExamined` and
`docsExamined`, counted from its plan's scan as mongod 8.2 counts them.

#### Fixed

- A tailable find's profile entry had no `keysExamined` or
  `docsExamined`; it now has them (0 and 5 for a scan of five documents).
  What each `getMore` of the cursor examines is not yet counted.

Fixes RM-1009 (tests/backlog/test_rm_found_rm950.py::test_a_tailable_find_is_profiled_with_what_it_examined)
