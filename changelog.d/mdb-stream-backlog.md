### `secantusd-mdb`: a change stream no longer holds up other clients

While one client's `getMore` read a change stream, every other client's cursor
operations on the server waited for it. Over large events that was half a
second at a time. The read now runs beside them, and takes in one batch of
events at a time by size, where it took in a thousand however large they were.

A `getMore` without a `batchSize` now returns all the events there are, up to
16 MB, as MongoDB does; it returned 101.

#### Changed

- A stream whose pipeline filters or reshapes events opens much faster over a
  long backlog: the time grew with the square of the events waiting.
- A batch is filled to the size asked for when few of the writes match. It held
  what one read of the oplog found.

#### Fixed

- A `getMore` on a cursor that another `getMore` is reading is refused with
  error 143 (`CursorInUse`), for every kind of cursor.
- `killCursors` ends a `getMore` that is waiting on the cursor, with error 237
  (`CursorKilled`). It waited out its `maxTimeMS` and then reported the cursor
  as not found.
