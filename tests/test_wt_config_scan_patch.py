"""`cmake/patch_wt_config_scan.py` -- the WiredTiger patch that reads a
configuration string once where stock code reads it once per setting.

Every table's settings go through this code as it is opened and as a
checkpoint records it, so the patch may change nothing but the time. The two
versions of the vendored `config.c` and of `__wt_config_collapse` are compiled
here, each with the few helpers they call, and must give the same answers,
errors included, on real strings and on some twenty thousand made ones.
"""

from __future__ import annotations

import random
import shutil
import subprocess
import sys
from pathlib import Path

import pytest

REPO = Path(__file__).resolve().parent.parent
SCRIPT = REPO / "cmake" / "patch_wt_config_scan.py"
CONFIG = REPO / "vendor" / "wiredtiger" / "src" / "config"
FILES = ("config.c", "config_collapse.c")
MARKER = "/* secantus-patch: read a configuration string once */"

# What the two files need of WiredTiger, whose own headers want a configured
# build. The structures are `wiredtiger.h`'s and `config.h`'s.
INTERNAL_H = r"""
#pragma once
#include <errno.h>
#include <stdarg.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#define WT_NOTFOUND (-31803)
#define WT_CLEAR(s) memset(&(s), 0, sizeof(s))
typedef struct { char error[8192]; } WT_SESSION_IMPL;
typedef struct {
    const char *str; size_t len; int64_t val;
    enum { WT_CONFIG_ITEM_STRING, WT_CONFIG_ITEM_BOOL, WT_CONFIG_ITEM_ID,
        WT_CONFIG_ITEM_NUM, WT_CONFIG_ITEM_STRUCT } type;
} WT_CONFIG_ITEM;
typedef struct {
    WT_SESSION_IMPL *session; const char *orig, *end, *cur;
    int depth, top; const int8_t *go;
} WT_CONFIG;
typedef struct { const void *data; size_t size; void *mem; size_t memsize; } WT_ITEM;
#define WT_PTRDIFFT_FMT "td"
#define WT_DECL_RET int ret = 0
#define WT_DECL_ITEM(i) WT_ITEM *i = NULL
#define WT_CONFIG_ITEM_STATIC_INIT(n) static const WT_CONFIG_ITEM n = {"", 0, 0, WT_CONFIG_ITEM_NUM}
#define WT_RET(a) do { int r_; if ((r_ = (a)) != 0) return (r_); } while (0)
#define WT_ERR(a) do { if ((ret = (a)) != 0) goto err; } while (0)
#define WT_RET_NOTFOUND_OK(a) \
    do { int r_; if ((r_ = (a)) != 0 && r_ != WT_NOTFOUND) return (r_); } while (0)
#define WT_RET_MSG(s, e, ...) \
    do { snprintf((s)->error, sizeof((s)->error), __VA_ARGS__); return (e); } while (0)
#define WT_ERR_MSG(s, e, ...) \
    do { snprintf((s)->error, sizeof((s)->error), __VA_ARGS__); ret = (e); goto err; } while (0)
#define WT_STRING_LIT_MATCH(s, b, l) \
    ((l) == sizeof("" s "") - 1 && strncmp("" s "", b, sizeof("" s "") - 1) == 0)
#define WT_CONFIG_LIT_MATCH(s, c) WT_STRING_LIT_MATCH(s, (c).str, (c).len)
#define WT_CONFIG_PRESERVE_QUOTES(s, i) \
    do { if ((i)->str[(i)->len] == '"') { (i)->str -= 1; (i)->len += 2; } } while (0)
void __wt_config_initn(WT_SESSION_IMPL *, WT_CONFIG *, const char *, size_t);
void __wt_config_init(WT_SESSION_IMPL *, WT_CONFIG *, const char *);
int __wt_config_next(WT_CONFIG *, WT_CONFIG_ITEM *, WT_CONFIG_ITEM *);
int __wti_config_get(WT_SESSION_IMPL *, const char **, WT_CONFIG_ITEM *, WT_CONFIG_ITEM *);
int __wt_config_gets(WT_SESSION_IMPL *, const char **, const char *, WT_CONFIG_ITEM *);
int __wt_config_getones(WT_SESSION_IMPL *, const char *, const char *, WT_CONFIG_ITEM *);
int __wt_config_subgetraw(WT_SESSION_IMPL *, WT_CONFIG_ITEM *, WT_CONFIG_ITEM *, WT_CONFIG_ITEM *);
int __wt_config_collapse(WT_SESSION_IMPL *, const char **, char **);
static inline int __wt_buf_grow(WT_SESSION_IMPL *s, WT_ITEM *b, size_t size) {
    (void)s;
    if (size > b->memsize) {
        b->mem = realloc(b->mem, size);
        b->memsize = size;
        b->data = b->mem;
    }
    return (0);
}
static inline int __wt_scr_alloc(WT_SESSION_IMPL *s, size_t size, WT_ITEM **b) {
    *b = calloc(1, sizeof(WT_ITEM));
    return (__wt_buf_grow(s, *b, size));
}
static inline void __wt_scr_free(WT_SESSION_IMPL *s, WT_ITEM **b) {
    (void)s;
    if (*b != NULL)
        free((*b)->mem);
    free(*b);
    *b = NULL;
}
static inline int __wt_buf_catfmt(WT_SESSION_IMPL *s, WT_ITEM *b, const char *fmt, ...) {
    char one[65536];
    va_list ap;
    va_start(ap, fmt);
    int n = vsnprintf(one, sizeof(one), fmt, ap);
    va_end(ap);
    WT_RET(__wt_buf_grow(s, b, b->size + (size_t)n + 1));
    memcpy((char *)b->mem + b->size, one, (size_t)n + 1);
    b->size += (size_t)n;
    return (0);
}
static inline int __wt_strndup(WT_SESSION_IMPL *s, const void *p, size_t n, char **out) {
    (void)s;
    *out = calloc(1, n + 1);
    memcpy(*out, p, n);
    return (0);
}
"""

# One case a line: configuration strings, a tab between them. Of each: what
# the first one's settings are, each key looked up, and the collapsed string.
MAIN_C = r"""
#include "wt_internal.h"
static char line[1 << 20];
static void item(const char *what, const WT_CONFIG_ITEM *i) {
    printf(" %s%d<%.*s>%lld", what, (int)i->type, (int)i->len, i->str, (long long)i->val);
}
int main(void) {
    while (fgets(line, sizeof(line), stdin) != NULL) {
        static const char *asked[] = {"a", "bb", "log", "log.a", "log.a.bb", "app_metadata", "c1"};
        WT_SESSION_IMPL session = {{0}};
        const char *cfg[8] = {NULL};
        WT_CONFIG conf;
        WT_CONFIG_ITEM k, v;
        char *out = NULL, *p = line;
        int n = 0, ret;
        line[strcspn(line, "\n")] = '\0';
        for (cfg[n++] = p; (p = strchr(p, '\t')) != NULL; cfg[n++] = p)
            *p++ = '\0';
        __wt_config_init(&session, &conf, cfg[0]);
        while ((ret = __wt_config_next(&conf, &k, &v)) == 0) {
            item("k", &k);
            item("v", &v);
        }
        printf(" end %d %s\n", ret, session.error);
        for (size_t i = 0; i < sizeof(asked) / sizeof(asked[0]); ++i) {
            session.error[0] = '\0';
            if ((ret = __wt_config_gets(&session, cfg, asked[i], &v)) == 0)
                item(asked[i], &v);
            else
                printf(" %s %d %s", asked[i], ret, session.error);
        }
        ret = __wt_config_collapse(&session, cfg, &out);
        printf("\n collapsed %d %s\n", ret, out == NULL ? "" : out);
        free(out);
    }
    return (0);
}
"""

REAL = (
    "access_pattern_hint=none,allocation_size=4KB,app_metadata=(formatVersion=1),"
    "assert=(commit_timestamp=none,durable_timestamp=none,read_timestamp=none,"
    "write_timestamp=off),block_allocation=best,block_compressor=snappy,"
    'checkpoint=(WiredTigerCheckpoint.7=(addr="018081e4b1f7a5fd8281e4d3a7e6ad8381e4",order=7,'
    "time=1767000000,size=16384,newest_start_durable_ts=0,next_page_id=0)),"
    'checkpoint_backup_info=,checkpoint_lsn=(3,2816),checksum=on,collator="",columns=,'
    "encryption=(keyid=,name=),format=btree,id=17,key_format=q,log=(enabled=true),"
    'memory_page_max=10m,split_pct=90,value_format="u",version=(major=1,minor=1)'
)


def _compile(source: Path, out: Path) -> Path:
    cc = shutil.which("cc") or shutil.which("clang") or shutil.which("gcc")
    if cc is None:
        pytest.fail("no C compiler, which building this repository needs too")
    source.joinpath("wt_internal.h").write_text(INTERNAL_H)
    source.joinpath("main.c").write_text(MAIN_C)
    # The merge that follows it in the file is not patched.
    collapse = source / "config_collapse.c"
    text = collapse.read_text()
    collapse.write_text(text[: text.index("/*\n * We need a character that can't appear")])
    subprocess.run(
        [cc, "-std=gnu11", "-O2", "-g", "-o", str(out)]
        + [str(source / f) for f in ("main.c", *FILES)],
        check=True,
        cwd=source,
    )
    return out


def _run(target: Path) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [sys.executable, str(SCRIPT), str(target)], capture_output=True, text=True, check=False
    )


@pytest.fixture
def source(tmp_path: Path) -> Path:
    if not (CONFIG / FILES[0]).exists():
        pytest.fail("vendor/wiredtiger is not checked out; the patch cannot be checked")
    target = tmp_path / "patched"
    target.mkdir()
    for name in FILES:
        shutil.copy(CONFIG / name, target / name)
    return target


@pytest.mark.parametrize("name", FILES)
def test_it_applies_to_the_vendored_source_and_only_once(source: Path, name: str) -> None:
    file = source / name
    assert MARKER not in file.read_text()
    first = _run(file)
    assert first.returncode == 0, first.stderr
    patched = file.read_text()
    assert patched.count(MARKER) == 1
    second = _run(file)
    assert second.returncode == 0
    assert "already patched" in second.stdout
    assert file.read_text() == patched


def test_a_source_it_does_not_know_is_left_as_it_was(source: Path) -> None:
    file = source / "config.c"
    changed = file.read_text().replace("conf->go = gobare;", "conf->go = (gobare);", 1)
    file.write_text(changed)
    result = _run(file)
    assert result.returncode == 1
    assert "anchor found" in result.stderr
    assert file.read_text() == changed


def _value(rng: random.Random, depth: int) -> str:
    kind = rng.randrange(9)
    if kind < 3 and depth < 3:
        a, b = rng.choice(("()", "[]", "{}"))
        return a + _config(rng, depth + 1) + b
    return rng.choice(
        (
            "",
            "true",
            "false",
            "10MB",
            "-4",
            "99999999999999999999",
            "3x",
            '"quoted, with = and )"',
            '"esc \\" \\\\ \\u00e9"',
            '"caf\u00e9 \u20ac \U0001f600"',
            "a/b.c:d%e",
            "none",
            "7K",
        )
    )


def _config(rng: random.Random, depth: int = 0) -> str:
    parts = []
    for _ in range(rng.randrange(7)):
        key = rng.choice(
            ("a", "bb", "log", "log.a", "log.a.bb", "app_metadata", "c1", '"a"', "5", "x-y", "")
        )
        parts.append(key + rng.choice(("=", "=", "=", ":", "", " = ")) + _value(rng, depth))
    return rng.choice((",", ",", ", ")).join(parts) + rng.choice(("", "", ","))


def _damaged(rng: random.Random, text: str) -> str:
    if not text or rng.random() < 0.9:
        return text
    at = rng.randrange(len(text))
    return text[:at] + rng.choice(("", '"', "(", ")", "\\", "!", "\x01", ",", "=")) + text[at + 1 :]


def test_the_patched_code_answers_as_the_stock_code_does(source: Path, tmp_path: Path) -> None:
    stock = tmp_path / "stock"
    shutil.copytree(source, stock)
    for name in FILES:
        assert _run(source / name).returncode == 0
    programs = [_compile(d, tmp_path / f"{d.name}.out") for d in (stock, source)]

    rng = random.Random(20261231)
    cases = [
        [REAL, "checkpoint=()", "checkpoint_backup_info=()", "live_restore="],
        [REAL, "", REAL],
        ["", "not ( balanced"],
        *(
            [_damaged(rng, _config(rng)) for _ in range(rng.randrange(1, 5))]
            for _ in range(20_000)
        ),
    ]
    given = "".join("\t".join(case) + "\n" for case in cases).encode()
    answers = [
        subprocess.run([str(p)], input=given, capture_output=True, check=True).stdout
        for p in programs
    ]
    stock_lines, patched_lines = (a.split(b"\n") for a in answers)
    assert len(stock_lines) == 3 * len(cases) + 1
    collapsed = [line for line in stock_lines if line.startswith(b" collapsed")]
    assert sum(line.startswith(b" collapsed 0 ") for line in collapsed) > len(cases) // 5
    assert sum(line.startswith(b" collapsed 22") for line in collapsed) > len(cases) // 20
    for i, (a, b) in enumerate(zip(stock_lines, patched_lines, strict=True)):
        assert a == b, cases[i // 3]
