### The admin console's install command names its version

`cargo install secantus-admin` was the command the crate's README gave for
getting `secantus-mdb-admin`. Every release so far is a pre-release, which
cargo installs only when the version is named, so the bare command picks the
empty `0.0.0` crate that claims the name. The README now gives the version,
and `./inv rust-version-bump` moves it with the MongoDB server's line, as it
already does for `cargo install secantus-mdb`.

#### Fixed

- `crates/secantus-admin/README.md`: `cargo install secantus-admin --version
  <version>`.
- `scripts/rust_version_bump.py`: the admin console's install command is
  rewritten on a bump and checked by `--check`
  (`tests/test_rust_version_bump.py::test_the_admin_console_is_installed_at_the_mongodb_line_version`).
