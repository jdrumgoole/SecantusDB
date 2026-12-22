### LIKE and ILIKE match across a newline

The Rust PostgreSQL server's `LIKE` / `ILIKE` now treat a newline as any
other character, as PostgreSQL's `MatchText` does: `%` and `_` match it, and
the pattern must span the whole text, so `E'a\nb' LIKE '%b'` is true and
`E'a b\n' LIKE '%b'` is false, in a WHERE and in an expression.

#### Fixed

- The lowered regex wrote `%` and `_` as `.*` and `.`, which stop at a
  newline, and ended in `$`, which the `$regex` filter's PCRE also matches
  before a final newline. It now writes `(?s:.*)`, `(?s:.)` and `\z`; the
  literal-prefix readers still stop at the first wildcard.

Fixes RP-1709 (tests/backlog/test_rp_found_rp798.py::test_like_matches_across_a_newline)
