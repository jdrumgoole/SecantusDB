# pgbench + psql stress/smoke report

- SecantusDB (Rust PostgreSQL server, `secantusd-pg`) 0.1.0-beta.21
- pgbench TPC-B (simple / extended / prepared) + select-only + psql catalog smoke
- generated: 2026-11-30 06:47 UTC

**6/6 lanes clean.** Any error or dropped connection is a bug;
tps figures are smoke-level indicators, not benchmarks.

| lane | status | tps |
|---|---|---|
| init (-i -s 1) | ok | — |
| tpcb -M simple (c=1 t=50) | ok | 83 |
| tpcb -M extended (c=1 t=50) | ok | 64 |
| tpcb -M prepared (c=1 t=50) | ok | 78 |
| select-only (c=4 t=100) | ok | 3373 |
| psql catalog smoke | ok | — |
