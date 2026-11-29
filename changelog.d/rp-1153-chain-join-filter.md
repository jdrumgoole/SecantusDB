### A join chain fixed by a WHERE constant keeps its Nested Loops beside a join filter in EXPLAIN

The Rust PostgreSQL server's EXPLAIN of `FROM e, k, k k2 WHERE e.a = k.a
AND k2.a = e.a AND e.a = 3 AND e.b <> k.b` now prints the plan PostgreSQL
prints: the Nested Loops the chain gets without the extra conjunct, each
inner table read through its index with `Index Cond: (a = 3)`, and `Join
Filter: (e.b <> k.b)` on the lower join alone.

#### Fixed

- A chain of three or more tables whose join keys a WHERE constant's
  equivalence class holds fell back to Hash Joins over Seq Scans, every
  WHERE equality printed as a `Join Filter`, as soon as the WHERE also held
  a conjunct over two tables that is not an equality (`<>`, `<`, ...). Such
  a conjunct stays a clause of its own, the Join Filter of the lowest join
  holding its tables (`distribute_qual_to_rels`), and the columns it reads
  count as the scan's, so a table it reads leaves its index-only scan
  (`build_joinrel_tlist`). The same holds for a chain of ONs with such a
  conjunct in its WHERE.

Fixes RP-1153 (tests/backlog/test_rp_explain_costs.py::test_plan[a three-way comma join's class constant beside a join filter])

#### Known limitations

- An `=` over two tables that is not a column pair (`e.b = lower(k.b)`)
  still gets the Hash Joins: it is an equivalence class of its own, and the
  plan it gets is a costed choice (RP-1316).
