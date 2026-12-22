# secantus-admin

`secantus-mdb-admin`: the admin console for a
[SecantusDB](https://github.com/jdrumgoole/SecantusDB) MongoDB server
(`secantusd-mdb`). A program of its own: it connects to a running server
over the MongoDB wire protocol, as a driver does, and serves web pages for
browsing and administering it.

```bash
cargo install secantus-admin --version 0.5.3-beta.200   # a pre-release: cargo needs the version
secantus-mdb-admin mongodb://127.0.0.1:27017
# admin console on http://127.0.0.1:53212/?t=TOKEN
```

Its options, pages and security notes:
https://secantusdb.com/docs/admin.html

The library half of the crate (the HTTP server, token gate, page templates
and static files behind the binary) carries **no semver promise**: any
release may change its API.

## Third-party files

`static/js/` carries htmx, Alpine.js and Chart.js as their projects publish
them, each under its own licence (0BSD, MIT and MIT).

## Licence

GPL-2.0-only.
