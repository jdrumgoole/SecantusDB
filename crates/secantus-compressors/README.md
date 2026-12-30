# secantus-compressors

The snappy 1.1.10, zstd 1.5.5 and zlib 1.3.2 libraries,
the releases mongod 8.2 has, compiled from `vendor/snappy`,
`vendor/zstandard` and `vendor/zlib`, whose READMEs say where the sources
came from. WiredTiger's builtin snappy, zstd and zlib compressor
extensions call them, so SecantusDB stores are compressed exactly as
mongod's are, on every platform.

Linking this crate links the three static libraries. Its build script also
publishes their include directories to dependants (`DEP_SECANTUS_COMPRESSORS_SNAPPY_INCLUDE`,
`DEP_SECANTUS_COMPRESSORS_ZSTD_INCLUDE`, `DEP_SECANTUS_COMPRESSORS_ZLIB_INCLUDE`), which `secantus-wiredtiger-sys` uses
to configure WiredTiger.

Internal to SecantusDB: no semver promise.
