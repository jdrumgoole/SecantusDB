### `buildInfo` describes the macOS system it runs on

On macOS, `mongod` adds a `macOS` block to `buildInfo`. It gives the product version, kernel release and kernel version of the system the server is running on, not the one it was built on. The Rust MongoDB server now reads the same three values from the kernel and reports them in the same position. The block also appears in `local.startup_log` and the diagnostic data, as it does on `mongod`. Nothing changes on other platforms.

#### Fixed

- `buildInfo` has mongod's `macOS` block on macOS: `osProductVersion`, `osRelease` and `version`. Fixes RM-923 (tests/backlog/test_rm_040_split.py::test_build_info_names_the_macos_target).
- `buildInfo`'s `buildEnvironment.target_os` is `macOS` on macOS, as mongod names it, not `macos`. Fixes RM-958 (tests/backlog/test_rm_040_split.py::test_build_info_names_the_macos_target_os).
