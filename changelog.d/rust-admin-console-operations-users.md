### The admin console: operations, users and roles

The console of `secantusd-mdb` (`--admin-port`) gains the pages an operator
watches a server with, and the ones that manage who may use it: slices 6 and
7 of `tasks/plan-rust-admin-ui.md`. Each page is the command a driver would
run, as whoever is logged in to the console, so on a server started with
`--auth` a user without the privilege sees the server's own refusal (status
403), and a kill or a change is that user's own command. The console adds no
privilege of its own.

#### Added

- **Connections** (`/connections`): what `currentOp` (with `$all`) answers,
  refreshed every 5 seconds: the connection, the client's address and the
  name it gave itself, the users, the operation and how long it has run.
  A connection that is running nothing is listed as idle (to a user who may
  see every user's operations, when access control is on).
  **Kill** sends `killOp` for one operation, behind its typed opid.
- **Cursors** (`/cursors`): the open cursors, from `$currentOp` with
  `idleCursors`, with what opened each. **Kill** sends `killCursors`, behind
  the typed namespace; a cursor that was closed already is said to be.
- The console's own connections and the change streams it is showing are in
  both lists like any other, marked `this console`, and a kill of one warns
  that it ends a page or a live feed. A feed whose cursor or `getMore` is
  killed says so and ends; the console goes on.
- **Logs** (`/logs`): the lines `getLog` keeps, newest first, refreshed every
  2 seconds. A line is shown as text, with its control characters written
  out.
- **Oplog** (`/oplog`): the newest entries of `local.oplog.rs` as canonical
  Extended JSON, with a window (50, 500 or 5000), the kinds of entry and a
  namespace to look for (text, not a pattern). It is read with a `find`
  each time: nothing tails the oplog, and no cursor is left open.
- **Profiler** (`/profiler`): a database's profiling level and the server's
  `slowms` and `sampleRate`, changed with the `profile` command, and the
  newest 50 entries of that database's `system.profile`.
- **Users** (`/users`): the users of a database; create one, change a
  password, replace a user's roles (one `updateUser`), drop one behind its
  typed name. On a server without `--auth` the page says that access
  control is off.
- **Roles** (`/roles`): the roles of a database and what each allows, as
  `rolesInfo` lists them, the server's own included; create, change
  (`updateRole`) and drop a role, the drop behind its typed name.

#### Security

- A password typed into the console goes to the server in the user's own
  `createUser` or `updateUser` and is kept nowhere: it is not in an address,
  a log line of the console, the query history or any reply. A create the
  server refuses comes back with the name and the roles that were typed and
  an empty password field, and a refusal that quotes the command has the
  password taken out before it is shown or logged. The request's bytes are
  zeroed when it has been answered, as the login's are.
- Every kill and every change needs the console's token where a browser does
  not put it by itself (the `X-Admin-Token` header or the form's hidden
  field), and is refused from another origin, as the earlier writes are.
- A user who drops itself is logged out and sent to the login; a user whose
  roles were taken, or who was dropped by someone else, gets the server's
  refusal as a 403 page ("not authorized", or for the dropped one "requires
  authentication": see Fixed, below).
- After a change made from a modal the browser is sent to the listing's
  address rather than told to reload the page it is on, which may be the
  reply to a form that was refused: a reload would post that form again.
- User, role, database and client names are text wherever they are shown,
  the typed-name confirmations included.

#### Changed

- The console's connections name themselves in the handshake (`SecantusDB
  admin console`), and the change stream viewer's `aggregate` carries a
  `comment`, which is how its own rows are recognised in `currentOp`.

#### Fixed

Found by these pages, each measured against mongod 8.2.11 and fixed in the
server (`secantus-commands`, `secantus-core`), not worked around in the
console:

- **A `createUser` or `updateUser` password was logged and quoted back.**
  With `slowms` at 0 the command's `Slow query` line (stdout, the log file,
  `getLog`) carried the password as sent, and so did the `not authorized on
  <db> to execute command { ... }` message a user without the privilege was
  answered with. Both now carry `pwd: "xxx"`, as mongod's do, and so does
  the command in `currentOp`
  (`tests/mongod_live/test_password_snipping.py`). That message also prints
  the command as mongod does (`BSONObj::toString`: names unquoted, a session
  id as `UUID("...")`); it was the Rust rendering of the document.
- **A connection whose user was dropped stayed logged in as it**, with no
  roles; and when a user of the same name was created afterwards, the
  connection took on the NEW user's roles. As on mongod, a connection whose
  user record is gone, or is no longer the record it logged in against, is
  logged out: its next command "requires authentication" and
  `connectionStatus` lists nobody. A user whose roles or password change
  stays logged in (`tests/mongod_live/test_user_dropped_under_a_connection.py`).
- **`currentOp` listed no idle connection.** `currentOp` with `$all` and
  `$currentOp` with `idleConnections` now give every open connection that
  runs nothing mongod's row for it (who is connected, `active: false`, no
  operation); with access control on, only when every user's operations are
  listed. `opid` and `connectionId` are int32, as mongod's are (they were
  int64), and `currentOp`'s own row has `queryFramework: "classic"`
  (`tests/mongod_live/test_idle_connections.py`). Not done: mongod also
  lists a driver's monitor connection as a running `hello` while it waits,
  and its own service threads; this server lists the first as idle and has
  no rows for the second.
- **An escaped `<` or `>` in a regex was read as a word boundary**, so
  `{s: {$regex: "a\\<b"}}` did not find `"a<b"`. It is the character, as
  PCRE reads it (`tests/mongod_live/test_regex_escaped_angle.py`).
- **`killCursors` of another user's cursor** is refused with mongod's
  message (`not authorized on <db> to execute command { killCursors: ...
  }`), not one of this server's own.
