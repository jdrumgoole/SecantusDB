### Rust MongoDB server: a new set's log has mongod's initiation lines

A new replica set now logs, on `ReplCoord-0`, the lines mongod 8.2 writes as
`replSetInitiate` runs: the configuration state moving to `ConfigInitiating`
and then `ConfigSteady` (6015317), `replSetInitiate config object parses ok`
(21357) and `Creating replication oplog` (21251) with the oplog's size.

#### Fixed

- Trims RM-305 (tests/backlog/test_rm_305_initiate_lines.py::test_initiating_a_set_writes_mongods_repl_coord_lines); the state-transition lines stay open.
