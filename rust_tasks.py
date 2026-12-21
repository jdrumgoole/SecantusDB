"""Invoke tasks for the Rust side of SecantusDB.

Imported by the root ``tasks.py`` (``from rust_tasks import *``) so every
``rust-*`` task — plus ``rust-gate`` (the full pre-commit sequence) and
``rust-ship`` (gate → commit → push) — is available as ``invoke rust-…`` without
hand-assembling the underlying commands.

The Rust side is a Cargo workspace under ``crates/``:
  * ``crates/secantus-core``    — pure-Rust operator engines (no PyO3).
  * ``crates/secantus-core-py`` — PyO3 bindings → the ``_secantus_core`` abi3
                                  extension (the ``secantus-core`` wheel).
The WiredTiger-linked crates (``-wt`` / ``-storage`` / ``-storage-adapter`` /
``secantusdb`` / the embedded ``_secantus_server``) are excluded from the clean
workspace, so they fmt/clippy/test on their own manifests — see the per-crate
tasks below. Plan / status: tasks/rust-server-plan.md, tasks/rust-rewrite-plan.md.
"""

from __future__ import annotations

import glob
import hashlib
import importlib.util
import os
import pathlib
import re
import shlex
import shutil
import subprocess
import sys

from invoke.context import Context
from invoke.tasks import task

#: `pty=True` makes invoke allocate a pseudo-terminal, which Windows does not
#: have: every task using it failed there with "your platform doesn't support
#: the 'pty' module" (`invoke sync` included, 2026-09-19). Off on Windows only.
PTY = sys.platform != "win32"


_RUST_WORKSPACE_DIR = "crates"
_RUST_BINDINGS_DIR = "crates/secantus-core-py"
_RUST_WT_DIR = "crates/secantus-wt"
_RUST_STORAGE_DIR = "crates/secantus-storage"
_RUST_ADAPTER_DIR = "crates/secantus-storage-adapter"
_RUST_PGSERVER_DIR = "crates/secantus-pg"
# SecantusDB's pgwire fork: excluded from the workspace too, no WiredTiger.
_RUST_PGWIRE_DIR = "crates/secantus-pgwire"
_RUST_STORAGE_PY_DIR = "crates/secantus-storage-py"
_RUST_BINARY_DIR = "crates/secantusdb"

# Absolute repo root (this file lives at the repo root). Used by the Windows
# toolchain probes and the cross-platform WiredTiger build, which need paths
# that don't depend on the caller's cwd.
_REPO = pathlib.Path(__file__).resolve().parent
# The WiredTiger static-lib build the Rust binary/extension link against, built
# by ``invoke rust-wt-build`` (or on demand by ``rust-binary-build``). Kept under
# ``build/*/wt-build`` so ``_find_wt_build`` (which globs that) discovers it.
_RUST_WT_BUILD_DIR = _REPO / "build" / "rust-wt" / "wt-build"

# (No default deselect. The PITR cross-server tests once appeared to be a
# local-only failure and were deselected; the real cause was a connection-drain
# bug in the Rust server's stop() — its final WiredTiger checkpoint raced the
# data-dir reopen under load. Fixed in 0.5.3-beta.48, so the full suite is green
# under -n auto. Per CLAUDE.md "Never ignore or discount an error", we do not
# carry a standing deselect — pass --deselect explicitly if you ever need one.)


def _find_wt_build() -> pathlib.Path | None:
    """Locate a *complete* vendored WiredTiger build dir — one holding BOTH
    ``include/wiredtiger.h`` and a ``libwiredtiger.{a,dylib,so}``.

    ``secantus-wt``'s build.rs needs both; a dir with only the archive (as a bare
    ``/tmp/wt-build`` sometimes is) fails its header probe. We check, in order:
    the dev-sandbox ``/tmp/wt-build``; this checkout's CMake output
    (``build/*/wt-build``); and — crucially for a git worktree, which never has
    its own ``build/`` — the *main* worktree's output (found via
    ``--git-common-dir``), so ``./inv rust-*`` works in a worktree by reusing the
    WiredTiger the primary checkout already compiled.
    """
    roots = ["/tmp/wt-build"]
    here = pathlib.Path.cwd()
    roots += sorted(glob.glob(str(here / "build" / "*" / "wt-build")))
    # The main worktree's checkout root is the parent of the common git dir
    # (``<main>/.git``); a linked worktree's ``.git`` is a file, so this resolves
    # to the primary checkout even when we're running inside a worktree.
    common = subprocess.run(
        ["git", "rev-parse", "--path-format=absolute", "--git-common-dir"],
        capture_output=True,
        text=True,
        check=False,
    ).stdout.strip()
    if common:
        main_root = pathlib.Path(common).parent
        if main_root != here:
            roots += sorted(glob.glob(str(main_root / "build" / "*" / "wt-build")))
    for root in roots:
        d = pathlib.Path(root)
        header = d / "include" / "wiredtiger.h"
        # Unix static/shared names plus MSVC's ``wiredtiger.lib`` — the same set
        # ``secantus-wt``'s build.rs probes, so a Windows WT build is discovered
        # here too.
        lib = (
            any((d / f"libwiredtiger{ext}").exists() for ext in (".a", ".dylib", ".so"))
            or (d / "wiredtiger.lib").exists()
        )
        if header.exists() and lib:
            return d
    return None


def _find_vs_install() -> str | None:
    """Locate the latest Visual Studio install carrying the x64 VC tools (Windows).

    Uses ``vswhere`` (shipped with every VS 2017+ installer) so we find VS
    wherever it was installed. Returns the installation root, or ``None`` off
    Windows / when VS with the C++ tools isn't present.
    """
    if os.name != "nt":
        return None
    pf86 = os.environ.get("PROGRAMFILES(X86)", r"C:\Program Files (x86)")
    vswhere = pathlib.Path(pf86) / "Microsoft Visual Studio" / "Installer" / "vswhere.exe"
    if not vswhere.exists():
        return None
    out = subprocess.run(
        [
            str(vswhere),
            "-latest",
            "-products",
            "*",
            "-requires",
            "Microsoft.VisualStudio.Component.VC.Tools.x86.x64",
            "-property",
            "installationPath",
        ],
        capture_output=True,
        text=True,
        check=False,
    ).stdout.strip()
    return out or None


_VCVARS_ENV_CACHE: dict[str, str] | None = None


def _vcvars_env() -> dict[str, str]:
    """The environment deltas ``vcvars64.bat`` applies (Windows only).

    Rust's MSVC toolchain locates ``link.exe`` on its own, but bindgen's libclang
    needs the MSVC + Windows-SDK include dirs, and CMake's Ninja generator needs
    ``cl.exe`` on ``PATH`` — none of which are present in a plain shell. We invoke
    ``vcvars64.bat`` once, diff the resulting environment against our own, and
    return only the keys it added or changed (``PATH`` / ``INCLUDE`` / ``LIB`` /
    ``LIBPATH`` / ``WindowsSdkDir`` …). Cached: vcvars is slow and invariant for
    the process. Returns ``{}`` off Windows or when VS isn't found.
    """
    global _VCVARS_ENV_CACHE
    if os.name != "nt":
        return {}
    if _VCVARS_ENV_CACHE is not None:
        return _VCVARS_ENV_CACHE
    vs = _find_vs_install()
    vcvars = pathlib.Path(vs) / "VC" / "Auxiliary" / "Build" / "vcvars64.bat" if vs else None
    if not (vcvars and vcvars.exists()):
        _VCVARS_ENV_CACHE = {}
        return _VCVARS_ENV_CACHE
    # `call vcvars && set` dumps the post-vcvars environment; parse KEY=VALUE.
    # shell=True (a string, not a list) is deliberate: cmd's quoting rules mangle
    # the space-laden vcvars path when subprocess builds the command line from a
    # list, and a leading `call` (not `"`) dodges cmd's strip-the-outer-quotes
    # rule. No `>nul` redirect — it made cmd exit 1 with no output here; vcvars'
    # banner lines have no `KEY=VALUE` shape, so they filter out harmlessly.
    out = subprocess.run(
        f'call "{vcvars}" && set',
        capture_output=True,
        text=True,
        shell=True,
        check=False,
    ).stdout
    base = {k.upper(): v for k, v in os.environ.items()}
    delta: dict[str, str] = {}
    for line in out.splitlines():
        key, sep, val = line.partition("=")
        # A real env var name has no spaces; this drops vcvars' banner lines.
        if sep and key and " " not in key and base.get(key.upper()) != val:
            delta[key] = val
    _VCVARS_ENV_CACHE = delta
    return delta


def _libclang_dir() -> str | None:
    """A directory containing libclang for bindgen, or ``None``.

    Honours ``LIBCLANG_PATH`` first. Otherwise probes, per OS: on Windows a choco
    LLVM install and the ``libclang`` PyPI wheel bundled in the project venv
    (``uv pip install libclang`` — no admin needed); on macOS/Linux the Xcode CLT
    and a common LLVM path.
    """
    if os.environ.get("LIBCLANG_PATH"):
        return os.environ["LIBCLANG_PATH"]
    if os.name == "nt":
        candidates = [
            pathlib.Path(r"C:\Program Files\LLVM\bin"),
            _REPO / ".venv" / "Lib" / "site-packages" / "clang" / "native",
        ]
        for d in candidates:
            if (d / "libclang.dll").exists():
                return str(d)
        return None
    for cand in (
        "/Library/Developer/CommandLineTools/usr/lib",  # macOS / Xcode CLT
        "/usr/lib/llvm-14/lib",  # common Linux
    ):
        if pathlib.Path(cand).exists():
            return cand
    return None


def _rust_env(wt: pathlib.Path | None = None) -> dict[str, str]:
    """Build-environment defaults for the WiredTiger-linking Rust crates.

    The WT-linked crates (``secantus-wt`` / ``-storage`` / ``-storage-adapter`` /
    ``secantusdb`` / the embedded ``_secantus_server``) need a vendored
    WiredTiger build and libclang for bindgen. CI exports these explicitly;
    locally they're easy to forget, so this fills in conventional values **only**
    when the caller hasn't already set them. Returns a dict to hand to
    ``c.run(..., env=...)`` (invoke merges it over the inherited environment).

    build.rs honours ``SECANTUS_WT_INCLUDE`` / ``SECANTUS_WT_LIB`` (a bare
    ``WT_BUILD_DIR`` is *not* read by it), so we resolve a complete WT build via
    ``_find_wt_build`` and export those two — which is what makes ``./inv
    rust-*`` build inside a git worktree (it reuses the main checkout's WT).

    ``wt`` names the WiredTiger to link instead of the first one
    ``_find_wt_build`` finds: a task that refreshed one with
    ``_build_wiredtiger`` passes the directory it returned, since
    ``build/cp312-*/wt-build`` (the wheel's, re-patched only by
    ``rust-server-build``) sorts ahead of ``build/rust-wt/`` (RM-388).

    On Windows it also folds in the MSVC environment (``_vcvars_env``) so bindgen
    and CMake's Ninja build find the compiler + SDK headers without the caller
    opening a Developer Command Prompt.
    """
    env: dict[str, str] = {}
    if os.name == "nt":
        env.update(_vcvars_env())
    if not (os.environ.get("SECANTUS_WT_INCLUDE") and os.environ.get("SECANTUS_WT_LIB")):
        wt = wt or _find_wt_build()
        if wt is not None:
            env["SECANTUS_WT_INCLUDE"] = str(wt / "include")
            env["SECANTUS_WT_LIB"] = str(wt)
    if not os.environ.get("LIBCLANG_PATH"):
        lc = _libclang_dir()
        if lc:
            env["LIBCLANG_PATH"] = lc
    return env


def _find_cmake() -> str | None:
    """A ``cmake`` executable: ``PATH`` first, else the VS-bundled one on Windows."""
    found = shutil.which("cmake")
    if found:
        return found
    vs = _find_vs_install()
    if vs:
        p = pathlib.Path(vs) / "Common7/IDE/CommonExtensions/Microsoft/CMake/CMake/bin/cmake.exe"
        if p.exists():
            return str(p)
    return None


def _find_ninja() -> str | None:
    """A ``ninja`` executable: ``PATH`` first, else the VS-bundled one on Windows."""
    found = shutil.which("ninja")
    if found:
        return found
    vs = _find_vs_install()
    if vs:
        p = pathlib.Path(vs) / "Common7/IDE/CommonExtensions/Microsoft/CMake/Ninja/ninja.exe"
        if p.exists():
            return str(p)
    return None


def _find_swig() -> str | None:
    """A ``swig`` executable, or ``None``. PATH first, else the `swig` PyPI wheel
    in the project venv.

    Only the storage-engine wheel build needs it (WiredTiger's Python bindings go
    through SWIG). WiredTiger's typemaps (12.0's too) still reference the Python-2 C API
    (``PyInt_FromLong`` / ``PyString_InternFromString``), whose Py3 compatibility
    shims SWIG **removed in 4.3** — so a working build needs SWIG < 4.3, which the
    `rust` extra pins on Windows (``uv sync --extra rust``).
    """
    found = shutil.which("swig")
    if found:
        return found
    cand = _REPO / ".venv" / "Scripts" / "swig.exe"
    return str(cand) if cand.exists() else None


def _storage_engine_build_env() -> dict[str, str]:
    """Environment for the ``SECANTUS_BUILD_STORAGE_ENGINE=ON`` build (wheel / sync).

    Extends ``_rust_env`` (WiredTiger + libclang, plus the MSVC env on Windows)
    with the CMake flag that bundles the Rust storage engine, embedded server and
    ``secantusd-mdb`` binary. On Windows it also puts ``swig`` + ``ninja`` on
    ``PATH``: the inner WiredTiger ExternalProject uses the Ninja generator with
    ``ENABLE_PYTHON=ON`` (→ SWIG), and both are resolved from the ambient PATH —
    without ninja there, scikit-build-core falls back to the MSBuild generator and
    the inner Ninja build can't find the compiler.
    """
    env = _rust_env()
    env["SKBUILD_CMAKE_DEFINE"] = "SECANTUS_BUILD_STORAGE_ENGINE=ON"
    if os.name == "nt":
        swig = _find_swig()
        if not swig:
            raise SystemExit(
                "swig not found — the storage-engine build compiles WiredTiger's "
                "Python bindings with it. Install SWIG < 4.3 (newer SWIG dropped "
                "the Python-2 compatibility shims WiredTiger's typemaps rely "
                "on):\n  uv sync --extra rust   (installs swig<4.3 + libclang)"
            )
        ninja = _find_ninja()
        if not ninja:
            raise SystemExit(
                "ninja not found. Install Ninja, or the VS 'C++ CMake tools' component."
            )
        # Prepend the tool dirs to the MSVC PATH `_rust_env` already resolved
        # (falling back to the ambient PATH). de-dup, order-preserving.
        base_path = env.get("PATH") or os.environ.get("PATH", "")
        tool_dirs = list(dict.fromkeys(str(pathlib.Path(p).parent) for p in (swig, ninja)))
        env["PATH"] = os.pathsep.join([*tool_dirs, base_path])
    return env


def _wt_source_patches() -> list[tuple[str, str]]:
    """The ``cmake/patch_wt_*.py`` source patches a Python-free WiredTiger build
    needs, as ``(script, file relative to the WiredTiger root)``. The SAME list
    ``scripts/wt_sys_refresh.py`` applies to the crate's bundled copy, read from
    there so the two cannot drift apart."""
    spec = importlib.util.spec_from_file_location(
        "wt_sys_refresh", _REPO / "scripts" / "wt_sys_refresh.py"
    )
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return list(module.PATCHES)


def _cmake_cache_source(build_dir: pathlib.Path) -> pathlib.Path | None:
    """The source directory a CMake build directory was configured from."""
    cache = build_dir / "CMakeCache.txt"
    if not cache.exists():
        return None
    for line in cache.read_text(errors="replace").splitlines():
        if line.startswith("CMAKE_HOME_DIRECTORY:"):
            return pathlib.Path(line.split("=", 1)[1].strip())
    return None


def _drop_foreign_cmake_cache(build_dir: pathlib.Path, src: pathlib.Path) -> bool:
    """Remove a build directory configured from a different source tree.

    CMake refuses to reconfigure one ("the source ... does not match the source
    ... used to generate cache"), and the build moved its source from
    ``vendor/wiredtiger`` to a patched copy on 2026-10-07, so every checkout
    built before that hit the refusal. Nothing in the directory is reusable
    across source trees. Returns True if it removed one.
    """
    recorded = _cmake_cache_source(build_dir)
    if recorded is None or recorded.resolve() == src.resolve():
        return False
    print(f"WiredTiger build dir was configured from {recorded}; rebuilding from {src}")
    shutil.rmtree(build_dir)
    return True


def _build_wiredtiger(*, force: bool = False) -> pathlib.Path:
    """Build the vendored WiredTiger static lib the Rust crates link (cross-platform).

    A lean, no-SWIG build (``ENABLE_PYTHON=OFF``) straight from
    ``vendor/wiredtiger`` into ``_RUST_WT_BUILD_DIR`` — enough for the standalone
    ``secantusd-mdb`` binary, unlike the wheel's ``CMakeLists.txt`` path which also
    builds WT's Python bindings (and so needs SWIG). CMake writes only to the
    binary dir, so the submodule stays clean. Idempotent: returns immediately if
    the lib + generated header already exist (pass ``force=True`` to rebuild).

    On Windows the compile runs under the MSVC environment (via ``_rust_env`` →
    ``_vcvars_env``) with the VS-bundled CMake/Ninja, so no Developer Command
    Prompt or admin is required beyond having the C++ tools + Windows SDK.
    """
    build_dir = _RUST_WT_BUILD_DIR
    vendor = _REPO / "vendor" / "wiredtiger"
    static_lib = build_dir / ("wiredtiger.lib" if os.name == "nt" else "libwiredtiger.a")
    header = build_dir / "include" / "wiredtiger.h"
    # The source patches this build applies, and a stamp of them beside the
    # library: a library built before a patch was added or edited is rebuilt
    # rather than reused, so this build cannot drift from the wheel's.
    patches = _wt_source_patches()
    compressor_args = _wt_compressor_args()
    # The configure options are stamped too: a library built with other
    # options (before WT_STANDALONE_BUILD=OFF, say) is rebuilt, not reused.
    patch_digest = hashlib.sha256(
        b"".join((_REPO / "cmake" / script).read_bytes() for script, _ in patches)
        + "\0".join(compressor_args).encode()
    ).hexdigest()
    stamp = build_dir / "secantus-wt-patches.sha256"
    stamped = stamp.read_text().strip() if stamp.exists() else ""
    if static_lib.exists() and header.exists() and stamped == patch_digest and not force:
        print(f"WiredTiger already built: {static_lib}")
        return build_dir

    if not (vendor / "CMakeLists.txt").exists():
        raise SystemExit(
            "vendor/wiredtiger is not checked out. Run:\n"
            "  git submodule update --init --depth 1 vendor/wiredtiger"
        )
    # Patch a COPY: the scripts rewrite files in place, and the submodule must
    # stay clean. Re-staged from pristine each time so an edited patch applies.
    src = build_dir.parent / "wt-src"
    if src.exists():
        shutil.rmtree(src)
    shutil.copytree(vendor, src, ignore=shutil.ignore_patterns(".git"))
    for script, target in patches:
        subprocess.run(
            [sys.executable, str(_REPO / "cmake" / script), str(src / target)], check=True
        )
    cmake = _find_cmake()
    if not cmake:
        raise SystemExit(
            "cmake not found. Install CMake, or on Windows the Visual Studio "
            "'C++ CMake tools for Windows' component."
        )
    ninja = _find_ninja()
    env = {**os.environ, **_rust_env()}
    if os.name == "nt" and not env.get("INCLUDE"):
        raise SystemExit(
            "MSVC toolchain not found. Install Visual Studio (or Build Tools) with "
            "the 'Desktop development with C++' workload — it provides the VC "
            "compiler and the Windows SDK that native linking needs."
        )

    configure = [
        cmake,
        "-S",
        str(src),
        "-B",
        str(build_dir),
        "-DCMAKE_BUILD_TYPE=Release",
        "-DENABLE_STATIC=ON",
        "-DENABLE_SHARED=OFF",
        "-DENABLE_PYTHON=OFF",
        "-DENABLE_CPPSUITE=OFF",
        "-DCMAKE_POSITION_INDEPENDENT_CODE=ON",
        "-DWITH_PIC=ON",
        "-DHAVE_DIAGNOSTIC=OFF",
        *compressor_args,
    ]
    if ninja:
        configure += ["-G", "Ninja", f"-DCMAKE_MAKE_PROGRAM={ninja}"]
    elif os.name == "nt":
        raise SystemExit("ninja not found. Install Ninja, or the VS 'C++ CMake tools' component.")

    _drop_foreign_cmake_cache(build_dir, src)
    print(f"Configuring WiredTiger -> {build_dir}")
    subprocess.run(configure, env=env, check=True)
    print("Building wiredtiger_static ...")
    subprocess.run(
        [cmake, "--build", str(build_dir), "--target", "wiredtiger_static"],
        env=env,
        check=True,
    )
    if not (static_lib.exists() and header.exists()):
        raise SystemExit(
            f"WiredTiger build completed but expected outputs are missing:\n"
            f"  {static_lib}\n  {header}"
        )
    stamp.write_text(patch_digest + "\n")
    print(f"WiredTiger built: {static_lib}")
    return build_dir


def _wt_compressor_args() -> list[str]:
    """The WiredTiger configure options that make it mongod's build.

    ``WT_STANDALONE_BUILD=OFF`` as mongod builds it: ON (WiredTiger's own
    default) stamps every file btree version 2.1, which mongod refuses
    (``tasks/mongod-storage-model-plan.md``, phase 0a). snappy, zstd and zlib
    are builtin extensions on every platform, compiled against mongo's own
    copies in ``vendor/`` (zlib: RM-10013); only their headers matter here,
    since this builds the static library alone and ``secantus-compressors``
    links the code. lz4 is builtin off Windows (CI installs liblz4-dev), which
    mirrors CMakeLists.txt's ``WT_LZ4_ARG``.
    """
    snappy = _REPO / "vendor" / "snappy" / "dist"
    zstd = _REPO / "vendor" / "zstandard" / "zstd" / "lib"
    zlib = _REPO / "vendor" / "zlib"
    args = [
        "-DWT_STANDALONE_BUILD=OFF",
        "-DENABLE_SNAPPY=OFF",
        "-DHAVE_BUILTIN_EXTENSION_SNAPPY=ON",
        f"-DHAVE_LIBSNAPPY={snappy / 'snappy-c.h'}",
        f"-DHAVE_LIBSNAPPY_INCLUDES={snappy}",
        "-DENABLE_ZSTD=OFF",
        "-DHAVE_BUILTIN_EXTENSION_ZSTD=ON",
        f"-DHAVE_LIBZSTD={zstd / 'zstd.h'}",
        f"-DHAVE_LIBZSTD_INCLUDES={zstd}",
        "-DENABLE_ZLIB=OFF",
        "-DHAVE_BUILTIN_EXTENSION_ZLIB=ON",
        f"-DHAVE_LIBZ={zlib / 'zlib.h'}",
        f"-DHAVE_LIBZ_INCLUDES={zlib}",
    ]
    if os.name != "nt":
        args += [
            "-DENABLE_LZ4=OFF",
            "-DHAVE_BUILTIN_EXTENSION_LZ4=ON",
        ]
    return args


@task(name="rust-test")
def rust_test(c: Context) -> None:
    """fmt/clippy/test the CLEAN workspace only — NOT the WiredTiger crates.

    "Whole workspace" is exactly what this is not, and reading it that way
    costs real time. ``crates/Cargo.toml`` **excludes** six crates because they
    link WiredTiger: ``secantus-wt``, ``secantus-storage``,
    ``secantus-storage-py``, ``secantus-storage-adapter``,
    ``secantus-server-py`` and ``secantusdb``. That is the entire storage layer
    and the shipped binary. Cargo does not warn about an excluded crate, so this
    task reports success having never compiled them — a storage change can fail
    to build while this is green.

    For Rust-server work run ``./inv rust-gate`` (CLAUDE.md says so), which adds
    the WiredTiger-linked crates. To gate one of them by hand, run cargo from
    its own directory with ``SECANTUS_WT_INCLUDE`` / ``SECANTUS_WT_LIB`` set —
    see ``_rust_env``.
    """
    c.run(f"cd {_RUST_WORKSPACE_DIR} && cargo fmt --check", pty=PTY)
    c.run(f"cd {_RUST_WORKSPACE_DIR} && cargo clippy --all-targets -- -D warnings", pty=PTY)
    c.run(f"cd {_RUST_WORKSPACE_DIR} && cargo test", pty=PTY)


@task(name="rust-build")
def rust_build(c: Context) -> None:
    """Build the abi3 wheel for the Rust core into target/wheels/."""
    c.run(
        f"cd {_RUST_BINDINGS_DIR} && uv tool run maturin build --release",
        pty=PTY,
        env={"VIRTUAL_ENV": ""},
    )


@task(name="rust-parity")
def rust_parity(c: Context) -> None:
    """Build the Rust core and run the leaf-engine parity suites against it.

    Builds the extension, then runs the parity tests (sortkey + query) in an
    isolated interpreter (pymongo + the freshly built wheel) so they do not
    require the WiredTiger C extension to be installed. This mirrors how the
    parity gate runs in a WiredTiger-less environment; full CI also runs them
    via the normal pytest suite once the project wheel is built.

    ``--reinstall-package`` busts uv's cache: the wheel keeps the same
    name/version across rebuilds, so without it a stale build would be reused.
    """
    c.run(
        f"cd {_RUST_BINDINGS_DIR} && uv tool run maturin build --release --out dist",
        pty=PTY,
    )
    wheels = sorted(glob.glob(f"{_RUST_BINDINGS_DIR}/dist/*.whl"))
    if not wheels:
        raise SystemExit("no wheel produced by maturin")
    c.run(
        "uv run --no-project --reinstall-package secantus-core "
        f"--with pymongo --with pytest --with {shlex.quote(wheels[-1])} "
        # shapely / s2sphere / dateutil: the pure-Python geo + date paths the
        # aggregate/query parity corpora exercise — without them the Python
        # side of the geo curated cases errors with ModuleNotFoundError.
        "--with shapely --with s2sphere --with python-dateutil "
        "python -m pytest tests/test_rust_sortkey_parity.py tests/test_rust_query_parity.py "
        "tests/test_rust_update_parity.py tests/test_rust_expressions_parity.py "
        "tests/test_rust_projection_parity.py tests/test_rust_diff_parity.py "
        "tests/test_rust_aggregate_parity.py "
        "tests/test_rust_group_field_pushdown.py "
        "-o addopts= -p no:cacheprovider -q",
        pty=PTY,
    )


@task(name="rust-wt-test")
def rust_wt_test(c: Context) -> None:
    """fmt/clippy/test the secantus-wt WiredTiger FFI crate.

    Needs WiredTiger present: either set SECANTUS_WT_INCLUDE / SECANTUS_WT_LIB,
    or have it under build/*/wt-build (the project CMake output) or /tmp/wt-build.
    bindgen needs libclang (set LIBCLANG_PATH if not auto-found; ``_rust_env``
    fills in the conventional values when unset).
    """
    env = _rust_env()
    c.run(f"cd {_RUST_WT_DIR} && cargo fmt --check", pty=PTY, env=env)
    c.run(
        f"cd {_RUST_WT_DIR} && cargo clippy --all-targets --features bindgen -- -D warnings",
        pty=PTY,
        env=env,
    )
    c.run(f"cd {_RUST_WT_DIR} && cargo test --features bindgen", pty=PTY, env=env)


@task(name="wt-sys-refresh")
def wt_sys_refresh(c: Context, check: bool = False) -> None:
    """Regenerate crates/secantus-wiredtiger-sys/wiredtiger from vendor/wiredtiger.

    Applies the same cmake/patch_wt_*.py scripts as the wheel build and writes
    the digest to wiredtiger.sha256, which is committed. ``--check`` compares
    with the stamp instead (tests/test_wt_sys_fresh.py does the same).
    """
    flag = " --check" if check else ""
    c.run(f"{sys.executable} scripts/wt_sys_refresh.py{flag}", pty=PTY)


@task(name="wt-bindings-refresh")
def wt_bindings_refresh(c: Context) -> None:
    """Regenerate crates/secantus-wt/src/bindings.rs with bindgen.

    The committed file is what a build without the ``bindgen`` feature uses (a
    crates.io build, which needs no libclang); a build WITH it regenerates and
    fails if the two differ. Needs WiredTiger and libclang, as rust-wt-test.
    """
    env = {**_rust_env(), "SECANTUS_WT_BINDINGS_WRITE": "1"}
    c.run(f"cd {_RUST_WT_DIR} && cargo build --features bindgen", pty=PTY, env=env)


@task(name="rust-version-bump")
def rust_version_bump(c: Context, to: str = "", check: bool = False, line: str = "mdb") -> None:
    """Bump a Rust version line (``--to 0.5.3-beta.166``; ``--line pg`` for PG).

    Rewrites every ``[package] version`` on that line, every ``=`` pin on it,
    and every ``Cargo.lock`` that records one (the PG server's and the Python
    bindings' included), plus the version in every documented ``cargo install
    secantus-mdb --version ...`` (README, docs, crate READMEs), then fails if
    another version survives or a lockfile no longer resolves ``--locked``.
    The other line is not touched: ``mdb``
    (default) is the MongoDB crates, ``pg`` is secantus-pgcatalog / -pgplan /
    -pgwire / -pg. ``--check`` only verifies the lockfiles.
    """
    args = "--check" if check else to
    if not args:
        raise SystemExit("give --to <version> or --check")
    c.run(f"{sys.executable} scripts/rust_version_bump.py --line {line} {args}", pty=PTY)


@task(name="rust-storage-test")
def rust_storage_test(c: Context) -> None:
    """fmt/clippy/test the secantus-storage crate (the Rust Storage layer).

    Same WiredTiger / libclang prerequisites as ``rust-wt-test`` (it links
    WiredTiger transitively through secantus-wt).
    """
    env = _rust_env()
    c.run(f"cd {_RUST_STORAGE_DIR} && cargo fmt --check", pty=PTY, env=env)
    c.run(f"cd {_RUST_STORAGE_DIR} && cargo clippy --all-targets -- -D warnings", pty=PTY, env=env)
    c.run(f"cd {_RUST_STORAGE_DIR} && cargo test", pty=PTY, env=env)


@task(name="rust-adapter-test")
def rust_adapter_test(c: Context) -> None:
    """fmt/clippy/test the secantus-storage-adapter crate.

    Excluded from the clean workspace (links WiredTiger transitively), so the
    clean-workspace ``rust-test`` never covers it — run this after adapter
    changes. Same WiredTiger / libclang prerequisites as ``rust-wt-test``.
    """
    env = _rust_env()
    c.run(f"cd {_RUST_ADAPTER_DIR} && cargo fmt --check", pty=PTY, env=env)
    c.run(f"cd {_RUST_ADAPTER_DIR} && cargo clippy --all-targets -- -D warnings", pty=PTY, env=env)
    c.run(f"cd {_RUST_ADAPTER_DIR} && cargo test", pty=PTY, env=env)


@task(name="rust-pgserver-test")
def rust_pgserver_test(c: Context) -> None:
    """fmt/clippy/test the secantus-pg crate (the PostgreSQL server).

    Excluded from the clean workspace (links WiredTiger through
    secantus-storage), so the clean-workspace ``rust-test`` NEVER covers it and
    Cargo does not warn about that. Run this after any change under
    ``crates/secantus-pg``. Same WiredTiger / libclang prerequisites as
    ``rust-wt-test``.

    The pure-Rust halves (``secantus-pgcatalog`` / ``secantus-pgplan``) ARE in
    the clean workspace and are covered by ``rust-test``. The pgwire fork
    (``secantus-pgwire``) is not, and is gated here with it, as CI does.
    WiredTiger is the one ``_build_wiredtiger`` keeps current, as for
    ``rust-pgserver-build``.
    """
    env = _rust_env(_build_wiredtiger())
    for d in (_RUST_PGWIRE_DIR, _RUST_PGSERVER_DIR):
        c.run(f"cd {d} && cargo fmt --check", pty=PTY, env=env)
        c.run(f"cd {d} && cargo clippy --all-targets -- -D warnings", pty=PTY, env=env)
        c.run(f"cd {d} && cargo test", pty=PTY, env=env)


@task(name="rust-pgserver-build")
def rust_pgserver_build(c: Context, release: bool = False) -> None:
    """Build the standalone ``secantusd-pg`` binary.

    ``tests/test_rust_pgserver_slice.py`` SKIPS unless this has been run — a
    green pytest run proves nothing about the PostgreSQL server until the binary
    exists, so check the skip count, not just the exit code.

    It links the WiredTiger ``_build_wiredtiger`` keeps current, as
    ``rust-binary-build`` does, never the first one ``_find_wt_build`` finds:
    that is the wheel's ``build/cp312-*/wt-build`` wherever one was ever
    built, and on a Windows box with a September wheel build it was a
    WiredTiger without the snappy every new table asks for, so every server
    refused to start (2026-12-18).
    """
    env = _rust_env(_build_wiredtiger())
    flag = " --release" if release else ""
    c.run(f"cd {_RUST_PGSERVER_DIR} && cargo build{flag}", pty=PTY, env=env)


@task(name="rust-test-one")
def rust_test_one(
    c: Context,
    crate: str = "secantus-storage-adapter",
    test: str = "",
    name: str = "",
    nocapture: bool = False,
) -> None:
    """Run a single Rust test in a WiredTiger-linked crate (no fmt/clippy).

    The fast inner loop for iterating on one test. ``--crate`` is the dir under
    ``crates/`` (default the adapter crate, where the command-layer integration
    tests live); ``--test`` selects one integration-test binary (the file stem
    under that crate's ``tests/``); ``--name`` filters by test name; ``--nocapture``
    shows stdout / ``eprintln!``. WiredTiger / libclang prerequisites are the same
    as ``rust-wt-test`` (auto-filled when unset).

    Examples::

        inv rust-test-one --test command_crud_wt --name update_bit_operator
        inv rust-test-one --crate secantus-storage --test natural_order --nocapture
    """
    cmd = f"cd crates/{shlex.quote(crate)} && cargo test"
    if test:
        cmd += f" --test {shlex.quote(test)}"
    if name:
        cmd += f" {shlex.quote(name)}"
    if nocapture:
        cmd += " -- --nocapture"
    c.run(cmd, pty=PTY, env=_rust_env())


@task(name="rust-fmt")
def rust_fmt(c: Context) -> None:
    """`cargo fmt` the clean workspace + the WiredTiger-linked crates.

    The WT-linked crates (``-wt`` / ``-storage`` / ``-storage-adapter``) are
    excluded from the ``crates`` workspace, so a single workspace ``cargo fmt``
    doesn't reach them — format each separately. WiredTiger / libclang
    prerequisites as ``rust-wt-test`` (auto-filled).
    """
    env = _rust_env()
    c.run(f"cd {_RUST_WORKSPACE_DIR} && cargo fmt", pty=PTY, env=env)
    for d in (
        _RUST_WT_DIR,
        _RUST_STORAGE_DIR,
        _RUST_ADAPTER_DIR,
        _RUST_PGWIRE_DIR,
        _RUST_PGSERVER_DIR,
    ):
        c.run(f"cd {d} && cargo fmt", pty=PTY, env=env)


@task(name="rust-storage-py")
def rust_storage_py(c: Context) -> None:
    """Build the _secantus_storage extension and run its Python smoke test.

    Builds the WiredTiger-linking wheel with maturin, then runs the smoke test in
    an isolated interpreter (pymongo + the freshly built wheel) so it doesn't need
    the project's own WiredTiger extension installed. Same WiredTiger / libclang
    prerequisites as ``rust-wt-test``.
    """
    c.run(
        f"cd {_RUST_STORAGE_PY_DIR} && uv tool run maturin build --release --out dist",
        pty=PTY,
        env=_rust_env(),
    )
    wheels = sorted(glob.glob(f"{_RUST_STORAGE_PY_DIR}/dist/*.whl"))
    if not wheels:
        raise SystemExit("no wheel produced by maturin")
    c.run(
        "uv run --no-project --reinstall-package secantus-storage "
        f"--with pymongo --with pytest --with {shlex.quote(wheels[-1])} "
        "python -m pytest tests/test_rust_storage_smoke.py "
        "-o addopts= -p no:cacheprovider -q",
        pty=PTY,
    )


@task(name="rust-wt-build")
def rust_wt_build(c: Context, force: bool = False) -> None:
    """Build the vendored WiredTiger static lib the Rust crates link (cross-platform).

    Runs on Linux, macOS and Windows: a lean ``ENABLE_PYTHON=OFF`` build (no SWIG)
    from ``vendor/wiredtiger`` into ``build/rust-wt/wt-build``, discovered
    thereafter by ``_find_wt_build`` / ``_rust_env``. On Windows it uses the
    VS-bundled CMake + Ninja under the auto-detected MSVC environment — no
    Developer Command Prompt needed. ``--force`` rebuilds even if already present.

    Prerequisites: a C toolchain (Linux/macOS: cc + CMake + Ninja + liblz4-dev;
    Windows: Visual Studio 'Desktop development with C++' — VC tools + Windows
    SDK — which bundles CMake + Ninja). Idempotent; safe to call before every
    Rust binary/extension build.
    """
    _build_wiredtiger(force=force)


@task(name="rust-binary-test")
def rust_binary_test(c: Context) -> None:
    """Build the standalone ``secantusdb`` binary and run its smoke test.

    Builds WiredTiger if needed (``rust-wt-build``), then the WiredTiger-linking
    bin crate, then launches it from tests/test_rust_binary_smoke.py (ephemeral
    port, pymongo round-trip, clean SIGTERM exit) and, with the admin console
    built too (``rust-admin-build``), tests/test_rust_admin_console.py (the
    console as its own program, pointed at the binary) in an isolated
    interpreter.
    Same WiredTiger / libclang prerequisites as ``rust-wt-test``.
    """
    wt = _build_wiredtiger()
    c.run(f"cd {_RUST_BINARY_DIR} && cargo build", pty=os.name != "nt", env=_rust_env(wt))
    rust_admin_build(c)
    c.run(
        "uv run --no-project --with pymongo --with pytest "
        "python -m pytest tests/test_rust_binary_smoke.py tests/test_rust_admin_console.py "
        "-o addopts= -p no:cacheprovider -q",
        pty=os.name != "nt",
    )


@task(name="rust-admin-build")
def rust_admin_build(c: Context, release: bool = False) -> None:
    """Build ``secantus-mdb-admin``, the MongoDB server's admin console.

    A program of its own (crate ``secantus-admin``, a member of the clean
    workspace): it links no WiredTiger and connects to a running
    ``secantusd-mdb`` over the wire protocol. ``--release`` for an optimised
    build. tests/test_rust_admin_console.py and its browser twin look for the
    debug build here, beside the server's.
    """
    flag = " --release" if release else ""
    c.run(
        f"cd {_RUST_WORKSPACE_DIR} && cargo build -p secantus-admin --bin secantus-mdb-admin{flag}",
        pty=os.name != "nt",
        env=_rust_env(),
    )
    sub = "release" if release else "debug"
    ext = ".exe" if os.name == "nt" else ""
    print(f"binary: {_RUST_WORKSPACE_DIR}/target/{sub}/secantus-mdb-admin{ext}")


@task(name="rust-binary-build")
def rust_binary_build(c: Context, release: bool = False) -> None:
    """Build the standalone ``secantusdb`` binary (no smoke test) and print its path.

    The fast inner-loop build for the ten non-pymongo driver gauges, which run
    against the daemon binary. Builds WiredTiger first if needed
    (``rust-wt-build``) — which is what makes this work out-of-the-box on Windows.
    ``--release`` for an optimised build. WiredTiger / libclang prerequisites are
    auto-filled when unset (see ``_rust_env`` / ``_build_wiredtiger``).
    """
    wt = _build_wiredtiger()
    flag = " --release" if release else ""
    c.run(f"cd {_RUST_BINARY_DIR} && cargo build{flag}", pty=os.name != "nt", env=_rust_env(wt))
    sub = "release" if release else "debug"
    ext = ".exe" if os.name == "nt" else ""
    print(f"binary: {_RUST_BINARY_DIR}/target/{sub}/secantusd-mdb{ext}")


@task(name="rust-mdb-coverage")
def rust_mdb_coverage(c: Context, gauges: str = "", out: str = "", keep: bool = False) -> None:
    """Measure the Rust MongoDB server's line coverage and write ``docs/coverage.md``.

    Suites and driver gauges separately and combined (``scripts/rust_mdb_coverage.py``).
    Run it from the clean main checkout, where the gauges' toolchains and
    submodules are, through ``scripts/detached_run.py``: it takes about 45
    minutes. ``--gauges none`` measures the suites alone; ``--gauges go,java``
    picks gauges. WiredTiger / libclang prerequisites as ``rust-binary-build``.
    """
    wt = _build_wiredtiger()
    args = []
    if gauges:
        args += ["--gauges", gauges]
    if out:
        args += ["--out", out]
    if keep:
        args.append("--keep")
    cmd = shlex.join([sys.executable, "scripts/rust_mdb_coverage.py", *args])
    c.run(cmd, pty=os.name != "nt", env=_rust_env(wt))


@task(name="rust-server-build")
def rust_server_build(c: Context) -> None:
    """Rebuild the embedded ``_secantus_server`` extension into the project venv.

    Required before ``invoke validate --server rust`` / ``validate-one`` can see
    Rust-server code changes — the pymongo gauge imports the in-process
    ``RustServer`` from this extension, so a stale build silently measures old
    code. Rebuilds the WiredTiger-linking storage engine and reinstalls the
    editable package. WiredTiger / libclang prerequisites as ``rust-wt-test``.

    ``--inexact`` is load-bearing: this task's job is to rebuild ONE package,
    but a bare ``uv sync --extra dev --extra admin`` also *prunes* everything
    outside that extra set. That silently removed pelican / boto3 (breaking the
    website publish) and ``secantus-core`` (making the parity suite skip) for
    anyone who also had the sql / rust / website extras installed. ``--inexact``
    leaves extraneous packages alone so the rebuild is purely additive.

    Cross-platform: the CMake flag is passed via the environment (not an inline
    ``VAR=val`` shell prefix, which only works in a POSIX shell), and Windows
    needs swig<4.3 + libclang on top of the MSVC toolchain — see
    ``_storage_engine_build_env`` and the ``rust`` extra (``uv sync --extra rust``).
    """
    c.run(
        "uv sync --inexact --extra dev --extra admin --reinstall-package secantusdb",
        pty=os.name != "nt",
        env=_storage_engine_build_env(),
    )


@task(name="rust-wheel-build")
def rust_wheel_build(c: Context, out: str = "dist-storage") -> None:
    """Build the full ``secantus`` wheel with the Rust storage engine bundled.

    The ``SECANTUS_BUILD_STORAGE_ENGINE=ON`` wheel build (cross-platform): the
    produced wheel ships ``_secantus_storage``, the embedded ``_secantus_server``
    and the ``secantusd-mdb`` binary alongside WiredTiger's Python bindings — the
    same artifact the ``storage-engine`` CI job builds. Unlike ``rust-server-build``
    (which installs editable into the project venv), this emits a distributable
    ``.whl`` into ``--out`` (default ``dist-storage/``).

    Prerequisites as ``rust-server-build``; on Windows: Visual Studio C++ tools +
    Windows SDK, plus swig<4.3 + libclang (``uv sync --extra rust``).
    """
    c.run(f"uv build --wheel --out-dir {out}", pty=os.name != "nt", env=_storage_engine_build_env())
    print(f"wheel written to {out}/")


def _llvm_profdata() -> str:
    """Locate ``llvm-profdata`` from the active Rust toolchain (llvm-tools-preview)."""
    from shutil import which

    sysroot = subprocess.run(
        ["rustc", "--print", "sysroot"], capture_output=True, text=True, check=True
    ).stdout.strip()
    for p in glob.glob(f"{sysroot}/lib/rustlib/*/bin/llvm-profdata"):
        return p
    found = which("llvm-profdata")
    if found:
        return found
    raise SystemExit("llvm-profdata not found — run: rustup component add llvm-tools-preview")


@task(name="rust-pgo-refresh")
def rust_pgo_refresh(c: Context) -> None:
    """Regenerate the committed PGO profile for the embedded ``_secantus_server``.

    Two-stage profile-guided optimization (the checked-in-profile half of the
    PGO split): build the extension instrumented, drive the six-workload
    benchmark against it to collect a profile, merge it ``--sparse``, and commit
    it as ``crates/pgo/_secantus_server.profdata.tar.gz``. CMake feeds that
    profile to the normal release build via ``-Cprofile-use`` (see the server-ext
    block in ``CMakeLists.txt``). Measured ~12-19% on the write/aggregate paths
    over thin-LTO alone (``tasks/rust-perf-findings.md`` Finding 8).

    Re-run when the Rust hot paths change materially — the profile is only a
    hint (unmatched functions are ignored via ``-pgo-warn-missing-function``), so
    a stale profile is safe, just less optimal. Needs ``llvm-tools-preview``
    (``rustup component add llvm-tools-preview``) plus the WiredTiger / libclang
    build env (auto-filled like ``rust-server-build``).
    """
    import tarfile
    import tempfile

    profdata_tool = _llvm_profdata()
    committed = pathlib.Path("crates/pgo/_secantus_server.profdata.tar.gz")
    committed.parent.mkdir(parents=True, exist_ok=True)

    with tempfile.TemporaryDirectory(prefix="secantus-pgo-") as tmp:
        prof_dir = pathlib.Path(tmp)

        print("=== PGO stage 1: instrumented build (profile-generate) ===")
        env1 = _rust_env()
        env1["SECANTUS_PGO_GENERATE"] = str(prof_dir)
        c.run(
            "SKBUILD_CMAKE_DEFINE=SECANTUS_BUILD_STORAGE_ENGINE=ON "
            "uv sync --inexact --extra dev --extra admin --reinstall-package secantusdb",
            pty=PTY,
            env=env1,
        )

        print("=== PGO stage 2: collecting the profile (benchmark workloads) ===")
        env2 = _rust_env()
        env2["LLVM_PROFILE_FILE"] = str(prof_dir / "pgo-%p-%m.profraw")
        c.run(
            "uv run --no-sync python -m bench.compare_servers --n 10000 --reps 5 --no-mongod",
            pty=PTY,
            env=env2,
        )

        raws = glob.glob(str(prof_dir / "*.profraw"))
        if not raws:
            raise SystemExit("PGO: no .profraw produced — the instrumented build may not have run.")
        merged = prof_dir / "merged.profdata"
        print(f"=== PGO: merging {len(raws)} profraw → sparse profdata ===")
        c.run(
            f"{shlex.quote(profdata_tool)} merge --sparse "
            f"-o {shlex.quote(str(merged))} " + " ".join(shlex.quote(r) for r in raws)
        )
        with tarfile.open(committed, "w:gz") as tf:
            tf.add(merged, arcname="_secantus_server.profdata")
        print(f"=== PGO: wrote {committed} ({committed.stat().st_size // 1024} KiB) ===")

    print("=== PGO stage 3: rebuild the shipped extension with -Cprofile-use ===")
    rust_server_build(c)


@task(
    name="rust-stress",
    help={
        "workers": "Concurrent worker threads (default 16).",
        "iters": "Write-stop-restore cycles per worker (default 5).",
    },
)
def rust_stress(c: Context, workers: int = 16, iters: int = 5) -> None:
    """Hammer many concurrent embedded WiredTiger instances and assert no panic.

    Runs ``bench/wt_stress.py``: each worker spins up an embedded Rust server,
    writes CRUD history, stops it, reopens it in the same process, rebuilds it
    with ``secantusd-mdb restore`` and opens the result -- several WT
    connections per cycle, ``workers`` in parallel. Exercises the
    cross-server load that made WiredTiger's eviction thread panic under
    ``pytest -n auto``. Needs the ``_secantus_server`` extension (run
    ``rust-server-build`` first). Exits non-zero if any cycle fails.
    """
    c.run(
        f"uv run --no-sync python -m bench.wt_stress --workers {int(workers)} --iters {int(iters)}",
        pty=PTY,
        env=_rust_env(),
    )


@task(name="rust-bump")
def rust_bump(c: Context, to: str = "") -> None:
    """Bump every Rust crate (Cargo.toml + Cargo.lock) in lockstep.

    With no ``--to``, increments the beta pre-release
    (``0.5.3-beta.N`` → ``0.5.3-beta.(N+1)``) — the common per-slice bump. Pass
    ``--to`` for an explicit version, e.g. ``invoke rust-bump --to 0.5.4-beta.0``
    after a patch bump (which resets the beta label to 0 per CLAUDE.md). All Rust
    crates carry the same version (the WT-linked crates can't inherit a
    ``workspace.package`` version), so they're rewritten together. Reads the
    current version from ``secantus-core/Cargo.toml``.
    """
    core = pathlib.Path("crates/secantus-core/Cargo.toml")
    m = re.search(r'^version = "([^"]+)"', core.read_text(), re.M)
    if not m:
        raise SystemExit("could not read current version from secantus-core/Cargo.toml")
    old = m.group(1)
    if not to:
        bm = re.match(r"^(.*-beta\.)(\d+)$", old)
        if not bm:
            raise SystemExit(f"current version {old!r} is not '-beta.N'; pass --to=<version>")
        to = f"{bm.group(1)}{int(bm.group(2)) + 1}"
    if old == to:
        print(f"already at {to}")
        return
    changed = 0
    crates = pathlib.Path("crates")
    files = list(crates.rglob("Cargo.toml")) + list(crates.rglob("Cargo.lock"))
    for p in files:
        # Skip anything under a build-output target/ dir.
        if "target" in p.parts:
            continue
        text = p.read_text()
        if old in text:
            p.write_text(text.replace(old, to))
            changed += 1
    print(f"bumped {changed} files: {old} -> {to}")


@task(
    name="rust-gate",
    help={
        "pytest": "Also run the Python test suite (default True; --no-pytest to skip).",
        "deselect": "Comma-separated pytest node ids to deselect from the suite (default none).",
    },
)
def rust_gate(c: Context, pytest: bool = True, deselect: str = "") -> None:
    """Full pre-commit gate for Rust-server changes, in one task.

    Runs, in order: the clean-workspace fmt/clippy/test (``rust-test``); each
    WiredTiger-linked crate's fmt/clippy/test that the clean workspace can't
    cover (``rust-wt-test`` / ``rust-storage-test`` / ``rust-adapter-test``); the
    leaf-engine parity suites (``rust-parity``); and — unless ``--no-pytest`` —
    the full Python suite. This is the sequence that must be green before
    committing Rust work; previously assembled by hand every time.

    **Still not covered here**, because each needs its own build: the two PyO3
    WiredTiger crates (``rust-storage-py``, and the embedded handle built by
    ``rust-server-build``) and the standalone binary (``rust-binary-test``). If
    you touched those, run their tasks too — nothing else will.
    """
    steps = 8 if pytest else 7
    # ``==> [k/N] label`` phase markers: drive the Ops Board progress stepper
    # (secantus.opsboard.progress) and give a clear CLI banner per sub-step.
    print(f"==> [1/{steps}] cargo (clean ws)", flush=True)
    rust_test(c)
    print(f"==> [2/{steps}] wt crate", flush=True)
    rust_wt_test(c)
    print(f"==> [3/{steps}] storage crate", flush=True)
    rust_storage_test(c)
    print(f"==> [4/{steps}] adapter crate", flush=True)
    rust_adapter_test(c)
    print(f"==> [4b/{steps}] pgserver crate", flush=True)
    rust_pgserver_test(c)
    print(f"==> [5/{steps}] parity", flush=True)
    rust_parity(c)
    # Python lint + format — the parity suites are Python, but the cargo
    # fmt/clippy above only cover the Rust workspace, so a ruff slip in a parity
    # test (e.g. a too-long line) would pass the gate and red CI. Mirror CI's
    # `Lint` / `Format check` steps so it's caught before push.
    #
    # `.`, matching CI exactly. These said `src tests` until 2026-09-28, and for
    # a few hours after CI was widened to `.` they did NOT mirror it any more --
    # so this gate would pass while CI failed, which is the precise failure the
    # comment above says it exists to prevent. `test_build_provenance.py` now
    # pins the two to the same scope; change them together.
    print(f"==> [6/{steps}] ruff check", flush=True)
    c.run("uv run ruff check .", pty=PTY)
    print(f"==> [7/{steps}] ruff format", flush=True)
    c.run("uv run ruff format --check .", pty=PTY)
    if pytest:
        print(f"==> [8/{steps}] pytest", flush=True)
        cmd = "uv run --no-sync --extra dev --extra admin python -m pytest -q"
        for nodeid in (d for d in deselect.split(",") if d.strip()):
            cmd += f" --deselect {shlex.quote(nodeid.strip())}"
        c.run(cmd, pty=PTY, env=_rust_env())


@task(
    name="rust-ship",
    help={
        "message": "Commit message (include the Co-Authored-By trailer yourself).",
        "push": "Push HEAD:main after committing (default True; --no-push to stop at commit).",
        "pytest": "Run the Python suite as part of the gate (default True).",
        "deselect": "Passed through to rust-gate (see its help).",
    },
)
def rust_ship(
    c: Context,
    message: str,
    push: bool = True,
    pytest: bool = True,
    deselect: str = "",
) -> None:
    """One-shot: run the full gate, then commit tracked changes and push HEAD:main.

    Runs ``rust-gate`` (aborts the ship if anything is red), stages all tracked
    modifications **except** the vendored submodules and untracked gauge
    artefacts, commits with ``--message``, and — unless ``--no-push`` — pushes
    the current branch to ``main`` (this repo's feature-branch → main flow). New
    (untracked) files must be ``git add``-ed first; ``-u``-style staging only
    captures changes to already-tracked files plus deletions.
    """
    rust_gate(c, pytest=pytest, deselect=deselect)
    # Stage tracked changes only, excluding the vendored submodule pointers and
    # the untracked gauge outputs / scratch dirs that litter a dev tree.
    c.run(
        "git add -A -- . "
        "':(exclude)vendor' "
        "':(exclude)secantus-data' "
        "':(exclude,glob)docs/validation-report-*-rust-server.md'",
        pty=PTY,
    )
    c.run(f"git commit -m {shlex.quote(message)}", pty=PTY)
    if push:
        c.run("git push origin HEAD:main", pty=PTY)


# --- Canonical repro + PR-lifecycle tasks ---------------------------------
#
# These exist so the operations done on every rust-server slice — running an
# ad-hoc pymongo repro against the standalone binary, and the commit → push → PR
# → watch → merge lifecycle — are each a single ``./inv …`` command on the
# ``Bash(./inv *)`` allowlist, instead of bespoke compound shell lines (which
# re-prompt every time because each is textually unique). Build/repro env is
# auto-filled by ``_rust_env``, so never prefix these with ``export …``.


@task(
    name="rust-repro",
    help={
        "script": "path to a pymongo repro .py (run with `--binary <secantusdb>`)",
        "release": "build/use the release binary (default: True)",
    },
)
def rust_repro(c: Context, script: str, release: bool = True) -> None:
    """Build the standalone ``secantusdb`` binary, then run a pymongo repro script
    against it (the script is passed ``--binary <path>``). Write the repro with the
    editor, then ``./inv rust-repro <script>`` — no bespoke ``uv run python …``."""
    sub = "release" if release else "debug"
    flag = " --release" if release else ""
    wt = _build_wiredtiger()
    c.run(f"cd {_RUST_BINARY_DIR} && cargo build{flag}", pty=PTY, env=_rust_env(wt))
    binpath = f"{_RUST_BINARY_DIR}/target/{sub}/secantusd-mdb"
    c.run(f"uv run python {shlex.quote(script)} --binary {binpath}", pty=PTY, env=_rust_env(wt))


@task(name="gh-watch", help={"pr": "PR number"})
def gh_watch(c: Context, pr: str) -> None:
    """Watch a PR's CI checks to completion, then print the final states."""
    c.run(f"gh pr checks {shlex.quote(str(pr))} --watch --interval 30", pty=PTY, warn=True)
    c.run(f"gh pr checks {shlex.quote(str(pr))}", pty=PTY, warn=True)


@task(
    name="gh-merge",
    help={"pr": "PR number", "sync-branch": "local branch to reset to origin/main"},
)
def gh_merge(c: Context, pr: str, sync_branch: str = "rust-tasks") -> None:
    """Squash-merge a PR (keeping the remote branch), then fast-sync the local
    working branch to the new ``origin/main``. Replaces the bespoke
    ``gh pr merge … ; git fetch ; git checkout ; git reset --hard`` sequence."""
    c.run(f"gh pr merge {shlex.quote(str(pr))} --squash --delete-branch=false", pty=PTY)
    c.run("git fetch origin -q", pty=PTY)
    c.run(f"git checkout {shlex.quote(sync_branch)}", pty=PTY, warn=True)
    c.run("git reset --hard origin/main", pty=PTY)
    c.run("git log --oneline -2", pty=PTY)


@task(
    name="gh-ship",
    help={
        "branch": "feature branch to commit/push and open the PR from",
        "paths": "git pathspec to stage (default: everything but vendor / data / reports)",
        "msg-file": "file holding the commit message (line 1 becomes the PR title)",
        "body-file": "file holding the PR body markdown (PR skipped if absent)",
        "base": "PR base branch (default: main)",
    },
)
def gh_ship(
    c: Context,
    branch: str,
    paths: str = "",
    msg_file: str = "/tmp/secantus-commit.txt",
    body_file: str = "/tmp/secantus-pr.md",
    base: str = "main",
) -> None:
    """Stage ``paths``, commit with the message in ``msg_file``, push ``branch``,
    and open a PR (title = first line of ``msg_file``, body from ``body_file``).
    Write the two files with the editor first, then one ``./inv gh-ship -b
    <branch>`` runs the whole commit → push → PR lifecycle on the allowlist.

    The default ``paths`` stages **everything** tracked-or-new except ``vendor``,
    local ``secantus-data``, and the regenerated ``*-rust-server.md`` gauge
    reports — so a slice's crates + parity tests + backlog edits all go in
    together (passing ``--paths crates`` only staged crates and silently dropped
    sibling test/backlog changes)."""
    title = pathlib.Path(msg_file).read_text().splitlines()[0]
    if paths:
        c.run(f"git add {paths}", pty=PTY)
    else:
        c.run(
            "git add -A -- . "
            "':(exclude)vendor' "
            "':(exclude)secantus-data' "
            "':(exclude,glob)docs/validation-report-*-rust-server.md'",
            pty=PTY,
        )
    c.run(f"git commit -F {shlex.quote(msg_file)}", pty=PTY)
    c.run(f"git push -u origin {shlex.quote(branch)}", pty=PTY)
    if pathlib.Path(body_file).exists():
        c.run(
            f"gh pr create --base {shlex.quote(base)} --head {shlex.quote(branch)} "
            f"--title {shlex.quote(title)} --body-file {shlex.quote(body_file)}",
            pty=PTY,
        )
