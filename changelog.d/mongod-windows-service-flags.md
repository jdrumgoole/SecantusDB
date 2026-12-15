### mongod's Windows service flags and `--logpath`

`secantusd-mdb --install` registers a Windows service the way `mongod
--install` does, so a script written for mongod's flags works unchanged.

#### Added

- mongod's Windows Service Control Manager options: `--install`,
  `--reinstall`, `--remove`, `--serviceName`, `--serviceDisplayName`,
  `--serviceDescription`, `--serviceUser` and `--servicePassword`, as
  mongod 8.2.11 implements them. The service runs this binary with the
  command line given (minus the service options) plus `--service`, and is
  not started until `net start`. `--install` without a log file exits 2
  and with a relative `--dbpath` exits 1, with mongod's messages; a
  refusal from the Service Control Manager (a prompt that is not elevated,
  a service that is not there) exits 20. The default service name is
  `secantusd-mdb`, the one `service install` registers, not mongod's
  `MongoDB`.
- mongod's `--logpath` and `--logappend`: the server's output goes to the
  file, an existing one renamed aside with the UTC time unless
  `--logappend` is given, and `getCmdLineOpts` reports them under
  `systemLog`. `logRotate` then rotates the file as mongod does: renamed
  `<path>.<UTC time>` and a new one opened, failing with 37
  `FileRenameFailed` when that name is taken (a second rotation within
  the second), as mongod's does
  (tests/mongod_live/test_logpath_and_rotation.py).

Fixes RM-10021 (tests/backlog/test_rm_windows_service_options.py::test_an_install_is_refused_as_mongod_refuses_it,
and its sibling in that file; the install cycle in
tests/test_rust_binary_smoke.py::test_mongods_install_flags_make_a_service,
which runs on CI's elevated Windows runner).
