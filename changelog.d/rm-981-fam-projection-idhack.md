### A findAndModify of one `_id` with a projection is explained as mongod plans it

The Rust MongoDB server explained `findAndModify` on a single `_id` with
`fields` as an express write; mongod 8.2 plans it as PROJECTION_DEFAULT
over UPDATE (or DELETE) over IDHACK, and the profiler now reads the same.

#### Fixed

- Fixes RM-981 (tests/backlog/test_rm_found_rm917.py::test_an_id_find_and_modify_with_a_projection_is_an_idhack)
