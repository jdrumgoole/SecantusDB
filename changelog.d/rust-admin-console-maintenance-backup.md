### The admin console: maintenance and backup

The console of `secantusd-mdb` (`--admin-port`) gains its last two pages:
slice 8 of `tasks/plan-rust-admin-ui.md`. Each control is one command of
whoever is logged in to the console, so on a server started with `--auth` a
user without the privilege sees the server's own refusal (status 403). The
console adds no privilege of its own, and it never opens, lists, reads or
writes a file itself.

#### Added

- **Maintenance** (`/maintenance`): **Force checkpoint** (`fsync`), **Prune
  oplog** (`secantusAdmin.pruneOplog`) and **Prune TTL**
  (`secantusAdmin.pruneTtl`), each saying what the server answered;
  **Validate** and **Compact** for a named collection, with the server's
  reply shown whole as canonical Extended JSON (`compact` has a `force` box:
  the server, a replica-set primary, refuses to compact without it, as
  mongod does); and a danger zone that drops a database (`dropDatabase`)
  behind its typed name, or a collection (`drop`) behind its typed
  namespace. `dropDatabase` answers `ok` whether or not there was such a
  database, so the page says that the command ran, not that something was
  dropped; a `drop` of a collection that is not there is said to have
  dropped nothing.
- **Backup** (`/backup`): write a backup archive
  (`secantusAdmin.backupArchive`), extract one into a directory
  (`secantusAdmin.restoreArchive`), and take a base snapshot for
  point-in-time recovery (`secantusAdmin.archiveBaseSnapshot`). Every path
  on the page is a path on the machine the server runs on, and the page
  says so: the console passes what was typed to the command, as typed, and
  the server process reads or writes it. Extracting over a directory that
  is not empty (`allowExisting`) needs its box ticked and the directory
  typed a second time.
- A restore to a point in time is not a control, because the server has no
  command for it and a running server's store cannot be restored into: the
  page shows the `secantusd-mdb restore` command to run on the server's
  machine instead, and says that an extracted archive is served by starting
  a server on it.
- A command that takes long (a backup, an extraction, `validate`,
  `compact`) runs on a connection of its own, of the same user: the request
  that asked waits for the answer, and the other pages of the same session
  go on meanwhile.
- The sidebar links both pages; no page of the console is listed without a
  link any more.

#### Not carried over from the Python console

- `mongodump` and `mongorestore`, which it ran as programs on its own
  machine, and its list of the files in a backup directory, which it read
  from its own file system. Neither is a command of the logged-in user.
- A default backup directory and generated file names: the operator types
  the path.
- The restore-to-timestamp form (`secantusAdmin.restoreToTimestamp`, which
  this server does not have): see above.

#### Fixed

Found by these pages and fixed in the server:

- **An archive restore could destroy the store the server was running
  on.** `secantusAdmin.restoreArchive` with `allowExisting: true` and
  `targetDir` naming the running server's own data directory was accepted:
  the archive's files replaced the open store's, the server died at its next
  checkpoint and the store did not open again (`WT_ERROR -31802`). The
  server now refuses, with code 20, a `targetDir` that is its data directory
  or inside it, however the path is spelled, and likewise an `outputPath`
  (`backupArchive`) or `archiveDir` (`archiveBaseSnapshot`) there, which
  could name one of the store's own files
  (`tests/test_rust_admin_console.py::test_an_archive_is_never_written_or_extracted_inside_the_running_store`).
  A directory another server is running on is not detected: the page says
  so.
- **`dropDatabase` on `admin` dropped it**, users and roles included. It is
  refused as mongod 8.2.11 refuses it: code 20, "Dropping the 'admin'
  database is prohibited." (`tests/mongod_live/test_drop_database_admin.py`).
