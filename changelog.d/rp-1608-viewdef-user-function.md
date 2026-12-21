### `pg_get_viewdef` prints a call of a user's function as PostgreSQL does

A view over a call of the user's own function now reads back as
PostgreSQL 15 prints it, its arguments qualified (`fi(t.k)`), rather
than as the definition was written.

#### Fixed

- The view printer looks up the user's functions in `public` and prints
  a call whose arguments match an overload exactly by name, with each
  argument as the analysed query carries it.
  Fixes RP-1608 (tests/backlog/test_rp_found_rp1352.py::test_pg_get_viewdef_of_a_users_function)
