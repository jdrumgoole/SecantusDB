### `secantusd-cloud`: one host, very many databases, asleep until somebody connects

A new server, not released yet, that gives every application or agent a
MongoDB or PostgreSQL database of its own. A database nobody is using has no
process: it is bytes in object storage, and an ordinary driver's connection
wakes it. A database branches, as it is or as it was at a past moment, without
copying anything. The design is in `tasks/plan-agent-cloud.md`.

#### Added

- `crates/secantus-cloud`: the gateway. It speaks both wire protocols far
  enough to know and authenticate the database a connection wants, wakes it,
  relays to it, and puts it back to sleep; an HTTP API creates, lists, branches
  and deletes databases.
- `crates/secantus-cloud-worker`: one awake database in one process, which on
  Linux gives up every file, network and program that is not its own database,
  and every power of root's, before it opens it.
- `crates/secantus-volume`: files over object storage (a directory or S3) as one
  ordered stream of segments. A lost host loses no acknowledged write, and a
  second writer is stopped before it can write.
- `secantus-wt`: WiredTiger can run on any file system given to it
  (`Connection::open_on`), and `secantus-storage`, `secantus-mdb` and
  `secantus-pg` can open a store on one and serve on a Unix socket alone.
- Limits for each database (`--worker-memory-mb`, `--worker-processors`,
  `--max-connections`, `--worker-disk-mb`). A statement past the memory limit
  gets an error; the database's other connections carry on.
- A server started on another's storage serves at once and learns its databases
  in the background.
- `docs/cloud.md`: how to run it.
- What a database puts into the store is compressed (zstd, in frames of up to
  128 KB, each with a checksum), and a MongoDB write is one object there, where
  it was two.
- History older than `--keep-history-days` (one day unless told otherwise) is
  deleted from databases that are asleep and from those that never sleep. It
  was looked for only when a database went to sleep, after every 512 segments.
