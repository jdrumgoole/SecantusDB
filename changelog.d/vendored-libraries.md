### ICU, snappy, zstd and zlib are built from their own releases

The versions stay the same (ICU 57.1, snappy 1.1.10, zstd 1.5.5, zlib
1.3.2), and so do sort keys, collation order and compressed bytes. ICU now
builds 88 source files in place of about 800, with Debian's security fixes
for this release. Each directory under `vendor/` has a README that says
where its files came from.

#### Changed

- `crates/secantus-icu` and `crates/secantus-compressors`: new build scripts
  and tests. Collation is tested against answers recorded from mongod 8.2.11
  (`tests/fixtures/mongod_recorded/collation.jsonl`).
- `vendor/icu4c-57.1/trim_icu_data.py` makes the locale data from ICU's
  release.
- snappy writes the same bytes on a CPU with no CRC instruction as on one
  with it.
