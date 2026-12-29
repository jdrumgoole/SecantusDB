### Python: starting an in-process server no longer stops the program's other threads

The `MongoServer()` of the `SecantusDB` package, and the `RustServer` and
`PgServer` handles of a source build, held Python's interpreter lock while they
opened their store. Opening waits on the disk, so for that long no other Python
thread ran, clients of another server in the same process included. In a stress
run that opens and closes 16 stores at once, a server that was already up took
1.35 s (median) to 17 s (worst) to answer its first ping, and a client could
give up with `ServerSelectionTimeoutError`; it now takes 0.16 s at worst.

#### Fixed

- The constructors let go of the interpreter lock while the store opens, as
  `stop()` already did while it closes
  (`tests/test_rust_server_open_releases_gil.py`).
