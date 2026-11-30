### The join order search prices common values, NULLs and partial merges

The Rust PostgreSQL server's join order search for a chain of three
analysed tables now prices the chains it used to decline. A join key can
now carry a most-common-values list or NULLs. A merge join can now stop
reading one input early. Each join clause's selectivity is `eqjoinsel`
over the two keys' null fractions and most common values. A hashed side's
bucket is scaled by its most common value, as `estimate_hash_bucket_stats`
does. Each merge join charges only the part of its inputs that
`mergejoinscansel` says it reaches. `EXPLAIN` draws the order PostgreSQL
picks for these chains, and the rows come back in that order. In a
randomised sweep of 1,000 chains over analysed, skewed, nullable and
never-analysed tables against PostgreSQL 15.20, 761 plans and 986 row
orders matched, up from 46 and 442. None that matched before stopped
matching.

#### Fixed

- `explain select ... from e join k on e.b = k.b join e e2 on e2.a = k.a`
  over analysed tables, joined on a column with common values, was drawn
  in its written order. It now joins `e e2` and `k` first, as PostgreSQL
  does. Fixes RP-1059, part
  (tests/backlog/test_rp_explain_costs.py::test_plan[a three-way join on a key with common values is joined in the searched order])
