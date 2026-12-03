### A shell column type is named as written, and refused where PostgreSQL refuses it

On the Rust PostgreSQL server, a table column of a shell type (made by
`CREATE TYPE name` with no definition) was refused late and under the
wrong name. `create table s.t (x s.sh)` said `type "sh" is only a shell`
after checking whether the table already existed, while `ALTER TABLE ...
ADD COLUMN` accepted the shell. PostgreSQL looks each column's type up as
it reads the column, and names the type as the statement wrote it.

#### Fixed

- `secantus-pgplan`: CREATE TABLE refuses a shell column type while it
  reads that column, in the order the columns are written, with 42704
  `type "s.sh" is only a shell` at the type. That comes before the 42P07
  for a table that exists, a repeated column name, and the table's CHECK
  and partition key. The type is named as written
  (`TypeNameToString`): `s.sh` when qualified, and `sh` when the search
  path finds it, though the planner has since qualified it. A shell's
  array (`s.sh[]`) is 42704 `type "s.sh[]" does not exist`, since a shell
  has no array type.
- `secantus-pgplan`: ALTER TABLE ... ADD COLUMN of a shell type, or of a
  shell's array, is refused the same way, after the command's name
  collision check, as `ATExecAddColumn` orders them. An earlier command
  that adds a column the table already holds still fails first.
- `secantus-pg`: CREATE TABLE IF NOT EXISTS over a relation that exists
  sends NOTICE 42P07 `relation "t" already exists, skipping`. ADD COLUMN IF
  NOT EXISTS of a column that exists sends NOTICE 42701 `column "a" of
  relation "t" already exists, skipping`. Before, both skipped silently.

Fixes RP-1380 (tests/backlog/test_rp_found_rp1220.py::test_shell_column_type_named_as_written)
Fixes RP-1867 (tests/backlog/test_rp_found_rp1380.py::test_shell_column_refused_in_column_order)
Fixes RP-1868 (tests/backlog/test_rp_found_rp1380.py::test_if_not_exists_skip_notices)
