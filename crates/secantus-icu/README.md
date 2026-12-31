# secantus-icu

ICU 57.1 collation for SecantusDB: open a locale's collator, compare strings,
make sort keys. ICU's order and sort-key bytes change between releases, and
sort keys are stored in indexes, so the release is fixed.

`build.rs` compiles the parts of the release that collation needs
(`vendor/icu4c-57.1`, whose README says where each file came from) and embeds
its locale data. The tests compare it with answers recorded from a running
mongod 8.2.11.

Internal to SecantusDB: no semver promise. ICU is under the ICU license
(`icu4c-57.1/LICENSE`).
