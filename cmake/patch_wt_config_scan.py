"""Idempotent patch: WiredTiger reads a configuration string in one quick pass.

WiredTiger keeps what it knows of a file as a string of some fifty settings,
about 1.2 KB, and opening a data handle reads that string about a hundred
times over: once for each setting that is looked up, and once for each
setting it copies when it collapses the string with its overrides. Measured
2026-12-31 on a cloud wake (crates/secantus-cloud), which opens some thirty
tables: a third of the whole time from asleep to the first answer was spent
in ``__config_next``, a state machine that takes a ``switch`` and three
writes to memory for every character.

What the patch changes:

1. ``__config_next`` (``src/config/config.c``): a run of characters that
   change nothing -- the inside of a word, a number or a quoted string, and
   white space -- is stepped over in a loop of its own.
2. ``__wt_config_collapse`` (``src/config/config_collapse.c``): each string is
   read once, into a list of its settings, and the final value of a setting
   is the last of its name in the last string that has it. Stock code read
   every string again for every setting of the first.

What it does NOT change: the answers. The same strings are accepted, the same
are refused, and the result is the same bytes. A setting whose name holds a
``.`` can also match inside a structure, and is looked up as before.
``tests/test_wt_config_scan_patch.py`` compares the two versions.

Reapplying is a no-op: the marker comment is detected.
"""

from __future__ import annotations

import sys
from pathlib import Path

PATCH_MARKER = "/* secantus-patch: read a configuration string once */"

NEXT_DECL_ANCHOR = """/*
 * __config_next --
 *     Get the next config item in the string without processing the value.
 */
"""
NEXT_DECL = f"""{PATCH_MARKER}
#define SKIP_RUN()                                                                    \\
    do {{                                                                              \\
        const char *next_ = conf->cur + 1;                                            \\
        const int8_t *go_ = conf->go;                                                 \\
        while (next_ < conf->end && go_[*(const uint8_t *)next_] == A_LOOP)           \\
            ++next_;                                                                  \\
        conf->cur = next_ - 1;                                                        \\
    }} while (0)

{NEXT_DECL_ANCHOR}"""

LOOP_ANCHOR = """        case A_LOOP:
            break;

        case A_BAD:
            return (__config_err(conf, "Unexpected character", EINVAL));
"""
LOOP = """        case A_LOOP:
            SKIP_RUN();
            break;

        case A_BAD:
            return (__config_err(conf, "Unexpected character", EINVAL));
"""

BARE_ANCHOR = """            PUSH(0, WT_CONFIG_ITEM_ID);
            conf->go = gobare;
            break;
"""
BARE = """            PUSH(0, WT_CONFIG_ITEM_ID);
            conf->go = gobare;
            SKIP_RUN();
            break;
"""

NUMBARE_ANCHOR = """            PUSH(0, WT_CONFIG_ITEM_NUM);
            conf->go = gobare;
            break;
"""
NUMBARE = """            PUSH(0, WT_CONFIG_ITEM_NUM);
            conf->go = gobare;
            SKIP_RUN();
            break;
"""

COLLAPSE_HEAD_ANCHOR = """/*
 * __wt_config_collapse --
 *     Collapse a set of configuration strings into newly allocated memory. This function takes a
"""
COLLAPSE_HEAD = f"""{PATCH_MARKER}
typedef struct {{
    WT_CONFIG_ITEM k, v;
    size_t from; /* the string it is in */
}} WT_CONFIG_SETTING;

/*
 * __config_collapse_scan --
 *     Append the settings of one of the configuration strings to a buffer, as WT_CONFIG_SETTING. A
 *     key that is neither a string nor an identifier is an error in the first string, and is
 *     otherwise left out.
 */
static int
__config_collapse_scan(WT_SESSION_IMPL *session, const char **cfg, size_t from, WT_ITEM *buf)
{{
    WT_CONFIG cparser;
    WT_CONFIG_SETTING one;
    WT_DECL_RET;

    WT_CLEAR(one);
    one.from = from;
    __wt_config_init(session, &cparser, cfg[from]);
    while ((ret = __wt_config_next(&cparser, &one.k, &one.v)) == 0) {{
        if (one.k.type != WT_CONFIG_ITEM_STRING && one.k.type != WT_CONFIG_ITEM_ID) {{
            if (from != 0)
                continue;
            WT_RET_MSG(session, EINVAL, "Invalid configuration key found: '%s'", one.k.str);
        }}
        WT_RET(__wt_buf_grow(session, buf, buf->size + sizeof(one)));
        memcpy((uint8_t *)buf->mem + buf->size, &one, sizeof(one));
        buf->size += sizeof(one);
    }}
    return (ret == WT_NOTFOUND ? 0 : ret);
}}

{COLLAPSE_HEAD_ANCHOR}"""

COLLAPSE_BODY_ANCHOR = """    WT_CONFIG cparser;
    WT_CONFIG_ITEM k, v;
    WT_DECL_ITEM(tmp);
    WT_DECL_RET;

    *config_ret = NULL;

    WT_RET(__wt_scr_alloc(session, 1024, &tmp));

    __wt_config_init(session, &cparser, cfg[0]);
    while ((ret = __wt_config_next(&cparser, &k, &v)) == 0) {
        if (k.type != WT_CONFIG_ITEM_STRING && k.type != WT_CONFIG_ITEM_ID)
            WT_ERR_MSG(session, EINVAL, "Invalid configuration key found: '%s'", k.str);
        WT_ERR(__wti_config_get(session, cfg, &k, &v));
        /* Include the quotes around string keys/values. */
"""
COLLAPSE_BODY = """    WT_CONFIG_ITEM k, v;
    WT_CONFIG_SETTING *found, *one;
    WT_DECL_ITEM(settings);
    WT_DECL_ITEM(tmp);
    WT_DECL_RET;
    size_t first, i, j, unread;

    *config_ret = NULL;

    WT_RET(__wt_scr_alloc(session, 1024, &tmp));
    WT_ERR(__wt_scr_alloc(session, 64 * sizeof(WT_CONFIG_SETTING), &settings));
    settings->size = 0;

    /*
     * The settings of the first string, then those of the last, the last but one and so on. Each is
     * read when a setting is not in those after it, as an error in it matters only then.
     */
    WT_ERR(__config_collapse_scan(session, cfg, 0, settings));
    first = settings->size / sizeof(WT_CONFIG_SETTING);
    for (unread = 1; cfg[0] != NULL && cfg[unread] != NULL; ++unread)
        ;
    --unread;

#define SETTINGS ((WT_CONFIG_SETTING *)settings->mem)
    for (i = 0; i < first; ++i) {
        k = SETTINGS[i].k;
        if (k.len != 0 && memchr(k.str, '.', k.len) != NULL)
            /* It can be the name of a setting inside a structure, too. */
            WT_ERR(__wti_config_get(session, cfg, &k, &v));
        else {
            /* The last of its name in the last string that has it. */
            for (found = NULL, j = first;; ++j) {
                while (j == settings->size / sizeof(WT_CONFIG_SETTING) && found == NULL &&
                  unread > 0) {
                    WT_ERR(__config_collapse_scan(session, cfg, unread, settings));
                    --unread;
                }
                if (j == settings->size / sizeof(WT_CONFIG_SETTING))
                    break;
                one = &SETTINGS[j];
                if (found != NULL && found->from != one->from)
                    break;
                if (one->k.len == k.len && memcmp(one->k.str, k.str, k.len) == 0)
                    found = one;
            }
            /* In the first string the search ends at the setting itself, at the latest. */
            for (j = first; found == NULL; )
                if (SETTINGS[--j].k.len == k.len && memcmp(SETTINGS[j].k.str, k.str, k.len) == 0)
                    found = &SETTINGS[j];
            v = found->v;
        }
        /* Include the quotes around string keys/values. */
"""

COLLAPSE_END_ANCHOR = """    /* We loop until error, and the expected error is WT_NOTFOUND. */
    if (ret != WT_NOTFOUND)
        goto err;

    /*
     * If the caller passes us no valid configuration strings, we get here with no bytes to copy --
"""
COLLAPSE_END = """#undef SETTINGS

    /*
     * If the caller passes us no valid configuration strings, we get here with no bytes to copy --
"""

COLLAPSE_FREE_ANCHOR = """    ret = __wt_strndup(session, tmp->data, tmp->size, config_ret);

err:
    __wt_scr_free(session, &tmp);
"""
COLLAPSE_FREE = """    ret = __wt_strndup(session, tmp->data, tmp->size, config_ret);

err:
    __wt_scr_free(session, &settings);
    __wt_scr_free(session, &tmp);
"""

EDITS = {
    "config.c": (
        (NEXT_DECL_ANCHOR, NEXT_DECL),
        (LOOP_ANCHOR, LOOP),
        (BARE_ANCHOR, BARE),
        (NUMBARE_ANCHOR, NUMBARE),
    ),
    "config_collapse.c": (
        (COLLAPSE_HEAD_ANCHOR, COLLAPSE_HEAD),
        (COLLAPSE_BODY_ANCHOR, COLLAPSE_BODY),
        (COLLAPSE_END_ANCHOR, COLLAPSE_END),
        (COLLAPSE_FREE_ANCHOR, COLLAPSE_FREE),
    ),
}


def main() -> int:
    if len(sys.argv) != 2:
        print(f"usage: {sys.argv[0]} <path-to-config.c|config_collapse.c>", file=sys.stderr)
        return 2
    path = Path(sys.argv[1])
    edits = EDITS.get(path.name)
    if edits is None:
        print(f"error: no config scan edits for {path.name}", file=sys.stderr)
        return 1
    text = path.read_text()
    if PATCH_MARKER in text:
        print(f"already patched: {path}")
        return 0
    # Every anchor must match exactly once BEFORE anything is written.
    for anchor, _ in edits:
        if text.count(anchor) != 1:
            print(
                f"error: anchor found {text.count(anchor)} times in {path}:\n{anchor}",
                file=sys.stderr,
            )
            return 1
    for anchor, replacement in edits:
        text = text.replace(anchor, replacement)
    tmp = path.with_name(path.name + ".secantus-tmp")
    tmp.write_text(text)
    tmp.replace(path)
    print(f"patched the config scan into {path}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
