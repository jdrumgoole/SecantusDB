### Storage: a store with a dot in a database name opens again after a crash

A PostgreSQL database may have a `.` in its name (`create database "app.db"`).
A store that held one opened again after a clean stop, but never after the
server was killed: the check that runs then read the namespace `app.db.t` as
the collection `db.t` of `app`, took the store for one another server had
written, and refused it. The data was intact; it could not be reached.

#### Fixed

- `secantus-storage`: after an unclean stop, a catalog row is matched with the
  registry's own split of its namespace, by the name and the table's ident.
  When the two do disagree the server logs which namespaces differ. Both Rust
  servers link this code; a MongoDB database name cannot have a `.`.
