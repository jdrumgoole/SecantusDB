### Build-cycle plan: first real batch recorded

The build-cycle plan (`tasks/plan-build-cycle-speedup.md`) now records the
first ten-item MongoDB batch run with incremental state kept: every item
landed, a lane grows about 1 GB an item at most (not the ~4 GB seen in
November), nothing was cleared or wiped, and the fast gate's longest step is
now `mongod-live`, which is test execution rather than compiling.

#### Changed

- `tasks/plan-build-cycle-speedup.md`: "First real batch (2026-12-02)" with
  per-item lane sizes and the local gate's step times against `gatepar3`.
