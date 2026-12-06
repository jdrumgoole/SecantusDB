### Rust MongoDB server: a clustered index spec on a clustered collection is the index already there

`createIndexes` on a clustered collection now reads a spec with `clustered: true` as mongod 8.2 does: one whose key is the collection's clustered key is that index, already existing, and is dropped from the request (`note: "all indexes already exist"`, or `"index already exists"` beside indexes it builds); one with a different `v` is 6100908, an `_id` key other than `{_id: 1}`, or the name `_id_` on another key, is 2, and any other key is 6243700. It was refused as an unknown field (197).

#### Fixed

- Fixes RM-858 (tests/backlog/test_rm_index_spec_fidelity.py::test_a_matching_clustered_spec_on_a_clustered_collection_is_a_no_op, tests/backlog/test_rm_index_spec_fidelity.py::test_a_matching_clustered_spec_beside_another_builds_only_the_other)
