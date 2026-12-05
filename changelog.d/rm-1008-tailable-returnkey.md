### A tailable find heeds `returnKey` and `showRecordId`

A tailable `find` of a capped collection answered with whole documents
whatever it was asked: its reply was built before either option was read,
and the cursor's `getMore`s never knew them. Now, as on mongod 8.2.11,
`returnKey` answers an empty key for each match (the plan is a collection
scan) and `showRecordId` adds each document's `$recordId` after its fields,
in the first batch and in every later one.

#### Fixed

- Fixes RM-1008 (tests/backlog/test_rm_found_rm950.py::test_a_tailable_find_heeds_return_key_and_show_record_id,
  tests/backlog/test_rm_found_rm950.py::test_a_tailable_getmore_heeds_return_key_and_show_record_id)
