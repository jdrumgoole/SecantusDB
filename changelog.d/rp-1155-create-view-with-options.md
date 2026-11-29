### The Rust PostgreSQL server honours the options CREATE VIEW is given

`create view v with (check_option = local) as select * from t where a > 0`
now refuses a row the view cannot show, as PostgreSQL does (`44000`, `new
row violates check option for view "v"`); before, the `WITH (...)` list was
parsed and dropped, so the row was written. `security_barrier` and
`security_invoker` given there take effect too, as they already did through
`ALTER VIEW ... SET`.

The options are validated as PostgreSQL validates a view's reloptions, in
the order written: an unrecognized parameter, a bad enum or boolean value,
and an option given twice (`WITH CHECK OPTION` counts as one more
`check_option`) are each `22023` with PostgreSQL's message. `CREATE OR
REPLACE VIEW` replaces the options, as `AT_ReplaceRelOptions` does.

#### Fixed

- `secantus-pgplan` / `secantus-pg`: `CREATE VIEW` reads its `WITH (...)`
  reloptions and records them through the same validation `ALTER VIEW ...
  SET` uses, which now also refuses an option set twice and accepts the
  boolean prefixes `parse_bool` does (`of`, `t`, `y`).

Fixes RP-1155 (tests/backlog/test_rp_found_rp1106.py::test_create_view_with_check_option_refuses_a_row_it_cannot_show)
