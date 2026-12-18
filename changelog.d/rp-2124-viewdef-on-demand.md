### A view's definition is printed when it is asked for, not for every new session

A new connection's first statement, and every session's first statement
after a catalog change, printed every view's `pg_get_viewdef` text three
ways (plain, pretty and with its line wraps left open), whether or not
anything would ask for one. With 400 views that was 162 of the 178 ms the
catalog publication took in a debug build. PostgreSQL deparses a view's rule
when `pg_get_viewdef` is called, and so does this server now: only the view
asked for, in the form asked for.

A fresh session's first INSERT into an unrelated table, with 400 views in
the database (debug build, Windows 11, two rounds each): 210.0 and 196.4 ms
before, 21.5 and 29.9 ms after.

A statement that calls `pg_get_viewdef` once per view, as `pg_dump` and
`\d+` do, reads the views' catalog once and prints each view once. Its 400
calls took 535 ms, against 478 ms before (the scan of `pg_class` alone is
491 ms); the printing that moved out of every session's start lands here,
in the statement that asks for it.

#### Changed

- `secantus-pg`: `pg_get_viewdef` prints a user's view at the call
  (`view_def_of`), through the same printer `pg_views` and `pg_matviews`
  already used per row; `publish_user_types` no longer prints any. What the
  printer reads (`view_sources`) is read once per statement, and kept
  while the view and matview catalog documents are the ones it read.
- `secantus-pgplan`: `viewdef_call` takes the printer of a user's view as a
  callback; the three published tables (`set_view_defs`,
  `set_view_defs_pretty`, `set_view_defs_marked`) are gone.
- RP-2124 stays open for what remains of the per-session publication: the
  user relations block and the index definitions grow with the tables
  (measured in the item).
