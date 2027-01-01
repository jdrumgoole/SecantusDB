### Cloud: a PostgreSQL database's owner is a role of it

The owner `app` of a cloud PostgreSQL database logged in as a superuser the
catalogs did not list: `pg_roles` had only `postgres`, so a client that looked
itself up, or asked who owns a table, found nobody, and `GRANT ... TO app`
failed. The worker now names its bootstrap superuser `app` (role 10), as
`initdb --username` does, and objects, schemas and built-ins belong to it.

#### Fixed

- `app` in `pg_roles`, `pg_user`, `pg_authid` and as the owner of what it
  makes; there is no role `postgres` in a cloud database.
