### Rust MongoDB server: an explained update of a time-series collection is refused

`explain` of an `update` of a time-series collection now answers mongod's 72
(a non-multi update, or a multi update with no `metaField`) as the update
itself does, instead of explaining a plan.

#### Fixed

- Fixes RM-1017 (tests/backlog/test_rm_found_rm951.py::test_explain_of_a_time_series_update_is_refused)
