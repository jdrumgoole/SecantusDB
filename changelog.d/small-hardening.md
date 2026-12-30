### Small gaps closed in the Rust MongoDB server and its release tools

#### Fixed

- A `saslStart` or `saslContinue` is logged with its `payload` as `"xxx"`, as
  `mongod` logs it, in the slow-query lines, `getLog`, `currentOp` and the
  profiler. For `PLAIN` the payload is the password (#2165).
- The Unix socket is made for its owner alone. Until its permissions were set,
  a moment after it was made, another local user could connect if the umask
  allowed it (#3452).
- `secantusd-mdb service install` refuses a control character in an option: a
  newline could add a line of its own to the systemd unit (#2948).
- A store whose catalog gives a collection or an index a table that is not one
  of its own is refused by name. The server took such a table, its own catalog
  even, as the collection (#2960).
- A panic while answering the old `OP_QUERY` handshake is answered as an
  internal error, as in any other command (#1781).
- Two numbers near the int64 limits in one date string wrap, as in `mongod`;
  a debug build panicked (#1784).
- The crates.io publishing script stops when a crate version it would skip as
  already published belongs to somebody else (#2607).
