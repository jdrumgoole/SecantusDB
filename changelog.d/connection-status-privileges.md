### `connectionStatus` lists a user's privileges and inherited roles

With `showPrivileges: true`, the Rust MongoDB server's `connectionStatus`
always answered an empty `authenticatedUserPrivileges`. It now lists what the
user's roles allow, with one entry for each resource and the actions
mongod 8.2.11 lists, whether or not the server runs with `--auth`.

#### Fixed

- `secantus-commands`: `connectionStatus` with `showPrivileges` lists the
  user's privileges. Fixes RM-925
  (tests/backlog/test_rm_040_split.py::test_connection_status_lists_a_users_privileges,
  tests/backlog/test_rm_040_split.py::test_connection_status_merges_privileges_by_resource).
- `secantus-commands`: `authenticatedUserRoles` includes inherited roles,
  ordered by database and then name, and shows a role change made on another
  connection without `--auth` too. Fixes RM-963
  (tests/backlog/test_rm_040_split.py::test_connection_status_lists_inherited_roles).
- `secantus-commands`: under `--auth`, `connectionStatus` answers before any
  login. Fixes RM-964
  (tests/backlog/test_rm_040_split.py::test_connection_status_needs_no_login).
