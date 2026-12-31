# snappy 1.1.10

From `snappy_1.1.10.orig.tar.gz`, sha256
`49d831bffcc5f3d01482340fe5af59852ca2fe76c3e05df0e67203ebbe0f1d90`: the library's sources, its
licence (`COPYING`), `AUTHORS`, and the templates of `config.h` and `snappy-stubs-public.h`, which
`crates/secantus-compressors/build.rs` fills in for the target.

One change, `patches/0001-crc32c-hash-without-the-instruction.patch`. The release hashes with CRC-32C
where the CPU has the instruction and with a multiplication elsewhere, so the two write different
bytes. With the patch a table computes the CRC, and every target writes the same bytes.
