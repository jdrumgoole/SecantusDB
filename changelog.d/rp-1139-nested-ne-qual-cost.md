### Rust PG server: a joined scan's `<>` beside another qual is priced once

EXPLAIN on `secantusd-pg` priced a joined table's scan one operator too
high when its WHERE held a `<>` beside another qual: `select e.b, k.b
from e join k on e.a = k.a where e.a = 3 and e.b <> 'x'` printed `Seq
Scan on e (cost=0.00..22.50)` where PostgreSQL 15.20 prints `0.00..20.00`,
and the join above it was over-priced to match.

#### Fixed

- A `<>` is lowered as its own `$and` (with `$ne: null` beside it); with
  another qual on the same scan that `$and` is nested, and the check for
  conjuncts already pushed into the scan looked only at the top-level
  `$and`, so the `<>` was counted a second time. The check now flattens
  nested `$and`s, as PostgreSQL's restriction list is one flat list.
  Fixes RP-1139 (tests/backlog/test_rp_explain_costs.py::test_plan[a class constant scan beside another qual is priced for its two quals]).
