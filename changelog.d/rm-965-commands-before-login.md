### Rust MongoDB server: the commands open before a login are mongod's

Under `--auth`, a connection that has not logged in now gets mongod 8.2.11's
answers: `buildInfo`, `whatsmyuri` and `endSessions` need a login, and
`listCommands` answers without one.

#### Fixed

- `buildInfo`, `whatsmyuri` and `endSessions` are refused with 13 before a
  login, as mongod refuses them, and `listCommands` answers. While no user
  exists, the localhost exception still lets a loopback connection run the
  three, as mongod's does.
- New parameter `buildInfoAuthMode` (`requiresAuth`, the default, or
  `allowedPreAuth`), settable at startup and at runtime. Its refusals use
  mongod's wording.

Fixes RM-965 (tests/backlog/test_rm_040_split.py::test_commands_open_before_login)
