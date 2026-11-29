### A fusion input's `$unionWith` counts its stages in explain

At `executionStats`, the Rust MongoDB server now gives each stage a
`$rankFusion` / `$scoreFusion` input pipeline runs after its `$cursor` in
the `$unionWith` an `nReturned` and `executionTimeMillisEstimate`, and its
window stage the spill counters, as mongod 8.2.11 does.

#### Fixed

- The stages after a fusion input `$unionWith`'s `$cursor` were listed with
  no counts. Their memory figures remain open (RM-830).

Fixes RM-830 in part (tests/backlog/test_rm_found_2026_11_15_rm426.py::test_a_fusion_input_unions_stages_count_as_mongod_does)
