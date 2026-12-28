### The compression tests pass in a stock dev venv

`./inv sync` now installs pymongo's snappy and zstd compressors (`python-snappy`, and `backports.zstd` below Python 3.14), so `tests/test_wire_compression_vs_mongod.py` runs its snappy and zstd round trips locally as CI does, instead of pymongo silently sending uncompressed traffic.

#### Fixed

- The dev dependency group carries the compressor libraries pymongo needs; the two round-trip cases failed on every local gate on main.
