### `dropDatabase` on `config` in a session is refused

The Rust MongoDB server no longer drops the `config` database when
`dropDatabase` arrives on a session, as every driver sends it: it answers
40528 "Direct writes against config.transactions cannot be performed using a
transaction or on a session.", as mongod 8.2.11 does.

#### Fixed

Fixes RM-1076 (tests/backlog/test_rm_found_2026_12_01_rm418.py::test_drop_database_config_in_a_session_is_refused)
