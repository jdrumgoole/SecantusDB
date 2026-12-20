# secantus-admin

The admin console the SecantusDB servers serve on a second port: its HTTP server, token gate, page templates and static files.

**Internal to [SecantusDB](https://github.com/jdrumgoole/SecantusDB).** This crate is an
implementation detail of the SecantusDB Rust servers, published so they can be
built from crates.io. It carries **no semver promise**: any release may change
its API. Depend on `secantus-mdb` instead.

## Third-party files

`static/js/` carries htmx, Alpine.js and Chart.js as their projects publish
them, each under its own licence (0BSD, MIT and MIT).

## Licence

GPL-2.0-only.
