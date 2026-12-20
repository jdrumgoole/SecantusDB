### Rust PG server: an ALTER TABLE skip notice survives a later command's error

`alter table t add column if not exists a ..., add column b <shell type>`
with `a` present now sends PostgreSQL's NOTICE 42701 `column "a" of
relation "t" already exists, skipping` before the 42704 error, as
PostgreSQL's command-by-command execution does. Planner notices now carry
their own SQLSTATE.

#### Fixed

Fixes RP-1872 (tests/backlog/test_rp_found_rp1380.py::test_later_command_keeps_an_earlier_skip_notice)
