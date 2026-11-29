### A view's options show in `pg_class.reloptions`

`secantusd-pg` answered NULL in `pg_class.reloptions` for every user view,
whatever `CREATE VIEW ... WITH (...)`, `WITH CHECK OPTION` or `ALTER VIEW
... SET` had given it, so `psql`'s `\d+` and any client reading the catalog
saw a view with no options. A view now keeps its list as PostgreSQL's
`transformRelOptions` builds it.

#### Fixed

- `pg_class.reloptions` of a user view is its options in the order they
  were set, each value the text it was written as
  (`{security_barrier=on,check_option=local}`): a SET keeps the options it
  does not name in place and appends its own, a RESET removes them, NULL
  once none is left, and `CREATE OR REPLACE VIEW` replaces the list. A view
  stored before this change has its list rebuilt from its options, then
  its check option.
- `ALTER VIEW ... RESET` of a name the view does not carry, recognized or
  not, removes nothing and answers `ALTER VIEW`, where it was refused as an
  unrecognized parameter (22023); a RESET with a value
  (`reset (security_barrier = true)`) is refused with 42601, `RESET must not
  include values for parameters`, where the value was ignored.
- Fixes RP-1156 (`tests/backlog/test_rp_found_rp1106.py::test_a_views_options_are_its_reloptions`,
  `test_a_views_reloptions_keep_the_order_and_text_they_were_set_in`).
- Fixes RP-1336 (`tests/backlog/test_rp_found_rp1106.py::test_alter_view_reset_is_as_transformreloptions_reads_it`).
