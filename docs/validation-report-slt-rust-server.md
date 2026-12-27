# sqllogictest conformance report

SecantusDB (Rust PostgreSQL server, `secantusd-pg`) 0.1.0-beta.21 · corpus `gregrahn/sqllogictest` @ `c67f97bf3ca7` · sqllogictest-rs over pgwire · 2026-12-21

**42/60 files pass end-to-end** (18 expected divergences, 0 unexpected failures).

Regenerate with `uv run python -m invoke validate-slt --server rust`.

| lane | file | result | seconds |
|---|---|---|---:|
| postgres | `evidence/in1.test` | pass | 0.01 |
| postgres | `evidence/in2.test` | expected divergence | 0.03 |
| postgres | `evidence/slt_lang_aggfunc.test` | pass | 0.03 |
| postgres | `evidence/slt_lang_createtrigger.test` | pass | 0.03 |
| postgres | `evidence/slt_lang_createview.test` | expected divergence | 0.95 |
| postgres | `evidence/slt_lang_dropindex.test` | pass | 0.03 |
| postgres | `evidence/slt_lang_droptable.test` | pass | 0.04 |
| postgres | `evidence/slt_lang_droptrigger.test` | pass | 0.02 |
| postgres | `evidence/slt_lang_dropview.test` | pass | 0.97 |
| postgres | `evidence/slt_lang_reindex.test` | pass | 0.03 |
| postgres | `evidence/slt_lang_replace.test` | pass | 0.0 |
| postgres | `evidence/slt_lang_update.test` | expected divergence | 0.09 |
| postgres | `index/orderby/10/slt_good_0.test` | pass | 25.14 |
| postgres | `index/between/1/slt_good_0.test` | pass | 104.54 |
| postgres | `index/commute/10/slt_good_0.test` | pass | 35.06 |
| postgres | `index/delete/1/slt_good_0.test` | pass | 65.09 |
| postgres | `index/in/10/slt_good_0.test` | pass | 104.77 |
| postgres | `random/aggregates/slt_good_0.test` | expected divergence | 4.0 |
| postgres | `random/aggregates/slt_good_1.test` | pass | 14.88 |
| postgres | `random/aggregates/slt_good_10.test` | pass | 15.84 |
| postgres | `random/expr/slt_good_0.test` | expected divergence | 6.86 |
| postgres | `random/expr/slt_good_1.test` | pass | 8.76 |
| postgres | `random/expr/slt_good_10.test` | expected divergence | 0.8 |
| postgres | `random/groupby/slt_good_0.test` | expected divergence | 6.86 |
| postgres | `random/groupby/slt_good_1.test` | expected divergence | 0.17 |
| postgres | `random/select/slt_good_0.test` | expected divergence | 10.44 |
| postgres | `random/select/slt_good_1.test` | pass | 15.09 |
| postgres | `select1.test` | pass | 13.84 |
| postgres | `select2.test` | pass | 9.63 |
| postgres | `select3.test` | pass | 38.19 |
| postgres-extended | `evidence/in1.test` | pass | 0.0 |
| postgres-extended | `evidence/in2.test` | expected divergence | 0.1 |
| postgres-extended | `evidence/slt_lang_aggfunc.test` | pass | 0.03 |
| postgres-extended | `evidence/slt_lang_createtrigger.test` | pass | 0.03 |
| postgres-extended | `evidence/slt_lang_createview.test` | expected divergence | 0.93 |
| postgres-extended | `evidence/slt_lang_dropindex.test` | pass | 0.05 |
| postgres-extended | `evidence/slt_lang_droptable.test` | pass | 0.07 |
| postgres-extended | `evidence/slt_lang_droptrigger.test` | pass | 0.04 |
| postgres-extended | `evidence/slt_lang_dropview.test` | pass | 1.04 |
| postgres-extended | `evidence/slt_lang_reindex.test` | pass | 0.03 |
| postgres-extended | `evidence/slt_lang_replace.test` | pass | 0.0 |
| postgres-extended | `evidence/slt_lang_update.test` | expected divergence | 0.08 |
| postgres-extended | `index/orderby/10/slt_good_0.test` | pass | 50.98 |
| postgres-extended | `index/between/1/slt_good_0.test` | pass | 186.16 |
| postgres-extended | `index/commute/10/slt_good_0.test` | pass | 62.8 |
| postgres-extended | `index/delete/1/slt_good_0.test` | pass | 82.11 |
| postgres-extended | `index/in/10/slt_good_0.test` | pass | 200.01 |
| postgres-extended | `random/aggregates/slt_good_0.test` | expected divergence | 9.72 |
| postgres-extended | `random/aggregates/slt_good_1.test` | pass | 36.88 |
| postgres-extended | `random/aggregates/slt_good_10.test` | pass | 37.16 |
| postgres-extended | `random/expr/slt_good_0.test` | expected divergence | 17.53 |
| postgres-extended | `random/expr/slt_good_1.test` | pass | 21.83 |
| postgres-extended | `random/expr/slt_good_10.test` | expected divergence | 2.03 |
| postgres-extended | `random/groupby/slt_good_0.test` | expected divergence | 15.64 |
| postgres-extended | `random/groupby/slt_good_1.test` | expected divergence | 0.33 |
| postgres-extended | `random/select/slt_good_0.test` | expected divergence | 22.02 |
| postgres-extended | `random/select/slt_good_1.test` | pass | 31.45 |
| postgres-extended | `select1.test` | pass | 25.84 |
| postgres-extended | `select2.test` | pass | 17.75 |
| postgres-extended | `select3.test` | pass | 70.42 |

## Expected divergences

- `postgres:evidence/in2.test` — corpus expects SQLite's empty `IN ()`; PostgreSQL rejects it as a syntax error (42601) at line 81
- `postgres:evidence/slt_lang_createview.test` — corpus expects SQLite read-only views; real Postgres auto-updates simple views (DELETE/UPDATE/INSERT on view1 succeed here, as on PG)
- `postgres:evidence/slt_lang_update.test` — corpus expects SQLite to accept `SET x=3, x=4, x=5`; PostgreSQL raises 42601 'multiple assignments to same column' at line 88
- `postgres:random/aggregates/slt_good_0.test` — corpus expects SQLite's division-by-zero -> NULL; PG (and we) raise SQLSTATE 22012 (~22k records in)
- `postgres:random/expr/slt_good_0.test` — corpus expects SQLite's integer result 0 for NULLIF(int, numeric) / int; PostgreSQL 15.19 computes in numeric (58.2...) and stops at line 45345. The Rust server gives 0 there (RP-076) and stops later, at 62223
- `postgres:random/expr/slt_good_10.test` — corpus expects SQLite's integer arithmetic (-1) where AVG makes the expression numeric on PostgreSQL (-1.1886...), at line 4792
- `postgres:random/groupby/slt_good_0.test` — corpus expects SQLite to accept an ungrouped column inside COALESCE; PostgreSQL raises 42803 at line 30126
- `postgres:random/groupby/slt_good_1.test` — corpus expects SQLite to accept an ungrouped column inside COALESCE; PostgreSQL raises 42803 at line 476
- `postgres:random/select/slt_good_0.test` — the corpus expects the RUNNER to cast REAL results to int per the 'query I' type string; sqllogictest-rs doesn't (~52k records in)
- `postgres-extended:evidence/in2.test` — corpus expects SQLite's empty `IN ()`; PostgreSQL rejects it as a syntax error (42601) at line 81
- `postgres-extended:evidence/slt_lang_createview.test` — corpus expects SQLite read-only views; real Postgres auto-updates simple views (DELETE/UPDATE/INSERT on view1 succeed here, as on PG)
- `postgres-extended:evidence/slt_lang_update.test` — corpus expects SQLite to accept `SET x=3, x=4, x=5`; PostgreSQL raises 42601 'multiple assignments to same column' at line 88
- `postgres-extended:random/aggregates/slt_good_0.test` — corpus expects SQLite's division-by-zero -> NULL; PG (and we) raise SQLSTATE 22012 (~22k records in)
- `postgres-extended:random/expr/slt_good_0.test` — corpus expects SQLite's integer result 0 for NULLIF(int, numeric) / int; PostgreSQL 15.19 computes in numeric (58.2...) and stops at line 45345. The Rust server gives 0 there (RP-076) and stops later, at 62223
- `postgres-extended:random/expr/slt_good_10.test` — corpus expects SQLite's integer arithmetic (-1) where AVG makes the expression numeric on PostgreSQL (-1.1886...), at line 4792
- `postgres-extended:random/groupby/slt_good_0.test` — corpus expects SQLite to accept an ungrouped column inside COALESCE; PostgreSQL raises 42803 at line 30126
- `postgres-extended:random/groupby/slt_good_1.test` — corpus expects SQLite to accept an ungrouped column inside COALESCE; PostgreSQL raises 42803 at line 476
- `postgres-extended:random/select/slt_good_0.test` — the corpus expects the RUNNER to cast REAL results to int per the 'query I' type string; sqllogictest-rs doesn't (~52k records in)
