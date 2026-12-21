"""The PyPI wheel builder (packaging/pypi/build_wheels.py) and its launcher.

The wheel repackages the Rust servers' release archives; publish-pypi.yml
smoke-tests the real wheels on Linux and macOS. These tests pin the parts a
smoke run cannot see going wrong quietly: the PEP 440 version, the platform
tag read from the binaries and the extension, the two wheels per platform
(``cp310-abi3`` with the in-process extension, ``py3-none`` without), the
RECORD hashes, the executable bits, the refusal of an unverified archive, and
the launcher's startup handling in both modes. The launcher against the REAL
extension is tests/test_pypi_inprocess_server.py.
"""

from __future__ import annotations

import base64
import hashlib
import importlib.util
import io
import struct
import sys
import tarfile
import time
import zipfile
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parent.parent
PYPI = ROOT / "packaging" / "pypi"


def _load(name: str, path: Path):
    spec = importlib.util.spec_from_file_location(name, path)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules[name] = module
    spec.loader.exec_module(module)
    return module


build_wheels = _load("secantus_pypi_build_wheels", PYPI / "build_wheels.py")
sys.path.insert(0, str(PYPI))
try:
    from secantusdb import _server as launcher
finally:
    sys.path.remove(str(PYPI))


@pytest.mark.parametrize(
    ("semver", "pep440"),
    [
        ("0.5.3-beta.196", "0.5.3b196"),
        ("1.2.3-alpha.4", "1.2.3a4"),
        ("1.2.3-rc.1", "1.2.3rc1"),
        ("1.0.0", "1.0.0"),
    ],
)
def test_pep440(semver: str, pep440: str) -> None:
    assert build_wheels.pep440(semver) == pep440


@pytest.mark.parametrize("bad", ["0.5.3-beta", "0.5.3-dev.1", "v0.5.3", "0.5"])
def test_pep440_refuses_an_unknown_shape(bad: str) -> None:
    with pytest.raises(ValueError):
        build_wheels.pep440(bad)


def _elf(*glibc: str) -> bytes:
    return b"\x7fELF" + b"\x00" * 60 + b"".join(f"GLIBC_{v}\x00".encode() for v in glibc)


def _macho(major: int, minor: int, *, legacy: bool = False) -> bytes:
    version = (major << 16) | (minor << 8)
    if legacy:
        command = struct.pack("<4I", 0x24, 16, version, version)
    else:
        command = struct.pack("<6I", 0x32, 24, 1, version, version, 0)
    unrelated = struct.pack("<2I", 0x19, 8)  # LC_SEGMENT_64, skipped
    header = struct.pack("<8I", 0xFEEDFACF, 0x0100000C, 0, 2, 2, len(unrelated + command), 0, 0)
    return header + unrelated + command


def test_glibc_floor_is_the_newest_symbol_version() -> None:
    assert build_wheels.glibc_floor(_elf("2.2.5", "2.17", "2.34", "2.9")) == (2, 34)


def test_glibc_floor_refuses_a_binary_without_glibc() -> None:
    with pytest.raises(ValueError):
        build_wheels.glibc_floor(_elf())
    with pytest.raises(ValueError):
        build_wheels.glibc_floor(b"MZ not elf")


def test_macos_floor_reads_build_version_and_the_legacy_command() -> None:
    assert build_wheels.macos_floor(_macho(11, 0)) == (11, 0)
    assert build_wheels.macos_floor(_macho(10, 15, legacy=True)) == (10, 15)


def test_platform_tags() -> None:
    linux = "x86_64-unknown-linux-gnu"
    mac = "aarch64-apple-darwin"
    assert build_wheels.platform_tag(linux, [_elf("2.17"), _elf("2.28")]) == "manylinux_2_28_x86_64"
    # pip matches macOS 11+ wheels only with a 0 minor.
    assert build_wheels.platform_tag(mac, [_macho(14, 2), _macho(11, 0)]) == "macosx_14_0_arm64"
    assert build_wheels.platform_tag(WINDOWS, [_pe(), _pe()]) == "win_amd64"
    with pytest.raises(ValueError, match="PE"):
        build_wheels.platform_tag(WINDOWS, [_pe(), _elf("2.17")])


WINDOWS = "x86_64-pc-windows-msvc"


def _pe() -> bytes:
    return b"MZ" + b"\x00" * 62 + b"PE\x00\x00"


def _archive(assets: Path, stem: str, name: str, payload: bytes, *, sha: str | None = None) -> None:
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w:gz") as tar:
        info = tarfile.TarInfo(f"{stem}/{name}")
        info.size = len(payload)
        info.mode = 0o755
        tar.addfile(info, io.BytesIO(payload))
    data = buf.getvalue()
    (assets / f"{stem}.tar.gz").write_bytes(data)
    digest = sha if sha is not None else hashlib.sha256(data).hexdigest()
    (assets / f"{stem}.tar.gz.sha256").write_text(f"{digest}  {stem}.tar.gz\n")


TARGET = "x86_64-unknown-linux-gnu"


@pytest.fixture
def assets(tmp_path: Path) -> Path:
    d = tmp_path / "assets"
    d.mkdir()
    _archive(d, f"secantusdb-0.5.3-beta.7-{TARGET}", "secantusd-mdb", _elf("2.17", "2.31"))
    _archive(d, f"secantusd-pg-0.1.0-beta.2-{TARGET}", "secantusd-pg", _elf("2.35"))
    # The extension needs a newer glibc than either binary, so the two
    # wheels' platform tags differ: each is read from what that wheel holds.
    _archive(d, f"secantusdb-ext-0.5.3-beta.7-{TARGET}", EXTENSION, _elf("2.17", "2.36"))
    return d


EXTENSION = "_secantus_server.abi3.so"


def _build_both(assets: Path, out: Path) -> tuple[Path, Path]:
    abi3, fallback = build_wheels.build_wheels(TARGET, assets, out, "0.5.3-beta.7", "0.1.0-beta.2")
    return abi3, fallback


def _build(assets: Path, out: Path) -> Path:
    return _build_both(assets, out)[0]


def test_the_abi3_wheel_carries_the_extension_and_the_fallback_does_not(
    assets: Path, tmp_path: Path
) -> None:
    abi3, fallback = _build_both(assets, tmp_path / "dist")
    assert abi3.name == "secantusdb-0.5.3b7-cp310-abi3-manylinux_2_36_x86_64.whl"
    assert fallback.name == "secantusdb-0.5.3b7-py3-none-manylinux_2_35_x86_64.whl"
    dist_info = "secantusdb-0.5.3b7.dist-info"
    with zipfile.ZipFile(abi3) as zf:
        # Inside the package, never at the top of site-packages.
        assert f"secantusdb/{EXTENSION}" in zf.namelist()
        assert not any(n.startswith("_secantus_server") for n in zf.namelist())
        assert zf.read(f"secantusdb/{EXTENSION}").startswith(b"\x7fELF")
        wheel_file = zf.read(f"{dist_info}/WHEEL").decode()
        assert "Tag: cp310-abi3-manylinux_2_36_x86_64" in wheel_file
        assert "Root-Is-Purelib: false" in wheel_file
    with zipfile.ZipFile(fallback) as zf:
        assert not any("_secantus_server" in n for n in zf.namelist())
        assert {"secantusdb/bin/secantusd-mdb", "secantusdb/bin/secantusd-pg"} <= set(zf.namelist())
        assert "Tag: py3-none-manylinux_2_35_x86_64" in zf.read(f"{dist_info}/WHEEL").decode()


def test_a_release_without_the_extension_archive_is_refused(assets: Path, tmp_path: Path) -> None:
    # The launcher runs in process by default: a wheel set with no extension
    # would fail every MongoServer() on CPython.
    (assets / f"secantusdb-ext-0.5.3-beta.7-{TARGET}.tar.gz").unlink()
    with pytest.raises(FileNotFoundError):
        _build_both(assets, tmp_path / "dist")


def test_an_extension_archive_with_a_bad_checksum_is_refused(assets: Path, tmp_path: Path) -> None:
    _archive(
        assets,
        f"secantusdb-ext-0.5.3-beta.7-{TARGET}",
        EXTENSION,
        _elf("2.35"),
        sha="0" * 64,
    )
    with pytest.raises(ValueError, match="sha256"):
        _build_both(assets, tmp_path / "dist")


@pytest.mark.parametrize("which", [0, 1], ids=["abi3", "fallback"])
def test_wheel_contents_tag_and_record(assets: Path, tmp_path: Path, which: int) -> None:
    wheel = _build_both(assets, tmp_path / "dist")[which]
    with zipfile.ZipFile(wheel) as zf:
        names = set(zf.namelist())
        dist_info = "secantusdb-0.5.3b7.dist-info"
        assert {
            "secantusdb/__init__.py",
            "secantusdb/_server.py",
            "secantusdb/_cli.py",
            "secantusdb/bin/secantusd-mdb",
            "secantusdb/bin/secantusd-pg",
            f"{dist_info}/METADATA",
            f"{dist_info}/WHEEL",
            f"{dist_info}/RECORD",
            f"{dist_info}/entry_points.txt",
            f"{dist_info}/licenses/LICENSE",
            f"{dist_info}/licenses/LICENSE-ICU",
        } <= names
        # No deprecated Python server goes in the wheel.
        assert not any(n.startswith("secantus/") for n in names)
        for binary in ("secantusd-mdb", "secantusd-pg"):
            mode = zf.getinfo(f"secantusdb/bin/{binary}").external_attr >> 16
            assert mode & 0o111, f"{binary} is not executable"
        # The tag is the newest glibc any native file in THIS wheel needs.
        tag = wheel.name.removeprefix("secantusdb-0.5.3b7-").removesuffix(".whl")
        assert f"Tag: {tag}\n" in zf.read(f"{dist_info}/WHEEL").decode()
        metadata = zf.read(f"{dist_info}/METADATA").decode()
        assert "Name: SecantusDB\nVersion: 0.5.3b7\n" in metadata
        assert "| 0.5.3-beta.7 |" in metadata and "| 0.1.0-beta.2 |" in metadata
        entry_points = zf.read(f"{dist_info}/entry_points.txt").decode()
        assert "secantusd-mdb = secantusdb._cli:mongodb" in entry_points
        assert "secantusd-pg = secantusdb._cli:postgres" in entry_points
        record = zf.read(f"{dist_info}/RECORD").decode().splitlines()
        listed = {}
        for line in record:
            path, digest, size = line.rsplit(",", 2)
            listed[path] = (digest, size)
        assert set(listed) == names
        for path, (digest, size) in listed.items():
            if path.endswith("/RECORD"):
                assert digest == size == ""
                continue
            data = zf.read(path)
            want = base64.urlsafe_b64encode(hashlib.sha256(data).digest()).rstrip(b"=").decode()
            assert digest == f"sha256={want}" and int(size) == len(data), path


def test_an_archive_with_the_old_binary_name_still_builds(assets: Path, tmp_path: Path) -> None:
    # Releases up to 0.5.3-beta.196 shipped the MongoDB binary as secantusd-rs.
    _archive(assets, f"secantusdb-0.5.3-beta.7-{TARGET}", "secantusd-rs", _elf("2.17"))
    with zipfile.ZipFile(_build(assets, tmp_path / "dist")) as zf:
        assert "secantusdb/bin/secantusd-mdb" in zf.namelist()


def test_a_checksum_mismatch_is_refused(assets: Path, tmp_path: Path) -> None:
    _archive(
        assets, f"secantusd-pg-0.1.0-beta.2-{TARGET}", "secantusd-pg", _elf("2.35"), sha="0" * 64
    )
    with pytest.raises(ValueError, match="sha256"):
        _build(assets, tmp_path / "dist")


def test_an_archive_without_a_checksum_is_refused(assets: Path, tmp_path: Path) -> None:
    (assets / f"secantusdb-0.5.3-beta.7-{TARGET}.tar.gz.sha256").unlink()
    with pytest.raises(FileNotFoundError, match="unverified"):
        _build(assets, tmp_path / "dist")


def _fake_binary(bin_dir: Path, name: str, body: str) -> None:
    bin_dir.mkdir(exist_ok=True)
    path = bin_dir / name
    path.write_text(f"#!{sys.executable}\nimport sys, time\n{body}\n")
    path.chmod(0o755)


@pytest.mark.skipif(sys.platform == "win32", reason="the stand-in binaries are #! scripts")
def test_launcher_reads_the_bound_port_and_cleans_up(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    bin_dir = tmp_path / "bin"
    # Prints a line of noise, the banner, then floods output: the launcher must
    # keep draining the pipe after the banner or the child blocks.
    _fake_binary(
        bin_dir,
        "secantusd-mdb",
        'print("starting", flush=True)\n'
        'print("secantusd-mdb listening on 127.0.0.1:41234", flush=True)\n'
        'print("x" * 200000, flush=True)\n'
        "time.sleep(60)",
    )
    monkeypatch.setattr(launcher, "_BIN_DIR", bin_dir)
    server = launcher.MongoServer(startup_timeout=20, embedded=False).start()
    try:
        assert (server.host, server.port) == ("127.0.0.1", 41234)
        assert server.uri == "mongodb://127.0.0.1:41234/"
        storage = server.storage_path
        assert storage is not None and storage.is_dir()
    finally:
        server.stop()
    assert not storage.exists()


@pytest.mark.skipif(sys.platform == "win32", reason="the stand-in binaries are #! scripts")
def test_launcher_reports_a_server_that_exits(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    bin_dir = tmp_path / "bin"
    _fake_binary(bin_dir, "secantusd-pg", 'print("cannot open storage", flush=True)\nsys.exit(3)')
    monkeypatch.setattr(launcher, "_BIN_DIR", bin_dir)
    kept = tmp_path / "data"
    with pytest.raises(launcher.ServerStartError, match="cannot open storage"):
        launcher.PostgresServer(kept, startup_timeout=20).start()
    # A storage path the caller named is theirs: never removed.
    assert kept.is_dir()


def test_binary_path_refuses_an_unknown_name() -> None:
    with pytest.raises(ValueError):
        launcher.binary_path("mongod")


@pytest.mark.parametrize("windows", [False, True])
def test_binary_path_names_the_platforms_executable(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, windows: bool
) -> None:
    name = "secantusd-mdb.exe" if windows else "secantusd-mdb"
    (tmp_path / name).write_bytes(b"")
    monkeypatch.setattr(launcher, "_BIN_DIR", tmp_path)
    monkeypatch.setattr(launcher, "_WINDOWS", windows)
    assert launcher.binary_path("secantusd-mdb") == tmp_path / name
    # The PostgreSQL server is not in this bin directory: named in the error.
    with pytest.raises(FileNotFoundError, match="secantusd-pg"):
        launcher.binary_path("secantusd-pg")


@pytest.fixture
def windows_assets(tmp_path: Path) -> Path:
    """A Windows release: the binary and the extension, and no secantusd-pg
    (no secantusd-pg release has a Windows archive yet)."""
    d = tmp_path / "win-assets"
    d.mkdir()
    _archive(d, f"secantusdb-0.5.3-beta.7-{WINDOWS}", "secantusd-mdb.exe", _pe())
    _archive(d, f"secantusdb-ext-0.5.3-beta.7-{WINDOWS}", "_secantus_server.pyd", _pe())
    return d


def test_the_windows_wheels(windows_assets: Path, tmp_path: Path) -> None:
    """`win_amd64`: the `.exe` and the extension as a bare `.pyd` (CPython on
    Windows has no `.abi3` suffix), no secantusd-pg and no console script for
    it."""
    abi3, fallback = build_wheels.build_wheels(
        WINDOWS, windows_assets, tmp_path / "dist", "0.5.3-beta.7", "0.1.0-beta.2"
    )
    assert abi3.name == "secantusdb-0.5.3b7-cp310-abi3-win_amd64.whl"
    assert fallback.name == "secantusdb-0.5.3b7-py3-none-win_amd64.whl"
    dist_info = "secantusdb-0.5.3b7.dist-info"
    for wheel, extension in ((abi3, True), (fallback, False)):
        with zipfile.ZipFile(wheel) as zf:
            names = set(zf.namelist())
            assert "secantusdb/bin/secantusd-mdb.exe" in names
            assert not any("secantusd-pg" in n for n in names)
            assert ("secantusdb/_secantus_server.pyd" in names) is extension
            assert not any(n.endswith(".so") for n in names)
            entry_points = zf.read(f"{dist_info}/entry_points.txt").decode()
            assert entry_points == "[console_scripts]\nsecantusd-mdb = secantusdb._cli:mongodb\n"


def test_a_windows_secantusd_pg_goes_in_once_a_release_has_one(
    windows_assets: Path, tmp_path: Path
) -> None:
    _archive(windows_assets, f"secantusd-pg-0.1.0-beta.2-{WINDOWS}", "secantusd-pg.exe", _pe())
    abi3, _ = build_wheels.build_wheels(
        WINDOWS, windows_assets, tmp_path / "dist", "0.5.3-beta.7", "0.1.0-beta.2"
    )
    with zipfile.ZipFile(abi3) as zf:
        assert "secantusdb/bin/secantusd-pg.exe" in zf.namelist()
        entry_points = zf.read("secantusdb-0.5.3b7.dist-info/entry_points.txt").decode()
        assert "secantusd-pg = secantusdb._cli:postgres" in entry_points


def test_linux_still_requires_secantusd_pg(assets: Path, tmp_path: Path) -> None:
    (assets / f"secantusd-pg-0.1.0-beta.2-{TARGET}.tar.gz").unlink()
    with pytest.raises(FileNotFoundError):
        _build_both(assets, tmp_path / "dist")


# --- the in-process mode, against a stand-in for the extension -------------
#
# These pin what the launcher does around the extension: the arguments it
# passes, its errors, and its cleanup. The same paths against the real
# extension are tests/test_pypi_inprocess_server.py.


_FAKE_TOKEN = "s3cr3t-T0ken_of-the.console"


class _FakeRustServer:
    instances: list[_FakeRustServer] = []

    def __init__(self, storage_path: str, **kwargs) -> None:
        self.storage_path = storage_path
        self.kwargs = kwargs
        self.address = ("127.0.0.1", 45678)
        # As the extension: a console only when a port for one was passed.
        port = kwargs.get("admin_port")
        self.admin_url = (
            None if port is None else f"http://127.0.0.1:{port or 45679}/?t={_FAKE_TOKEN}"
        )
        self.stopped = 0
        self.abandoned = False
        self.stop_error: Exception | None = None
        _FakeRustServer.instances.append(self)

    def stop(self) -> None:
        self.stopped += 1
        if self.stop_error is not None:
            raise self.stop_error

    def _abandon_after_fork(self) -> None:
        self.abandoned = True


@pytest.fixture
def fake_extension(monkeypatch: pytest.MonkeyPatch):
    import types

    module = types.ModuleType("secantusdb._secantus_server")
    module.RustServer = _FakeRustServer  # type: ignore[attr-defined]
    _FakeRustServer.instances = []
    monkeypatch.setitem(sys.modules, "secantusdb._secantus_server", module)
    return module


def test_in_process_is_the_default_and_passes_the_daemon_defaults(fake_extension) -> None:
    with launcher.MongoServer() as server:
        assert server.embedded
        (handle,) = _FakeRustServer.instances
        # The daemon's defaults: a replica set (change streams and
        # transactions need one), mongod's test commands off, TTL on at 60s.
        assert handle.kwargs == {
            "port": 0,
            "replica_set_name": "secantus",
            "enable_test_commands": False,
            "ttl_sweep_seconds": 60.0,
        }
        assert server.uri == "mongodb://127.0.0.1:45678/"
        storage = server.storage_path
        assert storage is not None and storage.is_dir()
        assert handle.storage_path == str(storage)
        assert server.output == ""
    assert handle.stopped == 1
    assert not storage.exists()


def test_a_missing_extension_names_embedded_false(monkeypatch: pytest.MonkeyPatch) -> None:
    # What the py3-none fallback wheel gives: no silent subprocess.
    monkeypatch.setitem(sys.modules, "secantusdb._secantus_server", None)
    with pytest.raises(launcher.ServerStartError, match="embedded=False"):
        launcher.MongoServer().start()


def test_a_start_failure_raises_server_start_error_and_removes_the_temp_dir(
    fake_extension, monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    def refuse(storage_path: str, **kwargs):
        refuse.path = storage_path
        raise RuntimeError("failed to open storage: WT lock held")

    monkeypatch.setattr(fake_extension, "RustServer", refuse)
    with pytest.raises(launcher.ServerStartError, match="WT lock held") as info:
        launcher.MongoServer().start()
    assert isinstance(info.value.__cause__, RuntimeError)
    assert not Path(refuse.path).exists()
    # A directory the caller named is theirs: never removed.
    kept = tmp_path / "data"
    with pytest.raises(launcher.ServerStartError):
        launcher.MongoServer(kept).start()
    assert kept.is_dir()


def test_a_failed_close_raises_and_keeps_the_store(fake_extension) -> None:
    server = launcher.MongoServer().start()
    (handle,) = _FakeRustServer.instances
    handle.stop_error = RuntimeError("closing the store failed: checkpoint")
    with pytest.raises(RuntimeError, match="did not stop cleanly"):
        server.stop()
    storage = server.storage_path
    assert storage is not None and storage.is_dir()
    # Stopping again is a no-op, and still never removes the evidence.
    server.stop()
    assert storage.is_dir()
    import shutil

    shutil.rmtree(storage)


def test_a_forked_child_disowns_the_server(fake_extension) -> None:
    server = launcher.MongoServer().start()
    (handle,) = _FakeRustServer.instances
    try:
        # What os.register_at_fork runs in the child.
        launcher._disown_in_child()
        assert handle.abandoned
        # The child can still reach the parent's server over TCP...
        assert server.uri == "mongodb://127.0.0.1:45678/"
        # ...but cannot stop it, or start it again.
        with pytest.raises(launcher.ForkedServerError):
            server.stop()
        with pytest.raises(launcher.ForkedServerError):
            server.start()
        # Leaving the parent's `with` block in the child stops nothing.
        server.__exit__(None, None, None)
        assert handle.stopped == 0
    finally:
        # Back to the "parent" for cleanup.
        server._forked = False
        server._tempdir = str(server.storage_path)
        server.stop()


def test_postgres_server_has_no_embedded_argument() -> None:
    # It accepts no argument it cannot honour: PostgreSQL is a child process
    # until an in-process PostgreSQL server ships.
    with pytest.raises(TypeError):
        launcher.PostgresServer(embedded=True)  # type: ignore[call-arg]


# --- the admin console option ------------------------------------------------
#
# `MongoServer(admin=True)` against stand-ins: what the launcher passes, what
# it exposes, and that the console's token stays out of everything that is
# shown or logged. Against the real extension and the real binary:
# tests/test_pypi_inprocess_server.py and tests/test_pypi_child_server.py.


def test_in_process_admin_passes_the_port_and_exposes_the_console(fake_extension) -> None:
    with launcher.MongoServer(admin=True) as server:
        (handle,) = _FakeRustServer.instances
        assert handle.kwargs["admin_port"] == 0
        assert server.admin_url == f"http://127.0.0.1:45679/?t={_FAKE_TOKEN}"
        assert server.admin_address == ("127.0.0.1", 45679)
        assert server.admin_token == _FAKE_TOKEN
        # The token is a secret: not in the repr, which names the console.
        assert _FAKE_TOKEN not in repr(server) and _FAKE_TOKEN not in str(server)
        assert repr(server) == (
            "<MongoServer (in-process) at 127.0.0.1:45678, admin console on 127.0.0.1:45679>"
        )
        assert _FAKE_TOKEN not in server.output
    assert (server.admin_url, server.admin_address, server.admin_token) == (None, None, None)
    assert repr(server) == "<MongoServer (in-process) not running>"

    # A port of the caller's choosing turns the console on by itself.
    _FakeRustServer.instances = []
    with launcher.MongoServer(admin_port=8123) as server:
        (handle,) = _FakeRustServer.instances
        assert handle.kwargs["admin_port"] == 8123
        assert server.admin_address == ("127.0.0.1", 8123)
    # No console unless asked for one.
    _FakeRustServer.instances = []
    with launcher.MongoServer() as server:
        (handle,) = _FakeRustServer.instances
        assert "admin_port" not in handle.kwargs
        assert (server.admin_url, server.admin_address, server.admin_token) == (None, None, None)
        assert repr(server) == "<MongoServer (in-process) at 127.0.0.1:45678>"


def test_a_console_asked_for_and_not_served_is_a_start_failure(
    fake_extension, monkeypatch: pytest.MonkeyPatch
) -> None:
    # An extension that started the server and no console: never a server
    # without the console the caller asked for.
    class _NoConsole(_FakeRustServer):
        def __init__(self, storage_path: str, **kwargs) -> None:
            super().__init__(storage_path, **kwargs)
            self.admin_url = None

    monkeypatch.setattr(fake_extension, "RustServer", _NoConsole)
    server = launcher.MongoServer(admin=True)
    with pytest.raises(launcher.ServerStartError, match="did not start in-process"):
        server.start()
    (handle,) = _FakeRustServer.instances
    assert handle.stopped == 1
    assert server.storage_path is not None and not server.storage_path.exists()
    assert server.admin_url is None


@pytest.mark.parametrize("port", [-1, 65536])
def test_an_admin_port_out_of_range_is_refused(port: int) -> None:
    with pytest.raises(ValueError, match="admin_port"):
        launcher.MongoServer(admin_port=port)


def test_postgres_server_has_no_admin_argument() -> None:
    # The console is the MongoDB server's: no argument that would do nothing.
    with pytest.raises(TypeError):
        launcher.PostgresServer(admin=True)  # type: ignore[call-arg]


def _stand_in(tmp_path: Path, monkeypatch: pytest.MonkeyPatch, body: str):
    """A `MongoServer` whose child process is this Python running `body`
    with the arguments `secantusd-mdb` would have been given. Unlike the
    `#!` stand-ins above, it runs on Windows too."""
    script = tmp_path / "stand_in.py"
    script.write_text(f"import sys, time\n{body}\n")
    monkeypatch.setattr(launcher, "binary_path", lambda name: Path(sys.executable))

    class _StandIn(launcher.MongoServer):
        def _args(self, storage: Path) -> list[str]:
            return [str(script), *super()._args(storage)]

    return _StandIn


def test_child_process_admin_reads_the_console_line_and_keeps_the_token_out_of_output(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    # The console's line comes after the listening line, as the binary
    # prints them, here after a pause: start() must wait for it.
    stand_in = _stand_in(
        tmp_path,
        monkeypatch,
        "port = sys.argv[sys.argv.index('--admin-port') + 1]\n"
        'print("secantusd-mdb listening on 127.0.0.1:41234", flush=True)\n'
        "time.sleep(1)\n"
        f'print("admin console on http://127.0.0.1:41235/?t={_FAKE_TOKEN}", flush=True)\n'
        'print("asked for port " + port, flush=True)\n'
        "time.sleep(60)",
    )
    server = stand_in(embedded=False, admin=True, startup_timeout=30).start()
    try:
        assert server.uri == "mongodb://127.0.0.1:41234/"
        assert server.admin_url == f"http://127.0.0.1:41235/?t={_FAKE_TOKEN}"
        assert server.admin_address == ("127.0.0.1", 41235)
        assert server.admin_token == _FAKE_TOKEN
        assert repr(server) == (
            "<MongoServer (child process) at 127.0.0.1:41234, admin console on 127.0.0.1:41235>"
        )
        deadline = time.monotonic() + 20
        while "asked for port" not in server.output and time.monotonic() < deadline:
            time.sleep(0.05)
        # `--admin-port 0`: a free port, on the binary's default loopback bind.
        assert "asked for port 0" in server.output
        # The line is kept for diagnosis, without the secret in it.
        assert "admin console on http://127.0.0.1:41235/?t=<token>" in server.output
        assert _FAKE_TOKEN not in server.output
    finally:
        server.stop()
    assert (server.admin_url, server.admin_address, server.admin_token) == (None, None, None)


def test_child_process_without_admin_passes_no_admin_flag(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    stand_in = _stand_in(
        tmp_path,
        monkeypatch,
        'print("args " + " ".join(sys.argv[1:]), flush=True)\n'
        'print("secantusd-mdb listening on 127.0.0.1:41234", flush=True)\n'
        "time.sleep(60)",
    )
    server = stand_in(embedded=False, startup_timeout=30).start()
    try:
        assert "--admin" not in server.output and "args --port 0" in server.output
        assert server.admin_url is None
        assert repr(server) == "<MongoServer (child process) at 127.0.0.1:41234>"
    finally:
        server.stop()


def test_a_child_that_serves_no_console_when_asked_is_a_start_failure(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    # A binary that listens and then exits without its console (an old one
    # would refuse the flag before listening; this is the worse case).
    stand_in = _stand_in(
        tmp_path,
        monkeypatch,
        'print("secantusd-mdb listening on 127.0.0.1:41234", flush=True)\n'
        'print("failed to start the admin console on 127.0.0.1:1: taken", flush=True)\n'
        "sys.exit(1)",
    )
    server = stand_in(embedded=False, admin_port=1, startup_timeout=30)
    with pytest.raises(launcher.ServerStartError, match="failed to start the admin console"):
        server.start()
    assert server.admin_url is None and server._proc is None
