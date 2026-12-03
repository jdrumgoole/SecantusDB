### `COMMENT ON TYPE` of a user-defined type is read back

On the Rust PostgreSQL server, a comment on an enum, a composite type, a
range, a shell, a table's row type or an array type was accepted and then
lost: `obj_description(oid, 'pg_type')` and `pg_description` did not have
it. It is now kept by the type's `pg_type` oid, as PostgreSQL keeps it.

#### Fixed

- `COMMENT ON TYPE` finds the type as PostgreSQL's
  `get_object_address_type` does (search path, schema-qualified, shells,
  `t[]`, a range's multirange) and keeps the comment on the catalog record
  of the type, so a rename, `SET SCHEMA`, `ALTER TYPE ... ADD VALUE` and a
  shell's completion keep it, and `DROP TYPE` removes it. `COMMENT ON TYPE
  t[]` used to comment `t` itself.
- `COMMENT ON TYPE` of a type that does not exist was `COMMENT`; it is
  42704 `type "s.t" does not exist`, the name as written and with no
  position, or 3F000 for a schema that does not exist (`pg_temp` too,
  before the session has a temporary schema).
- A schema-qualified array type name such as `'s._e'::regtype` was 42704;
  it is the schema's array type, `s.e[]`.
- Fixes RP-1399 (`tests/backlog/test_rp_found_rp1222.py::test_comment_on_a_schema_type_is_read_back`,
  `tests/backlog/test_rp_found_rp1399.py::test_comment_on_each_kind_of_type`,
  `test_type_comment_follows_its_type`, `test_comment_on_a_missing_type`).
  Fixes RP-1938 (`tests/backlog/test_rp_found_rp1399.py::test_qualified_underscore_array_name`).
  Files RP-1941 (a `language internal` function survives `DROP SCHEMA ...
  CASCADE`) and RP-1942 (a shell is not completed with schema-qualified
  I/O functions).
