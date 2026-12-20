### The PostgreSQL server checks who owns a relation, and who may grant on it

A role that neither owned a table nor was a superuser could drop it, alter
it, index it, comment on it, put rules, policies and statistics on it, and
grant every privilege on it to anyone, itself included. `secantusd-pg` now
makes PostgreSQL 15's checks, each at its own point in PostgreSQL's order: a
statement that needs the owner is refused with `must be owner of table t`
(or `view v`, `index i`, `relation t` for something that hangs off a
relation, `statistics object s`), LOCK TABLE and CREATE TRIGGER need their
privileges, and ANALYZE and VACUUM pass over what the role may not process
with PostgreSQL's WARNING.

GRANT and REVOKE now follow PostgreSQL's ACL model. A statement acts as one
grantor, which gives or takes only what it holds grant options for, on its
own grants; the grantor is shown in each ACL item (`gb=r/ga`), a REVOKE
takes back what was granted with a lost grant option (or refuses, without
CASCADE), and `REVOKE GRANT OPTION FOR` keeps the privilege.

#### Fixed

- `secantus-pg`: ownership checks for ALTER / RENAME / SET SCHEMA, DROP (the
  schema's owner may too), CREATE INDEX / RULE / POLICY / STATISTICS, ALTER
  and DROP POLICY / STATISTICS, DROP RULE / TRIGGER, COMMENT ON, REINDEX,
  CLUSTER and REFRESH MATERIALIZED VIEW; LOCK TABLE's `LockTableAclCheck`;
  CREATE TRIGGER's TRIGGER privilege; VACUUM / ANALYZE's
  `vacuum_is_relation_owner`. Fixes RP-1655
  (`tests/backlog/test_rp_found_rp1362.py::test_ddl_needs_the_tables_owner`,
  `tests/backlog/test_rp_owner_checks.py`).
- `secantus-pg`: GRANT / REVOKE on tables, columns, sequences, schemas and
  functions through `select_best_grantor`, `restrict_and_check_grant`,
  `aclupdate`, `recursive_revoke` and `check_circularity`; column grant
  options are kept, and `ALL TABLES IN SCHEMA` takes views, materialized
  views, foreign and partitioned tables.
- A `SET ROLE` inside a transaction block outlived the block's ROLLBACK:
  the session went on acting as that role, where PostgreSQL puts back the
  role in effect before the block (ROLLBACK TO SAVEPOINT already did).
  (`tests/backlog/test_rp_owner_checks.py::test_a_set_role_ends_with_its_block`)
- A schema with no recorded owner (`public`, and the schemas initdb makes)
  was owned, for the ownership and grantor checks, by whoever was logged
  in. It is `pg_database_owner` for `public` and the bootstrap superuser
  otherwise, as `pg_namespace` already showed, so a superuser's
  `grant create on schema public to public` records `pg_database_owner`
  as its grantor, as PostgreSQL's does.
  (`tests/backlog/test_rp_batch26.py::test_scenario[schema privileges]`)
