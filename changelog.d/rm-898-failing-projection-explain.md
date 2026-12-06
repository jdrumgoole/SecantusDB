### An `executionStats` explain reports a projection that fails

An `executionStats` explain of a `find` whose computed projection fails on a
document now answers as mongod 8.2.11 does: `executionSuccess: false` with
the error's code and message, and the stages' counts up to the document that
failed, in both the classic and the SBE shape.

#### Fixed

- The Rust MongoDB server answered `executionSuccess: true` and ran the plan
  over every document. A classic explain now marks the stage that failed and
  each stage over it `failed: true` and stops working there; an SBE explain
  stops its scan at that document and leaves every stage, and an `nlj`'s
  inner side, unclosed (`closes: 0`, `isEOF: 0`).
  Fixes RM-898 (tests/backlog/test_rm_found_2026_11_10_rm418.py::test_explain_reports_a_projection_that_fails,
  tests/backlog/test_rm_found_2026_11_10_rm418.py::test_explain_of_a_failing_projection_is_mongods)
