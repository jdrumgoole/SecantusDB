### MongoDB server: creating a time-series collection beside busy writers no longer stops every write

With every write ticket taken by inserts into the collection, `create` (and
the insert that creates a collection) could return its own ticket in the
middle of its writes and wait for another, while it held the locks those
inserts waited for. Nothing ended the wait: no client could write again, and
the server did not stop when it was asked to.

#### Fixed

- `secantus-commands`: a statement that yields while it holds a storage lock
  keeps its execution ticket.
- `secantus-storage`: the lock DDL runs under counts as a storage lock there.
