### `collMod` checks its options in mongod's order

On a time-series collection the Rust MongoDB server now looks up the index a
`collMod` names, and refuses a conversion to unique or a `prepareUnique`,
before it refuses `validator` or a bad `expireAfterSeconds`; on a view,
`expireAfterSeconds` is refused as an option no view takes, as mongod 8.2.11
does.

#### Fixed

Fixes RM-998 (tests/backlog/test_rm_found_rm905.py::test_collmod_checks_its_options_in_mongods_order)
