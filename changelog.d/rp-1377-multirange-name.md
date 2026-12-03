### A range's multirange has a name and a schema of its own

The Rust PostgreSQL server worked out a range's multirange from the range's
current name. `create type r as range (subtype = int4, multirange_type_name
= mr)` ignored the option and made `r_multirange`, and renaming the range
renamed the multirange with it. PostgreSQL names the multirange once, when
the range is made, and keeps that name and schema through any rename or
`SET SCHEMA` of the range. The multirange itself could not be renamed,
moved or named in a `DROP TYPE`.

#### Fixed

- `secantus-pgplan`: `CREATE TYPE ... AS RANGE` reads
  `multirange_type_name`, schema-qualified or not. An unqualified name goes
  in the creation schema, as `QualifiedNameGetCreationNamespace` puts it.
  Giving the option twice is 42601 `conflicting or redundant options`, and
  a value that is not a name is 42601 `argument of multirange_type_name must
  be a name`. A multirange constructor resolves where `DefineRange` makes
  it, in the range's schema, even when the multirange is in another
  schema. `multirange(r)` and `range_agg` answer the range's own
  multirange (`range::multirange_of`).
- `secantus-pg`: the range's catalog row records the multirange's name and
  schema (`multirange`, `multirange_schema`), and `pg_type`, `regtype`, the
  wire types, the constructors and name checks all read them from there. A
  row written before this change gets the name it was made with the first
  time the range is renamed or moved. A taken name is 42710, a shell of the
  name is XX000 `cannot assign new OID to existing shell type`, the range's
  own name is 23505 on `pg_type_typname_nsp_index`, and a missing schema is
  3F000, each as PostgreSQL 15.20 answers.
- `secantus-pg`: `ALTER TYPE m RENAME TO` and `ALTER TYPE m SET SCHEMA` act
  on the multirange alone, and a column of it follows. `DROP TYPE m` is
  2BP01 `cannot drop type m because type r requires it`, under CASCADE too.

Fixes RP-1377 (tests/backlog/test_rp_found_rp1220.py::test_multirange_keeps_its_name)
Fixes RP-1857 (tests/backlog/test_rp_found_rp1377.py::test_multirange_renamed_moved_and_kept)
