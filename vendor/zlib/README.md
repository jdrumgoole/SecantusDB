# zlib 1.3.2, as mongod builds it

Copied unmodified from mongo **r8.2.11**'s `src/third_party/zlib`
(commit `3173cdbda3516e78038bceee2fc818a533f36be5`; every file's git blob
checked against that tree), trimmed to the files mongo's `BUILD.bazel`
compiles, that `BUILD.bazel`, and zlib's own `README`, which carries its
licence (mongo's directory has no separate `LICENSE`). mongod links this
zlib on every platform, and its WiredTiger offers `block_compressor=zlib`
from it; SecantusDB builds WiredTiger's own zlib extension against this
copy in every build, Windows included (RM-10013; Joe's decision of
2026-12-14, extending that of 2026-11-19 for snappy and zstd).

Never edit these files. To refresh, copy the directory whole from a newer
mongo tree and update this note.
