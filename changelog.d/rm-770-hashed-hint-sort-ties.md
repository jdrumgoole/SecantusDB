### A sort hinted to a hashed index leaves equal documents where mongod does

A `find` sorted on the field of a hashed index it is hinted to now hands the
documents to its sort in the index's order, as mongod 8.2 does, so documents
that compare equal (a missing field and a null, two NaNs) come back in
mongod's order.

#### Fixed

- The store declined a hinted hashed index's matched set, so the sort ran
  over the documents in the order the store read them. The matched set is
  now read unhinted (a hashed index that is neither sparse nor partial holds
  every document) and the plan's scan orders it.

Fixes RM-770 (tests/backlog/test_rm_found_rm732.py::test_a_sort_by_a_hashed_field_leaves_ties_as_mongods_sorter_does)
