### PostgreSQL server: an error names the file, line and routine PostgreSQL raises it in

PostgreSQL's `ErrorResponse` ends with the source file, line and routine the
error came from, and clients read them: `@feathersjs/knex` tells a unique
violation from a foreign key's by `_bt_check_unique`, and psql prints them
under `\set VERBOSITY verbose`. This server sent none. It now answers what
PostgreSQL 15.20 was measured to send, for the 2,041 errors known by their
SQLSTATE and message (`tools/probes/pg_error_locations.py` records them); one
not recorded is sent without, as before.

#### Fixed

- `F`, `L` and `R` fields of an `ErrorResponse`.
