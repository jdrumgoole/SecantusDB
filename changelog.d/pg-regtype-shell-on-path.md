### `regtype` finds a shell type as PostgreSQL's `parseTypeString` does

The Rust PostgreSQL server's `'name'::regtype` now finds a shell type
(`CREATE TYPE name` with no definition) by the session's search path,
names it as written, and does not treat a shell's array as the shell.

#### Fixed

- A shell type in a non-`public` schema on the search path was 42704
  `type "sh" does not exist` to `'sh'::regtype`; it is now `type "sh" is
  only a shell`, as on PostgreSQL 15.20.
- `'public.sh'::regtype` named the shell `sh`; the message now names it
  as written, `public.sh`.
- `'sh[]'::regtype` and, with `public` off the search path,
  `'sh'::regtype` said the `public` shell `sh` was only a shell;
  PostgreSQL finds neither (a shell has no array type), and both are now
  42704 `does not exist`.
- Fixes RP-1400 (`tests/backlog/test_rp_found_rp1222.py::test_shell_regtype_on_the_path`).
  Fixes RP-1944 (`tests/backlog/test_rp_found_rp1222.py::test_shell_regtype_as_parse_type_string_finds_it`).
  Files RP-1945: DROP ... CASCADE's notice names its dependents unquoted
  (`type s.Qy` where PostgreSQL prints `type s."Qy"`).
