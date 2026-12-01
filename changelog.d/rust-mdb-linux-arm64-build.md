### The Rust MongoDB server builds for Linux arm64 with GCC's default flags

The vendored snappy uses arm64's CRC32 instructions, which GCC leaves off by
default, so `secantusd-mdb` did not compile on Linux arm64 without
`-march=armv8.2-a` set by hand. The build now asks for those instructions
itself.

#### Fixed

- `secantus-compressors`, `CMakeLists.txt`: snappy is compiled with
  `-march=armv8-a+crc` on Linux arm64. Fixes RM-921. No test: CI has no Linux
  arm64 lane. Checked by cross-compiling the whole of `secantusd-mdb` with
  GCC 13.4 (2026-12-01). It was not run on arm64, and the `CMakeLists.txt`
  build was not built there.
