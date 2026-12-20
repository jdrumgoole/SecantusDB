### CI drives the admin console in a real browser

The admin console's tests asked for its pages over HTTP with the standard
library, which cannot see what only a browser does; every form of the console
was once refused in Chromium while those tests passed.

#### Added

- `tests/test_rust_admin_console_browser.py`: headless Chromium (Playwright)
  against the real `secantusd-mdb`. It creates a collection from the form,
  inserts from the Insert page, edits a document in the modal, has a save
  refused and reads the refusal in the modal, deletes a document whose `_id`
  holds quotes after typing it, and under `--auth` fails a login, signs in,
  signs out and is refused a write as a read-only user. Each result is read
  back with pymongo, and a script error or a dialog on any page fails the
  test.
- The `mdb-binary (live)` CI job installs Chromium and runs it on every pull
  request, with `SECANTUS_REQUIRE_BROWSER=1`, under which a missing browser
  is a failure and not a skip.

#### Fixed

- A page of the admin console could stall in a browser. The console's HTTP
  library (`tiny_http` 0.12) could hand two connections that arrived
  together to one thread of its pool, and the second was answered only when
  some other connection closed; a browser opens six at once and keeps them
  open (measured: eight connections held for 3 s, one answer took 3.011 s;
  a page load timed out in CI's Chromium). The console now has a listener of
  its own, a thread for each connection, one request a connection: the same
  measurement's slowest answer is 23 ms. It refuses what it cannot read
  exactly (a chunked body, two `Content-Length`s, a folded header, a head
  over 64 KiB) rather than guess. `tiny_http` is no longer a dependency.
