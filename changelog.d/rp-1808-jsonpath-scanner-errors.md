### Rust PG server: a jsonpath scanner error reads as PostgreSQL's

A jsonpath literal the scanner refuses now reports the scanner's own
message at the text of the rule that refused it, as `jsonpath_yyerror`
does, where it used to say `syntax error, ...` and quote the whole input.

#### Fixed

- The scanner is a port of `jsonpath_scan.l`'s rules: a number with one
  trailing character is `trailing junk after numeric literal` at that text
  (`'1a'`, `'1.5e3x'`), `1e+` is `invalid numeric literal`, a run of name
  characters longer than any number is a name (`'1ab'`), a bad `\u` or `\x`
  escape is reported at the escape, and an unterminated string or comment
  at the end of the input. A syntax error after a name is at the blank
  that ended it, or at the end of the input; one at a string at its `"`.
- A numeric literal `numeric_in` cannot hold (`'$.a[1.5e999999]'`) is
  22003 `value overflows numeric format`, not a 42601.

Fixes RP-1808 (tests/backlog/test_rp_jsonpath_input_errors.py::test_jsonpath_scanner_error_text)
