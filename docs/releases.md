# MongoDB server releases

The MongoDB server releases on its **own version line**, independent of the
PostgreSQL server's (the PyPI wheel takes this server's version; see
[Versioning](servers.md#versioning) for all three). A release is a
`secantusdb-v<crate-version>` tag (e.g. `secantusdb-v0.5.3-beta.199`), which
triggers a workflow that:

1. asserts the tag matches the lockstep crate version (a fat-fingered tag
   cannot ship a wrong-versioned binary),
2. builds static-WiredTiger archives for `x86_64-unknown-linux-gnu`,
   `aarch64-apple-darwin` and `x86_64-pc-windows-msvc`, each holding
   `secantusd-mdb` and, from 0.5.3-beta.200, the [admin console](admin.md)
   `secantus-mdb-admin`,
3. smoke-tests each archive — the binary is booted and a full `pymongo`
   CRUD round-trip runs against it,
4. attaches `tar.gz` + `.sha256` pairs to a GitHub **pre-release** named
   after the tag.

Find them on the
[binary-releases listing](https://github.com/jdrumgoole/SecantusDB/releases?q=secantusdb-v&expanded=true)
(the `secantusdb-v*` tags; `secantusd-pg-v*` tags are the PostgreSQL
server's). [Installation](installation.md#prebuilt-binaries) shows how to
download, verify and run an archive.

## Version scheme

`0.MAJOR.PATCH-beta.N` (SemVer pre-release), carried in lockstep across
every crate the MongoDB server is built from. Most releases increment `N`; a
patch (or minor/major) bump resets the beta label to `.0`. The canonical
embedded value is `secantus_server::VERSION`, surfaced as
`buildInfo.secantusVersion` over the wire, and `secantusd-mdb --version` on
the CLI.

## Platform matrix

| Target | Status |
| --- | --- |
| `x86_64-unknown-linux-gnu` | ✅ prebuilt archive |
| `aarch64-apple-darwin` | ✅ prebuilt archive |
| `x86_64-pc-windows-msvc` | ✅ prebuilt archive (`.tar.gz`, plus a `.zip` from the release after 0.5.3-beta.197; static CRT; built with PGO from 0.5.3-beta.200) |
| musl-static Linux, `aarch64` Linux | documented follow-ons |
