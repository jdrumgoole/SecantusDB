### The Rust MongoDB server's startup log defers the mirroring host list

The startup log now carries mongod 8.2.11's `Defering computation of
targeted mirroring host list since config is uninitialized` (10735900) on
`initandlisten`, right after `Starting the TopologyVersionObserver`, as
mongod writes it on a restart.

#### Fixed

- Startup writes mongod's targeted-mirroring line (RM-305 in part).

Fixes RM-305 in part (tests/backlog/test_rm_001_028.py::test_startup_defers_the_mirroring_host_list_after_the_observer)
