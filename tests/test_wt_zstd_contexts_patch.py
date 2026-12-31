"""`cmake/patch_wt_zstd_contexts.py` -- the WiredTiger patch that makes a zstd
context when one is first wanted, not fifty of each kind at every open.

The script must apply to the vendored source as it is today, be a no-op the
second time, and refuse to write a file it could only half patch. The patched
compressor itself is run here over a stub of WiredTiger's extension API:
several threads compress and decompress through one pool, get back what they
gave, and make no more contexts than threads.
"""

from __future__ import annotations

import shutil
import subprocess
import sys
from pathlib import Path

import pytest

REPO = Path(__file__).resolve().parent.parent
SCRIPT = REPO / "cmake" / "patch_wt_zstd_contexts.py"
VENDOR = REPO / "vendor"
SOURCE = VENDOR / "wiredtiger" / "ext" / "compressors" / "zstd" / "zstd_compress.c"
MARKER = "/* secantus-patch: a zstd context is made when first wanted */"

STUB = r"""
#include <pthread.h>
#include <stdlib.h>
#include <string.h>
#include <errno.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#define ZSTD_STATIC_LINKING_ONLY
#include <zstd.h>
typedef struct { int unused; } WT_SESSION;
typedef struct { int unused; } WT_CONFIG_ARG;
typedef struct { const char *str; size_t len; long val; int type; } WT_CONFIG_ITEM;
typedef struct __wt_config_parser {
    int (*next)(struct __wt_config_parser *, WT_CONFIG_ITEM *, WT_CONFIG_ITEM *);
    int (*close)(struct __wt_config_parser *);
} WT_CONFIG_PARSER;
typedef struct { pthread_mutex_t m; } WT_EXTENSION_SPINLOCK;
typedef struct __wt_extension_api WT_EXTENSION_API;
struct __wt_extension_api {
    int (*err_printf)(WT_EXTENSION_API *, WT_SESSION *, const char *, ...);
    const char *(*strerror)(WT_EXTENSION_API *, WT_SESSION *, int);
    int (*config_get)(
      WT_EXTENSION_API *, WT_SESSION *, WT_CONFIG_ARG *, const char *, WT_CONFIG_ITEM *);
    int (*config_parser_open)(
      WT_EXTENSION_API *, WT_SESSION *, const char *, size_t, WT_CONFIG_PARSER **);
    int (*spin_init)(WT_EXTENSION_API *, WT_EXTENSION_SPINLOCK *, const char *);
    void (*spin_destroy)(WT_EXTENSION_API *, WT_EXTENSION_SPINLOCK *);
    void (*spin_lock)(WT_EXTENSION_API *, WT_SESSION *, WT_EXTENSION_SPINLOCK *);
    void (*spin_unlock)(WT_EXTENSION_API *, WT_SESSION *, WT_EXTENSION_SPINLOCK *);
};
typedef struct __wt_compressor WT_COMPRESSOR;
struct __wt_compressor {
    int (*compress)(
      WT_COMPRESSOR *, WT_SESSION *, uint8_t *, size_t, uint8_t *, size_t, size_t *, int *);
    int (*decompress)(
      WT_COMPRESSOR *, WT_SESSION *, uint8_t *, size_t, uint8_t *, size_t, size_t *);
    int (*pre_size)(WT_COMPRESSOR *, WT_SESSION *, uint8_t *, size_t, size_t *);
    int (*terminate)(WT_COMPRESSOR *, WT_SESSION *);
};
typedef struct __wt_connection WT_CONNECTION;
struct __wt_connection {
    WT_EXTENSION_API *(*get_extension_api)(WT_CONNECTION *);
    int (*add_compressor)(WT_CONNECTION *, const char *, WT_COMPRESSOR *, const char *);
};
#define WT_ERROR (-31802)
#define WT_NOTFOUND (-31803)
static int made;
static ZSTD_CCtx *counted_c(void) { __atomic_add_fetch(&made, 1, 5); return (ZSTD_createCCtx()); }
static ZSTD_DCtx *counted_d(void) { __atomic_add_fetch(&made, 1, 5); return (ZSTD_createDCtx()); }
#define ZSTD_createCCtx counted_c
#define ZSTD_createDCtx counted_d
"""

DRIVER = r"""
static WT_COMPRESSOR *C;
static int s_init(WT_EXTENSION_API *a, WT_EXTENSION_SPINLOCK *l, const char *n)
{ (void)a; (void)n; return (pthread_mutex_init(&l->m, NULL)); }
static void s_destroy(WT_EXTENSION_API *a, WT_EXTENSION_SPINLOCK *l)
{ (void)a; pthread_mutex_destroy(&l->m); }
static void s_lock(WT_EXTENSION_API *a, WT_SESSION *s, WT_EXTENSION_SPINLOCK *l)
{ (void)a; (void)s; pthread_mutex_lock(&l->m); }
static void s_unlock(WT_EXTENSION_API *a, WT_SESSION *s, WT_EXTENSION_SPINLOCK *l)
{ (void)a; (void)s; pthread_mutex_unlock(&l->m); }
static int s_get(
  WT_EXTENSION_API *a, WT_SESSION *s, WT_CONFIG_ARG *c, const char *k, WT_CONFIG_ITEM *v)
{ (void)a; (void)s; (void)c; (void)k; (void)v; return (WT_NOTFOUND); }
static int s_err(WT_EXTENSION_API *a, WT_SESSION *s, const char *f, ...)
{ (void)a; (void)s; fprintf(stderr, "%s\n", f); return (0); }
static WT_EXTENSION_API api;
static WT_EXTENSION_API *s_api(WT_CONNECTION *c) { (void)c; return (&api); }
static int s_add(WT_CONNECTION *c, const char *n, WT_COMPRESSOR *z, const char *f)
{ (void)c; (void)n; (void)f; C = z; return (0); }
static void *work(void *arg)
{
    unsigned seed = (unsigned)(size_t)arg;
    uint8_t in[5000], out[8000], back[5000];
    for (int i = 0; i < 400; i++) {
        size_t n = 200 + rand_r(&seed) % 4800, len = 0, got = 0;
        int failed = 0;
        for (size_t k = 0; k < n; k++) in[k] = (uint8_t)(rand_r(&seed) % 4);
        if (C->compress(C, NULL, in, n, out, sizeof(out), &len, &failed) != 0) return ("c");
        if (failed) return ("larger");
        if (C->decompress(C, NULL, out, len, back, sizeof(back), &got) != 0) return ("d");
        if (got != n || memcmp(in, back, n) != 0) return ("differs");
    }
    return (NULL);
}
int main(void)
{
    WT_CONNECTION conn = {s_api, s_add};
    pthread_t t[4];
    void *r;
    api.spin_init = s_init; api.spin_destroy = s_destroy; api.spin_lock = s_lock;
    api.spin_unlock = s_unlock; api.config_get = s_get; api.err_printf = s_err;
    if (zstd_extension_init(&conn, NULL) != 0) return (2);
    int at_open = made;
    for (size_t i = 0; i < 4; i++) pthread_create(&t[i], NULL, work, (void *)(i + 1));
    for (int i = 0; i < 4; i++) {
        pthread_join(t[i], &r);
        if (r != NULL) { fprintf(stderr, "%s\n", (char *)r); return (3); }
    }
    int used = made;
    if (C->terminate(C, NULL) != 0) return (4);
    printf("%d %d\n", at_open, used);
    return (0);
}
"""


def _run(target: Path) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [sys.executable, str(SCRIPT), str(target)], capture_output=True, text=True, check=False
    )


@pytest.fixture
def source(tmp_path: Path) -> Path:
    if not SOURCE.exists():
        pytest.fail("vendor/wiredtiger is not checked out; the patch cannot be checked")
    target = tmp_path / "zstd_compress.c"
    shutil.copy(SOURCE, target)
    return target


def test_patch_applies_to_the_vendored_source_and_is_idempotent(source: Path) -> None:
    assert MARKER not in source.read_text()
    first = _run(source)
    assert first.returncode == 0, first.stderr
    patched = source.read_text()
    assert patched.count(MARKER) == 1
    second = _run(source)
    assert second.returncode == 0 and "already patched" in second.stdout
    assert source.read_text() == patched


def test_patch_refuses_a_source_it_does_not_know(source: Path) -> None:
    text = source.read_text().replace("context create failure", "context failure")
    source.write_text(text)
    refused = _run(source)
    assert refused.returncode == 1 and "anchor found 0 times" in refused.stderr
    assert source.read_text() == text


@pytest.mark.skipif(
    sys.platform == "win32" or shutil.which("cc") is None, reason="needs a POSIX C compiler"
)
def test_the_pool_makes_as_many_contexts_as_are_in_use_at_once(source: Path) -> None:
    lib = VENDOR / "zstandard" / "lib"
    if not (lib / "zstd.h").exists():
        pytest.fail("vendor/zstandard is not checked out; the patched compressor cannot be run")
    assert _run(source).returncode == 0
    here = source.parent
    text = "\n".join(
        line for line in source.read_text().splitlines() if not line.startswith("#include")
    )
    (here / "run.c").write_text(STUB + text + DRIVER)
    zstd = [
        str(p) for d in ("common", "compress", "decompress") for p in sorted((lib / d).glob("*.c"))
    ]
    build = [
        "cc", "-O1", "-w", "-DZSTD_DISABLE_ASM", f"-I{lib}", str(here / "run.c"), *zstd,
        "-o", str(here / "run"), "-lpthread",
    ]  # fmt: skip
    made = subprocess.run(build, capture_output=True, text=True, check=False)
    assert made.returncode == 0, made.stderr
    ran = subprocess.run([str(here / "run")], capture_output=True, text=True, check=False)
    assert ran.returncode == 0, ran.stderr
    at_open, used = map(int, ran.stdout.split())
    assert at_open == 0
    assert 2 <= used <= 8
