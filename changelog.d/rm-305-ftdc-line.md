### Startup writes mongod's FTDC line

The Rust MongoDB server now writes `Initializing full-time diagnostic data
capture` (20625) on `initandlisten`, after the flow-control line and naming
`<dbpath>/diagnostic.data`, as mongod 8.2.11 does.

#### Fixed

- The startup log lacked FTDC's initialization line.

Fixes RM-305 in part (tests/backlog/test_rm_001_028.py::test_startup_initializes_ftdc_between_flow_control_and_the_observer)
