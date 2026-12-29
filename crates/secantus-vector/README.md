# secantus-vector

The vector search half of SecantusDB's servers, with no storage engine and no
wire protocol in it:

- `distance`: L2, inner product, cosine and L1 kernels over little-endian
  `f32` values at any alignment, chosen at run time (AVX-512, AVX2 with FMA,
  NEON, or plain Rust);
- `hnsw` and `ivfflat`: pgvector's index algorithms over a trait that reads
  and writes the index's nodes.

`secantusd-pg` uses it for `CREATE EXTENSION vector`. Internal to SecantusDB:
no semver promise.
