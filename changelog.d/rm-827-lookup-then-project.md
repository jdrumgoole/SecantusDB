### Rust MongoDB server: a `$lookup` followed by a `$project` is explained in SBE

`explain` of a pipeline whose `$lookup` is followed by a `$project` now
shows what mongod 8.2.11 runs: the join in the slot-based engine over a
projection of the fields the `$project` reads and the local field, with
the `$project` left classic behind the `$cursor`.

#### Fixed

- A `$lookup` before a `$project` was explained as a classic `$cursor` and
  `$lookup`. Fixes RM-827 in part (tests/backlog/test_rm_lookup_sbe.py::test_a_lookup_before_a_project_is_explained_as_sbe);
  a `$group` in front and a `$group` or `$count` after stay open.
- A TCP client could reach the server before its Unix socket had the mode
  `--filePermissions` sets: the TCP port listened before the socket was
  bound. Every socket is now bound, and the Unix socket's mode set, before
  any listens, as mongod does. Fixes RM-1094 (tests/backlog/test_rm_690_unix_socket.py::test_the_socket_options).
