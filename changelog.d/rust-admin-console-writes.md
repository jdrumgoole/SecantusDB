### The admin console writes: collections, documents and the insert page

The console `secantusd-mdb --admin-port` serves could only be read. It now
has the Python console's write pages, the second slice of
`tasks/plan-rust-admin-ui.md`. A database's page creates a collection (with
any options `create` takes), modifies one (`collMod`) and renames one, to
another database too. A collection's page edits and deletes a document, each
in a modal, the delete after its `_id` has been typed. The insert page
inserts one document, a JSON array of them, or one a line.

A document is edited as canonical Extended JSON, the form in which every
value names its type (`{"$numberInt": "5"}`, `{"$numberLong": "5"}`,
`{"$numberDouble": "5.0"}`), so a document saved untouched is stored byte for
byte as it was and an edit changes only what was edited. The relaxed form may
be typed: a bare number is an `int32` when it fits, an `int64` when it does
not, and a double when it has a fraction or an exponent.

A save replaces the document the editor was opened on and nothing else. It
cannot create a document or change an `_id`, and if the document was deleted
or changed by anyone else while the editor was open the save is refused
(status 409) and what was typed is kept in the editor: the stored document is
compared with the one the editor loaded, and compared again by the `update`
that replaces it, so nothing is overwritten unseen. The Python console
overwrote whatever was there.

What the server refuses (a duplicate key, a document its validator rejects, a
name that is not a namespace, an option `create` does not have) is shown on
the page or in the modal in the server's words, with status 400, and is never
reported as done. That includes a write error inside a reply that says
`ok: 1`: an insert of several documents that fails part-way says how many
went in. Names are passed to the server as typed, not trimmed: the server is
the judge of a namespace.

Every request that changes something must carry the console's token in the
`X-Admin-Token` header or in a hidden form field; the cookie a browser
attaches by itself is not enough, so another site cannot make the operator's
browser write. The pages do this themselves. On a server started with
`--auth` a write runs as the logged-in user, as the pages that read do: a
user who may only read gets the server's refusal with status 403, and without
a session there is no write at all.

#### Added

- Routes: `POST /db/{db}/collections`, `POST /db/{db}/{coll}/collmod`,
  `POST /db/{db}/{coll}/rename`, `GET /db/{db}/{coll}/docs/{id}/edit`,
  `POST /db/{db}/{coll}/docs/{id}`,
  `GET /db/{db}/{coll}/docs/{id}/delete-confirm`,
  `DELETE /db/{db}/{coll}/docs/{id}`, `GET /insert`,
  `GET /insert/_collections` and `POST /insert`. The sidebar links Insert.
- A request that carries the token may have a body of up to 32 MiB (the
  documents of an insert or an edit); one that does not is still read to
  64 KiB at most.

#### Changed

- An address asked with a method it does not take answers 405 with the
  methods it does take in `Allow` (`POST` for `/db/{db}/{coll}/rename`, say),
  where every method but `GET` and `HEAD` used to answer 405 with
  `Allow: GET, HEAD`.
- An error on a request htmx made (a modal's button) is shown as a modal, not
  as a whole page inside the element being filled, and a refusal bound for a
  modal is displayed: htmx on its own drops the body of a 4xx reply.

#### Fixed

- The delete confirmation compares what was typed with the document's `_id`
  read from a data attribute. The Python console's template wrote the `_id`
  into a script expression, where an `_id` containing a quote ended the
  string and the rest of it ran as script in the operator's browser.

Tests: `crates/secantus-admin` (unit tests and `tests/console.rs`, over a
fake backend), `crates/secantus-server/tests/admin.rs` (writes under
`--auth`) and `tests/test_rust_admin_console.py` (each write against the real
binary, read back with pymongo).

#### Fixed

- The console's forms work in a browser. Chrome hides the origin of a form
  submitted from a page served `Referrer-Policy: no-referrer` (`Origin:
  null`, with `Sec-Fetch-Site: same-origin`), and the write check read that
  as another origin, so every form was refused with 403, the login under
  `--auth` among them. A hidden origin is now accepted when, and only when,
  `Sec-Fetch-Site` says same-origin. Found by driving the pages in
  Chromium; the tests now send a form with the headers a browser sends.
