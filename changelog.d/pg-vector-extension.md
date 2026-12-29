### The PostgreSQL server speaks pgvector

`CREATE EXTENSION vector` now works on `secantusd-pg`. It installs pgvector
0.6.0's `vector` type with its operators, functions, aggregates, casts and
btree operator class, its text, binary and `COPY` formats, and its error
messages, so applications written with pgvector's client libraries (psycopg,
SQLAlchemy and the frameworks over them) run unchanged. Searches are exact:
`ORDER BY embedding <-> $1 LIMIT 10` reads every row, with distances computed
by AVX2, AVX-512 or NEON code chosen at run time.

#### Added

- `CREATE EXTENSION vector` / `DROP EXTENSION vector`, and the catalog rows a
  client looks up (`secantus-pg/tests/vector.rs`, whose transcript was
  recorded from PostgreSQL 16 with pgvector 0.6.0).
- `secantus-vector`: a crate of vector distances with no storage in it, for
  both servers.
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
