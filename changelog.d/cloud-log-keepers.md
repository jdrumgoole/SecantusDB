### Commits in a fraction of a millisecond over object storage: log keepers for `secantusd-cloud`

A commit of a database served by `secantusd-cloud` was acknowledged once object
storage had it, which takes tens of milliseconds and a request each time. With
three log keepers, small servers that write what they are sent to their own
disks, it is acknowledged as soon as two of them have it. The store gets it about
two seconds later, many commits in one object.

What is promised stays the same: killing a database's process, the server, one of
the keepers or the server's whole host loses no acknowledged write, and a server
that has been replaced cannot acknowledge one more. Without the option nothing
changes.

#### Added

- `secantusd-cloud keeper`: a log keeper. `--log-keeper HOST:PORT`, given three
  times or more, with `--log-keeper-token-file`, `--log-keeper-ca` and
  `--log-upload-seconds`, has a server use them. `docs/cloud.md` says how to run
  them; `tasks/plan-agent-cloud.md`, "Log keepers", has the protocol. A keeper
  serves one store, and refuses the server of another.
- `GET /v1/stats` has a `log` section with it: keepers connected, databases and
  bytes that wait for the store.

#### Changed

- `secantus-volume`: the index a volume saves now and then goes to the store
  beside the commits. One commit in 512 waited for it.
- A database's process can write segments and indexes of its own volume to the
  store and nothing else. It could also write names that only the server writes,
  and so make its own volume unreadable.
- A `secantusd-cloud` that is started for a store and then refuses to serve it, as
  one without `--log-keeper` where they are needed, no longer stops the one that
  does.
- A volume whose parent ends before the moment it branched at is refused by name
  instead of opened on less than it began with.
- Two servers that clean up old moments of one database at the same time, as while
  one replaces the other, no longer fail over each other, and a moment one of them
  gave up is not offered for a branch again.
- A branch made while its parent is deleted is refused. It could be made and then
  not be opened.
