### Any role reads the system catalogs, and only the bootstrap superuser owns them

On `secantusd-pg`, a role that is not a superuser can now read `pg_class`,
`pg_type`, `pg_settings` and the other public catalogs by their bare
names, as PostgreSQL 15.20 lets it. initdb grants PUBLIC SELECT on these
catalogs, and the server now keeps that grant the way PostgreSQL does.

#### Fixed

- After `SET ROLE` to a role that is not a superuser, `select ... from
  pg_class` (or `pg_type`, `pg_settings`, `pg_roles`, `pg_stat_activity`)
  failed with 42501 `permission denied for table pg_class`, although
  `pg_catalog.pg_class` could be read. Each public catalog now carries
  initdb's PUBLIC SELECT. The first GRANT or REVOKE on a catalog stores
  that grant, so `REVOKE SELECT ON pg_class FROM PUBLIC` removes it as it
  does on PostgreSQL, under both names (the qualified name used to be read
  even after a REVOKE). The restricted catalogs (`pg_authid`,
  `pg_statistic`, ...) still refuse.
- A role that is not a superuser, logged in as itself, was taken as the
  owner of every system catalog. Its `DELETE FROM pg_type` and `UPDATE
  pg_namespace` passed the privilege check. They now fail with 42501:
  the catalogs belong to the bootstrap superuser.
- Fixes RP-1395 (`tests/backlog/test_rp_found_rp1222.py::test_non_superuser_reads_bare_catalog`,
  `test_revoked_catalog_select`).
- Fixes RP-1921 (`tests/backlog/test_rp_found_rp1222.py::test_login_role_does_not_own_catalogs`).
  Files RP-1923: `has_table_privilege` on a system catalog is true for any
  role and any privilege.
