# ICU4C 57.1, the part collation needs

Do not upgrade: sort keys are stored in indexes, and another release orders differently.

| archive | sha256 |
| --- | --- |
| `icu_57.1.orig.tar.gz` (the release) | `ff8c67cb65949b1e7808f2359f2b80f722697048e90e7cfc382ec1fe229e9581` |
| `icu_57.1-6.debian.tar.xz` (Debian's patches) | `9c1239e6c395aa44880617a8f67f1f9936a9536ad0c85b8c0ceedf4c0bf40819` |

| here | from |
| --- | --- |
| `source/common`, `source/i18n`, `source/stubdata` | `icu/source/` of the release, with the patches below |
| `LICENSE`, `license.html` | `icu/` of the release |
| `patches/debian/` | `debian/patches/` of Debian's archive, only the hunks for files in `common`, with LF line ends |
| `patches/*.patch` | ours |
| `data/icudt57l.dat`, `data/icudt57b.dat` | `trim_icu_data.py`, from `icu/source/data/in/icudt57l.dat` of the release |
| `trim_icu_data.py` | ours |

**Sources.** The files `crates/secantus-icu/build.rs` compiles and every header they name on any
platform: 88 of the 381 in ICU's makefiles, found by following the symbols from the crate's shim.

**Patches**, applied in this order with `patch -p1`:

| patch | why |
| --- | --- |
| `debian/CVE-2016-6293` | `uloc_acceptLanguageFromHTTP` left a buffer without its NUL |
| `debian/CVE-2016-7415` | a long locale string overflowed the stack in `Locale` |
| `debian/CVE-2017-7867_CVE-2017-7868` | heap overflow in `utext`'s UTF-8 access |
| `0001-no-null-memcmp` | `memcmp(NULL, NULL, 0)` lets a compiler assume the pointers are not null |
| `0002-no-null-collator-reference` | a failed open bound a reference to a null collator |
| `0003-unsigned-cache-hash` | signed overflow in a cache key's hash |

Debian's other security patches are for the layout engine, which is not here. gcc 13 and clang 18
compile the release as C++17 without a fix; ours are what the sanitizers reported.

**Data.** The two files are the same data in each byte order. To make them again (a minute):

    python3 trim_icu_data.py icu_57.1.orig.tar.gz

They hold the root collation and 109 locales. One of these, `af`, is not in the release: the
script says why, and what stands in for it.
