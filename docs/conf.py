from __future__ import annotations

import logging
import sys
from pathlib import Path

import tomllib

_REPO_ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(_REPO_ROOT / "src"))

# Single-source the rendered version from pyproject.toml so the
# theme's sidebar title and any `|release|` references in the .md
# stay in sync with the package the docs are being built for.
# Reading from pyproject.toml (not `from secantus import __version__`)
# keeps conf.py side-effect-free even if WiredTiger fails to build —
# Sphinx will still render with a real version string.
project = "SecantusDB"
author = "Joe Drumgoole"
copyright = "2026, Joe Drumgoole"
release = tomllib.loads((_REPO_ROOT / "pyproject.toml").read_text(encoding="utf-8"))["project"][
    "version"
]
version = release

extensions = [
    "myst_parser",
    "sphinx.ext.autodoc",
    "sphinx.ext.napoleon",
    "sphinx.ext.viewcode",
    "sphinx.ext.intersphinx",
]

source_suffix = {
    ".md": "markdown",
    ".rst": "restructuredtext",
}

templates_path = ["_templates"]
exclude_patterns = [
    "_build",
    "Thumbs.db",
    ".DS_Store",
    # Nightly security-review output (docs/security-reports/**) is an
    # internal artifact, not part of the published manual: the dated
    # reports enumerate findings (some not yet fixed) that don't belong
    # on the public RTD site, and they're intentionally not in any
    # toctree. Excluding the whole directory keeps them browsable on
    # GitHub while stopping each new report from tripping the -W build
    # with a "document isn't included in any toctree" warning.
    "security-reports/**",
]

html_theme = "furo"

# The docs are self-hosted at https://secantusdb.com/docs/ since 0.5.4b235;
# the readthedocs.io copies stay up but carry a banner pointing at the new
# canonical location. RTD sets READTHEDOCS=True in its build environment —
# the self-hosted build never does, so the banner is RTD-only.
import os as _os  # noqa: E402

_ON_RTD = _os.environ.get("READTHEDOCS") == "True"
html_static_path = ["_static"]
# Files copied to the root of the built docs as they are: llms.txt, the
# plain-text index of these docs for AI tools (https://llmstxt.org).
html_extra_path = ["_extra"]
# Brand assets — see brandkit/ at the repo root for the full kit and
# brandkit/brand.html for the guided tour. The light/dark wordmark
# pair gives furo a logo per colour scheme; the favicon is one inline
# SVG.
#
# Don't set `html_logo` alongside Furo's `light_logo`/`dark_logo` —
# Furo renders BOTH and the sidebar shows two stacked wordmarks.
# We're locked to Furo, so the theme-specific options are enough.
html_favicon = "_static/favicon.svg"
html_theme_options = {
    **(
        {
            "announcement": (
                "These docs have moved — the up-to-date documentation lives at "
                '<a href="https://secantusdb.com/docs/index.html">secantusdb.com/docs</a> '
                '(Rust server: <a href="https://secantusdb.com/docs/rust/index.html">'
                "secantusdb.com/docs/rust</a>)."
            )
        }
        if _ON_RTD
        # Self-hosted build: the standard site banner, so the docs read as
        # part of secantusdb.com rather than a detached sub-site.
        else {
            "announcement": (
                '<a href="https://secantusdb.com/"><strong>SecantusDB</strong></a> &nbsp;·&nbsp; '
                '<a href="https://secantusdb.com/rust-db.html">MongoDB server</a> &nbsp;·&nbsp; '
                '<a href="https://secantusdb.com/rust-pg.html">PostgreSQL server</a> &nbsp;·&nbsp; '
                '<a href="https://secantusdb.com/blog.html">Blog</a> &nbsp;·&nbsp; '
                '<a href="https://secantusdb.com/docs/index.html">Docs</a> &nbsp;·&nbsp; '
                '<a href="https://secantusdb.com/docs/rust/index.html">MongoDB server docs</a>'
            )
        }
    ),
    "light_logo": "wordmark-horizontal.svg",
    "dark_logo": "wordmark-horizontal-on-dark.svg",
    # Brand palette: slate (neutral) + cyan (accent), matching
    # brandkit/README.md. Tokens map onto Tailwind's slate-* /
    # cyan-* scales.
    "light_css_variables": {
        "color-brand-primary": "#0e7490",  # cyan-700, AA on white
        "color-brand-content": "#0891b2",  # cyan-600
        "color-foreground-primary": "#0f172a",  # slate-900
        "color-foreground-secondary": "#475569",  # slate-600
    },
    "dark_css_variables": {
        "color-brand-primary": "#22d3ee",  # cyan-400, AA on slate-900
        "color-brand-content": "#67e8f9",  # cyan-300
        "color-background-primary": "#0f172a",  # slate-900
        "color-background-secondary": "#1e293b",  # slate-800
    },
}

intersphinx_mapping = {
    "python": ("https://docs.python.org/3", None),
    "pymongo": ("https://pymongo.readthedocs.io/en/stable/", None),
}


class _InventoryOutageFilter(logging.Filter):
    """Keep an unreachable intersphinx inventory from failing the -W build.

    The inventories live on other sites (docs.python.org, readthedocs). When
    one is down, Sphinx warns "failed to reach any of the inventories" with
    no warning type, so ``suppress_warnings`` cannot target it, and -W turns
    an outage elsewhere into a red docs job. This downgrades just that one
    message to a printed notice; every other warning still fails the build.
    The cost: during an outage, cross-references into those sites render as
    plain text instead of links.
    """

    def filter(self, record: logging.LogRecord) -> bool:
        if record.levelno == logging.WARNING and "failed to reach any of the inventories" in str(
            record.msg
        ):
            print("NOTE: intersphinx inventory unreachable; building without it", file=sys.stderr)
            return False
        return True


logging.getLogger("sphinx.sphinx.ext.intersphinx").addFilter(_InventoryOutageFilter())

autodoc_member_order = "bysource"
# Mock the compiled WiredTiger extension so autodoc can `import secantus`
# without a built C-extension. The pure-Python server only touches `wiredtiger`
# at call time (not import time in a way mock can't satisfy), so the API docs
# render identically. This is what lets `invoke docs` build with no WiredTiger
# compile — including in a fresh git worktree that never ran a project build.
autodoc_mock_imports = ["wiredtiger"]
myst_enable_extensions = ["colon_fence", "deflist"]
# Auto-generate slug-shaped anchors for ## / ### / #### headings so
# cross-doc links like ``[Querying the oplog](change-streams.md#
# querying-the-oplog-directly)`` resolve under ``-W``.
myst_heading_anchors = 4
