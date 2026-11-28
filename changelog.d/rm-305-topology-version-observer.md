### The Rust MongoDB server's startup log starts the TopologyVersionObserver

The startup log now carries mongod 8.2.11's `Starting the
TopologyVersionObserver` (40440) on `initandlisten` and `Started
TopologyVersionObserver` (40445) on the `TopologyVersionObserver` thread,
right after the flow-control line, as mongod writes them on a restart.

#### Fixed

- Startup writes mongod's two TopologyVersionObserver lines (RM-305 in part).

Fixes RM-305 in part (tests/backlog/test_rm_001_028.py::test_startup_reports_the_topology_version_observer_after_flow_control)
