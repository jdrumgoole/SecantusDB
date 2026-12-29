### A session belongs to its user, and cursors have no cap

`mongod` keeps a logical session under the id the client sent and the user it
belongs to. `secantusd-mdb` kept it under the id alone. With `--auth` on, a
logged-in user could end other users' sessions, and one who named another's
session id shared that session. Each user now has their own, as on `mongod`
8.2.11.

#### Fixed

- `killSessions` ends sessions of the caller's own, and `killSessions: []`
  all of them and nobody else's. Naming another user's session needs
  `killAnySession`. Refs #1226.
- Two users who send one session id have separate transactions, retryable
  writes, `config.transactions` rows and cursors.
- An `lsid` with a `uid` that is not the caller's is refused (13) without the
  `impersonate` privilege, and a malformed `uid` is refused as `mongod`
  refuses it (12, 14).
- With a user logged in, a `getMore` from another session is 13 and names
  both sessions. Errors that print a session print its user's digest.
- A command that needs a login says so before its fields are read, so a
  malformed one answers 13 to a client that is not logged in.
- The server no longer stops at 10,000 open cursors. That limit was shared by
  every client, so one client could use it up; `mongod` has none. Refs #1747.

All pinned against a live `mongod` by
`tests/mongod_live/test_session_owners.py`.
