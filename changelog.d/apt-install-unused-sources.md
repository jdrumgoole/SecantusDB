### CI: an apt source no job needs can no longer fail a job

The runner image ships `packages.microsoft.com` as an apt source. On
2026-11-27 it answered `403 Forbidden` on all three attempts of the
`apt-install` action in two runs. `apt-get update` exited 100 each time, so
the jobs failed before any test ran and the batch landers read them as red.

#### Fixed

- The `apt-install` action now moves aside source files that name only
  `packages.microsoft.com` before its first `apt-get update`; no job
  installs from it. A file that also names another repository is kept, and
  a failure in any remaining source still fails the update.
  Fixes RM-835 (tests/test_apt_unused_sources.py::test_only_the_microsoft_sources_are_disabled).
