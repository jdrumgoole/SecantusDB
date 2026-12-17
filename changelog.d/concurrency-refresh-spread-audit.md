### `invoke concurrency-refresh` audits run spread before drawing graphs

A refresh poisoned by another process's load part-way through the run used to
reach the website and docs, because the median of three runs does not protect
against a whole degraded pass.

#### Fixed

- `invoke concurrency-refresh` now runs `bench.concurrency_audit` between the
  measurement and the chart step: any server/writer-count cell whose runs
  spread more than 2.5x fails the task and no graph is rewritten. Fixes RM-017
  (tests/test_concurrency_audit.py).
