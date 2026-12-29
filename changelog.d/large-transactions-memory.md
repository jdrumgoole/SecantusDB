### Large transactions: less memory, faster commits, a higher limit

A transaction's writes were held several times over while its oplog entry was
made at the commit, and the PostgreSQL server refused a transaction at a third
of what its cache can hold.

#### Changed

- Both Rust servers write a transaction's `applyOps` entry straight from the
  bytes of its writes, part by part, as mongod's chain of entries. Committing a
  `COPY` of 80,000 rows went from 1.8 s to 0.2 s, and from 250 MB more memory at
  the commit to 60 MB.
- The buffer of a write's oplog entry was one byte too small, so each one was
  allocated twice and kept at twice its size.
- PostgreSQL server: the limit on one transaction follows the engine's eviction
  triggers it is opened with. With a 256 MB cache that is 90,000 small rows in
  place of 40,000. One past it is refused with `53200 out of memory` and a
  hint, where it was `XX000`.

#### Added

- `StorageOptions::transaction_memory` and `PgBuilder::transaction_memory`: the
  cache grows for a transaction that does not fit it, up to this much memory in
  all, and is given back when the transaction ends.
