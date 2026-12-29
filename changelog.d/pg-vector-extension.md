### The PostgreSQL server speaks pgvector

`CREATE EXTENSION vector` now works on `secantusd-pg`. It installs pgvector
0.6.0's `vector` type with its operators, functions, aggregates, casts and
btree operator class, its text, binary and `COPY` formats, and its error
messages, so applications written with pgvector's client libraries (psycopg,
SQLAlchemy and the frameworks over them) run unchanged. `CREATE INDEX ...
USING hnsw` makes `ORDER BY embedding <-> $1 LIMIT 10` read only the part of a
graph it walks; without one it reads every row and is exact. Distances are
computed by AVX2, AVX-512 or NEON code chosen at run time.

#### Added

- `CREATE EXTENSION vector` / `DROP EXTENSION vector`, and the catalog rows a
  client looks up (`secantus-pg/tests/vector.rs`, whose transcript was
  recorded from PostgreSQL 16 with pgvector 0.6.0).
- `USING hnsw` indexes with pgvector's algorithms, operator classes, options
  (`m`, `ef_construction`, `hnsw.ef_search`), limits, messages and cost
  estimates; on expressions, with predicates, built by several workers, and
  `CONCURRENTLY`. An index is in step with its table after a rollback or a
  crash without a rebuild, and opening a database reads nothing of it. The
  parts of a graph that searches have read stay in memory, within a quarter of
  the WiredTiger cache's size and 256 MB. A graph that outgrows
  `maintenance_work_mem` is finished in a temporary file, with pgvector's
  notice, and each page of the index is written once.
- `secantus-vector`: a crate of vector distances and graph algorithms with no
  storage in it, for both servers.
- `DROP EXTENSION` finds the objects that depend on the extension's members:
  `RESTRICT` lists them in its detail, `CASCADE` drops them with
  PostgreSQL's notices.

#### Fixed

- `COPY ... FROM STDIN` through the extended query protocol, as rust-postgres
  sends it, no longer leaves the client waiting after `CopyDone`.
- A parameter whose type is an extension's or a user's is described with that
  type's oid, not `text`'s.
- An extension's operators and functions are described with their schemas when
  the search path does not reach them (`pg_describe_object`, `regprocedure`,
  `\dx+`), and a view's column over a user's or an extension's base type has
  that type's storage in `pg_attribute`.
- A sorted, unfiltered scan no longer counts its table first for the
  statistics views.
- A `LIMIT` or `OFFSET` parameter is described as `bigint`, and one compared
  with a distance as `double precision`, not `text`.
- The first write to a table after a start, `VACUUM`, `ANALYZE` and a scan
  whose `WHERE` or `ORDER BY ... LIMIT` keeps few rows no longer hold the
  whole table in memory, which ended a server held to a memory limit; and a
  read error there fails the statement
  (`secantus-pg/tests/table_memory.rs`).
- A statement that does need more memory than such a server has is refused
  (53200) in more places: while it decodes, rewrites, inserts, updates or
  deletes rows, and before a large transaction commits, when it can still be
  rolled back (`secantus-storage/tests/commit_memory.rs`). The server's own
  records are never refused.
- A large transaction no longer makes the cache of such a server grow to
  several times what it writes.
- The cloud worker gives back at once the memory WiredTiger frees, and its
  files stay within `--worker-disk-mb`.
- Autovacuum vacuums and analyzes a table with an index on an expression over
  an extension's or a user's type; it failed with `0A000`
  (`secantus-pg/tests/vector.rs`).
