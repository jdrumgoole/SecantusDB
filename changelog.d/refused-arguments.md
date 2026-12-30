### Bad arguments no longer stop a command midway or grow the Rust MongoDB server

A handful of requests ended in an internal error, or left something behind in
memory each time they ran. Each now answers as mongod 8.2.12 does, and what
the server remembers has a limit.

#### Fixed

- `replSetResizeOplog` with an infinite size, and an array diff in `applyOps`
  whose key starts with a character of more than one byte, are refused with
  mongod's messages instead of an internal error.
- An `applyOps` array diff that writes far past the end of an array is refused
  before the array is built. A diff of nine bytes used more than 4 GB.
- `drop`, `dropIndexes` and `collMod` of a collection that does not exist no
  longer keep its name in memory, and the record of finished catalog changes
  has a limit.
- An `applyOps` diff is read as mongod reads it: its sections in order, each
  nested diff checked, and a field of the wrong kind set to null rather than
  refused.
- A reply over mongod's 33,619,968 bytes (a long `top`, or the text of an
  error) is answered with its `BSONObjectTooLarge`. Drivers drop the
  connection on a longer one, and a 16 MB date string that could not be read
  made one of 540 MB.
- `getLog` keeps 1 MB of lines, as mongod does, and a line shows at most
  `maxLogSizeKB` (new here, default 10) of each attribute, with mongod's
  `truncated` and `size`. Logging every command at 1 MB each used 2 GB and
  made a reply no client could read.
- The plan a `$lookup` sub-pipeline settles on is remembered for the latest
  5,000 shapes of a collection, not for all of them.
- A time-series insert costs in step with its length. 50,000 measurements of
  different series took 105 s, and one measurement of 80,000 fields 21 s.
- Of the commands sent as a legacy `OP_QUERY`, only a driver's handshake runs
  (`hello`, `buildInfo`, a login). Any command did; the others, and a query of
  a collection, now get mongod's refusal.
