#!/usr/bin/env python
"""Capture the admin console's documentation screenshots.

Starts a throwaway ``secantusd-mdb`` on a fixed loopback port and its
admin console, ``secantus-mdb-admin``, pointed at it, seeds the server with
a small fictional dataset over the wire, and drives Playwright over every
page of the console: clicking, filling and submitting where a static ``GET`` would
only show an empty form. The PNGs land in ``docs/screenshots/``, which is
the single source for all three surfaces that show them: ``docs/admin.md``
references them directly, ``README.md`` links one on
raw.githubusercontent, and the Pelican build copies its four out at build
time (``website/tasks.py`` SITE_SCREENSHOTS).

The console photographed is the program ``secantus-mdb-admin``
(``crates/secantus-admin``), a client of the server, so the script needs
both built: the server from ``--binary PATH``, else ``SECANTUSDB_BIN``,
else the newest of ``crates/secantusdb/target/{release,debug}``; the
console from ``--console PATH``, else ``SECANTUS_ADMIN_BIN``, else the
newest of ``crates/target/{release,debug}``.

Everything the shots contain is synthetic: fictional customers,
``user@example.com`` addresses, and a storage path under a temp dir that
is rewritten to ``/var/lib/secantus`` in the DOM before the shutter
fires. No developer home directory, hostname or real data appears in a
committed image, and neither does the console's token.

Regenerate on every release (the ``secantusdb-release`` skill lists this
as a mandatory pre-flight step)::

    uv run python -m invoke admin-screenshots

or directly, for one page while iterating::

    uv run python scripts/admin_screenshots.py --only dashboard --headed
"""

from __future__ import annotations

import argparse
import contextlib
import datetime as dt
import os
import re
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
from collections import deque
from collections.abc import Callable, Iterator
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

REPO_ROOT = Path(__file__).resolve().parent.parent
# Deliberately not under docs/_static/: that whole directory is copied into
# every Sphinx build verbatim, and Sphinx *also* copies each referenced
# image into _images/ — so 5 MB of screenshots there ships twice.
DEFAULT_OUT_DIR = REPO_ROOT / "docs" / "screenshots"


# Fixed so the "connected to" badge in every page header renders the same
# string across regenerations — an ephemeral port would rewrite all 22
# images on every run. 27018 is the project's ad-hoc convention (mongod's
# alternate port), see CLAUDE.md "Tooling".
DEFAULT_SERVER_PORT = 27018

# The line each program prints when it is ready: `secantusd-mdb` where it
# listens, `secantus-mdb-admin` the address that opens it. The token in
# the second is made anew at each start; it is never printed by this script
# and is scrubbed from every page before the shutter.
_LISTENING = re.compile(r"listening on (\S+):(\d+)")
_ADMIN = re.compile(r"admin console on (http://[^/\s]+)/\?t=(\S+)")

# The seeded storage directory is a temp path; show users the path they
# would actually see in a deployment instead.
DISPLAY_STORAGE_PATH = "/var/lib/secantus"
#: What the script's own clients give as their operating system's version.
DISPLAY_OS_VERSION = "0"


# --------------------------------------------------------------------------
# Demo data
# --------------------------------------------------------------------------

# Fictional. Deliberately not derived from any real dataset, and every
# address is on example.com so a committed screenshot can never leak a
# working mailbox.
_CUSTOMERS: tuple[dict[str, Any], ...] = (
    {"_id": 1, "name": "Ada Byron", "email": "ada@example.com", "tier": "gold", "city": "London"},
    {
        "_id": 2,
        "name": "Alan Turing",
        "email": "alan@example.com",
        "tier": "gold",
        "city": "London",
    },
    {
        "_id": 3,
        "name": "Grace Hopper",
        "email": "grace@example.com",
        "tier": "silver",
        "city": "New York",
    },
    {
        "_id": 4,
        "name": "Edsger Dijkstra",
        "email": "edsger@example.com",
        "tier": "silver",
        "city": "Austin",
    },
    {
        "_id": 5,
        "name": "Barbara Liskov",
        "email": "barbara@example.com",
        "tier": "bronze",
        "city": "Boston",
    },
    {
        "_id": 6,
        "name": "Ken Thompson",
        "email": "ken@example.com",
        "tier": "bronze",
        "city": "Berkeley",
    },
)

_PRODUCTS: tuple[dict[str, Any], ...] = (
    {"_id": "SKU-1001", "name": "Mechanical keyboard", "price": 129.0, "tags": ["input", "desk"]},
    {"_id": "SKU-1002", "name": "27-inch monitor", "price": 349.0, "tags": ["display", "desk"]},
    {"_id": "SKU-1003", "name": "USB-C dock", "price": 189.5, "tags": ["hub", "desk"]},
    {"_id": "SKU-1004", "name": "Noise-cancelling headset", "price": 219.0, "tags": ["audio"]},
    {"_id": "SKU-1005", "name": "Standing desk mat", "price": 59.0, "tags": ["desk", "comfort"]},
)

# Lat/lng pairs for well-known public places — no home addresses.
_STORES: tuple[dict[str, Any], ...] = (
    {"_id": "LON", "name": "London flagship", "lng": -0.1276, "lat": 51.5072, "staff": 24},
    {"_id": "NYC", "name": "New York downtown", "lng": -74.0060, "lat": 40.7128, "staff": 31},
    {"_id": "SFO", "name": "San Francisco market", "lng": -122.4194, "lat": 37.7749, "staff": 18},
    {"_id": "BER", "name": "Berlin Mitte", "lng": 13.4050, "lat": 52.5200, "staff": 12},
    {"_id": "TOK", "name": "Tokyo Shibuya", "lng": 139.6917, "lat": 35.6895, "staff": 27},
    {"_id": "SYD", "name": "Sydney harbour", "lng": 151.2093, "lat": -33.8688, "staff": 15},
)

_STATUSES = ("placed", "picking", "shipped", "delivered", "returned")

# Fixed epoch so re-runs produce the same document contents. Not "now" —
# a moving base date would rewrite every order on every regeneration.
_EPOCH = dt.datetime(2026, 1, 6, 9, 0, 0, tzinfo=dt.timezone.utc)


def _orders(count: int = 240) -> Iterator[dict[str, Any]]:
    """Deterministic order documents — no RNG, so reruns are byte-stable."""
    for i in range(count):
        customer = _CUSTOMERS[i % len(_CUSTOMERS)]
        product = _PRODUCTS[i % len(_PRODUCTS)]
        qty = (i % 4) + 1
        yield {
            "order_no": f"ORD-{2026_0000 + i}",
            "customer_id": customer["_id"],
            "customer_name": customer["name"],
            "status": _STATUSES[i % len(_STATUSES)],
            "placed_at": _EPOCH + dt.timedelta(hours=i * 3),
            "items": [
                {
                    "sku": product["_id"],
                    "name": product["name"],
                    "qty": qty,
                    "price": product["price"],
                }
            ],
            "total": round(product["price"] * qty, 2),
            "shipping": {
                "city": customer["city"],
                "country": "GB" if customer["city"] == "London" else "US",
            },
        }


def seed(uri: str) -> None:
    """Populate the throwaway server with the fictional shop dataset."""
    from pymongo import ASCENDING, DESCENDING, GEOSPHERE, MongoClient

    client: MongoClient[dict[str, Any]] = MongoClient(uri)
    try:
        shop = client["shop"]
        shop["customers"].insert_many(list(_CUSTOMERS))
        shop["products"].insert_many(list(_PRODUCTS))
        shop["orders"].insert_many(list(_orders()))
        shop["stores"].insert_many(
            [
                {
                    "_id": s["_id"],
                    "name": s["name"],
                    "staff": s["staff"],
                    "location": {"type": "Point", "coordinates": [s["lng"], s["lat"]]},
                }
                for s in _STORES
            ]
        )

        # A spread of index shapes so the Indexes page shows every badge
        # the template can render (compound, unique, sparse, partial, TTL,
        # 2dsphere) rather than a lonely `_id_`.
        shop["orders"].create_index(
            [("status", ASCENDING), ("placed_at", DESCENDING)], name="status_placed"
        )
        shop["orders"].create_index([("order_no", ASCENDING)], name="order_no_unique", unique=True)
        shop["orders"].create_index([("customer_id", ASCENDING)], name="customer_id")
        shop["orders"].create_index(
            [("total", DESCENDING)],
            name="high_value",
            partialFilterExpression={"total": {"$gte": 200}},
        )
        shop["customers"].create_index([("email", ASCENDING)], name="email_unique", unique=True)
        shop["customers"].create_index([("tier", ASCENDING)], name="tier")
        shop["products"].create_index([("tags", ASCENDING)], name="tags_multikey")
        shop["stores"].create_index([("location", GEOSPHERE)], name="location_2dsphere")

        # A second database so the Databases page isn't a single row.
        analytics = client["analytics"]
        analytics["page_views"].insert_many(
            [
                {
                    "path": p,
                    "views": v,
                    "day": _EPOCH + dt.timedelta(days=i),
                }
                for i, (p, v) in enumerate(
                    (("/", 5120), ("/docs", 2311), ("/pricing", 964), ("/blog", 1780))
                )
            ]
        )
        analytics["sessions"].insert_many(
            [{"session": f"s-{i:03d}", "duration_s": 30 + i * 7} for i in range(50)]
        )

        # Users + roles so those two pages have rows. Fictional service
        # accounts, never a person's name.
        admin_db = client["admin"]
        for username, roles in (
            ("app_reader", [{"role": "read", "db": "shop"}]),
            ("app_writer", [{"role": "readWrite", "db": "shop"}]),
            ("ops", [{"role": "clusterMonitor", "db": "admin"}]),
        ):
            admin_db.command("createUser", username, pwd="not-a-real-password", roles=roles)

        # Profiling on, then some traffic, so the Profiler page has rows.
        shop.command("profile", 2)
        for status in _STATUSES:
            shop["orders"].count_documents({"status": status})
        list(shop["orders"].find({"total": {"$gte": 200}}).sort("placed_at", DESCENDING).limit(20))
        list(
            shop["orders"].aggregate(
                [
                    {
                        "$group": {
                            "_id": "$status",
                            "orders": {"$sum": 1},
                            "revenue": {"$sum": "$total"},
                        }
                    },
                    {"$sort": {"revenue": -1}},
                ]
            )
        )

        # A handful of post-index writes so the Oplog page shows `i`/`u`/`d`
        # entries rather than a wall of inserts.
        shop["orders"].update_many({"status": "placed"}, {"$set": {"flagged": False}})
        shop["orders"].update_one({"order_no": "ORD-20260000"}, {"$set": {"status": "shipped"}})
        shop["products"].delete_one({"_id": "SKU-1005"})
        shop["products"].insert_one(
            {
                "_id": "SKU-1005",
                "name": "Standing desk mat",
                "price": 59.0,
                "tags": ["desk", "comfort"],
            }
        )

        # Profiling off again now that ``system.profile`` has rows. Left on,
        # every later operation writes a profile document, and those inserts
        # drown the oplog and change-stream pages in traffic the reader
        # didn't cause and can't interpret.
        shop.command("profile", 0)
    finally:
        client.close()


# --------------------------------------------------------------------------
# Server lifecycle
# --------------------------------------------------------------------------


def _port_is_free(host: str, port: int) -> bool:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        try:
            sock.bind((host, port))
        except OSError:
            return False
    return True


def find_binary(named: Path | None) -> Path:
    """The ``secantusd-mdb`` to photograph: the one named, else
    ``SECANTUSDB_BIN``, else the newest build under ``crates/secantusdb``."""
    suffix = ".exe" if sys.platform == "win32" else ""
    if named is None and os.environ.get("SECANTUSDB_BIN"):
        named = Path(os.environ["SECANTUSDB_BIN"])
    if named is not None:
        if not named.is_file():
            raise SystemExit(f"{named} is not a file: no secantusd-mdb there")
        return named
    target = REPO_ROOT / "crates" / "secantusdb" / "target"
    built = [
        path
        for path in (target / kind / f"secantusd-mdb{suffix}" for kind in ("release", "debug"))
        if path.is_file()
    ]
    if not built:
        raise SystemExit(
            "no secantusd-mdb is built. Build one (./inv rust-binary-build), or name one "
            "with --binary or SECANTUSDB_BIN."
        )
    return max(built, key=lambda path: path.stat().st_mtime)


def find_console(named: Path | None) -> Path:
    """The ``secantus-mdb-admin`` to photograph: the one named, else
    ``SECANTUS_ADMIN_BIN``, else the newest build under ``crates/target``."""
    suffix = ".exe" if sys.platform == "win32" else ""
    if named is None and os.environ.get("SECANTUS_ADMIN_BIN"):
        named = Path(os.environ["SECANTUS_ADMIN_BIN"])
    if named is not None:
        if not named.is_file():
            raise SystemExit(f"{named} is not a file: no secantus-mdb-admin there")
        return named
    target = REPO_ROOT / "crates" / "target"
    built = [
        path
        for path in (target / kind / f"secantus-mdb-admin{suffix}" for kind in ("release", "debug"))
        if path.is_file()
    ]
    if not built:
        raise SystemExit(
            "no secantus-mdb-admin is built. Build one (./inv rust-admin-build), or name "
            "one with --console or SECANTUS_ADMIN_BIN."
        )
    return max(built, key=lambda path: path.stat().st_mtime)


def _stop(proc: subprocess.Popen[str] | None) -> None:
    """A clean shutdown, as an operator's: SIGTERM, or Ctrl+Break on Windows,
    which both programs take as one."""
    if proc is None or proc.poll() is not None:
        return
    if sys.platform == "win32":
        proc.send_signal(signal.CTRL_BREAK_EVENT)
    else:
        proc.terminate()
    try:
        proc.wait(timeout=30)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait(timeout=10)


class AdminHarness:
    """A throwaway ``secantusd-mdb`` and a console for it, torn down on exit."""

    def __init__(self, *, server_port: int, keep_data: bool, binary: Path, console: Path) -> None:
        self._server_port = server_port
        self._keep_data = keep_data
        self._binary = binary
        self._console_binary = console
        self._console: subprocess.Popen[str] | None = None
        self._console_log: Any = None
        self._console_reader: threading.Thread | None = None
        self._console_ready = threading.Event()
        self._data_dir = Path(tempfile.mkdtemp(prefix="secantus-shots-"))
        self._proc: subprocess.Popen[str] | None = None
        self._reader: threading.Thread | None = None
        self._log: Any = None
        self._ready = threading.Event()
        self._output: deque[str] = deque(maxlen=200)
        self.server_uri = ""
        self.base_url = ""
        self.token = ""

    @property
    def data_dir(self) -> Path:
        return self._data_dir

    def start(self) -> None:
        if not _port_is_free("127.0.0.1", self._server_port):
            raise SystemExit(
                f"127.0.0.1:{self._server_port} is already in use. Stop whatever is "
                f"listening there, or pass --server-port to pick another. The port is "
                f"fixed on purpose so the header badge is identical across reruns."
            )
        # The log goes to a file beside the store: a pipe nobody reads fills.
        self._log = (self._data_dir / "server.log").open("w", encoding="utf-8")
        self._proc = subprocess.Popen(
            [
                str(self._binary),
                "--port",
                str(self._server_port),
                "--storage-path",
                str(self._data_dir / "storage"),
                # A slow heartbeat keeps the oplog / change-stream pages alive
                # without a wall of noop rows in the shot.
                "--noop-heartbeat-seconds",
                "10",
            ],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=self._log,
            text=True,
            errors="replace",
            # Its own process group on Windows, so stop() can send it the
            # Ctrl+Break that asks it to shut down.
            creationflags=subprocess.CREATE_NEW_PROCESS_GROUP if sys.platform == "win32" else 0,
        )
        self._reader = threading.Thread(target=self._drain, daemon=True, name="shots-server-out")
        self._reader.start()
        if not self._ready.wait(60.0) or not self.server_uri:
            said = "".join(self._output)
            self.stop()
            raise SystemExit(f"{self._binary} did not start:\n{said}")
        self._start_console()
        seed(self.server_uri)

    def _start_console(self) -> None:
        """The console, a second program: pointed at the server, on a free
        loopback port, its query history in the throwaway directory."""
        self._console_log = (self._data_dir / "console.log").open("w", encoding="utf-8")
        self._console = subprocess.Popen(
            [
                str(self._console_binary),
                self.server_uri,
                "--port",
                "0",
                "--state-dir",
                str(self._data_dir / "console"),
            ],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=self._console_log,
            text=True,
            errors="replace",
            creationflags=subprocess.CREATE_NEW_PROCESS_GROUP if sys.platform == "win32" else 0,
        )
        self._console_reader = threading.Thread(
            target=self._drain_console, daemon=True, name="shots-console-out"
        )
        self._console_reader.start()
        if not self._console_ready.wait(60.0) or not self.base_url:
            said = "".join(self._output).replace(self.token or "\0", "<token>")
            self.stop()
            raise SystemExit(f"{self._console_binary} did not start:\n{said}")

    def _drain(self) -> None:
        assert self._proc is not None and self._proc.stdout is not None
        for line in self._proc.stdout:
            self._output.append(line)
            listening = _LISTENING.search(line)
            if listening and not self.server_uri:
                self.server_uri = f"mongodb://{listening.group(1)}:{listening.group(2)}/"
                self._ready.set()
        self._ready.set()

    def _drain_console(self) -> None:
        assert self._console is not None and self._console.stdout is not None
        for line in self._console.stdout:
            self._output.append(line)
            admin = _ADMIN.search(line)
            if admin:
                self.base_url, self.token = admin.group(1), admin.group(2)
                self._console_ready.set()
        self._console_ready.set()

    def stop(self) -> None:
        # The console first: it is the server's client.
        console, self._console = self._console, None
        _stop(console)
        if self._console_reader is not None:
            self._console_reader.join(timeout=5)
            self._console_reader = None
        if self._console_log is not None:
            self._console_log.close()
            self._console_log = None
        proc, self._proc = self._proc, None
        _stop(proc)
        if self._reader is not None:
            self._reader.join(timeout=5)
            self._reader = None
        if self._log is not None:
            self._log.close()
            self._log = None
        if proc is not None and proc.returncode != 0:
            print(
                f"secantusd-mdb exited with status {proc.returncode}; its log is "
                f"{self._data_dir / 'server.log'}",
                file=sys.stderr,
            )
            self._keep_data = True
        if self._keep_data:
            print(f"data kept at {self._data_dir}")
        else:
            shutil.rmtree(self._data_dir, ignore_errors=True)


# --------------------------------------------------------------------------
# Page interactions
# --------------------------------------------------------------------------


def _settle(page: Any, ms: int = 400) -> None:
    """Let htmx swaps / Alpine renders / Chart.js animations finish."""
    page.wait_for_timeout(ms)


@contextlib.contextmanager
def _background_load(uri: str) -> Iterator[None]:
    """Drive continuous CRUD at the server for the duration of the block.

    The dashboard's tiles and charts are rate meters fed by a 1 Hz
    ``serverStatus`` sampler — against an idle server every number is a
    zero and every chart is a flat line, which documents nothing. This
    keeps real traffic flowing so the shot shows the page doing its job.
    """
    from pymongo import MongoClient

    stop = threading.Event()

    def _work() -> None:
        client: MongoClient[dict[str, Any]] = MongoClient(uri)
        try:
            coll = client["analytics"]["sessions"]
            i = 0
            while not stop.is_set():
                i += 1
                coll.insert_one({"session": f"live-{i:05d}", "duration_s": i % 300})
                # A real find, not just count_documents: counts land on the
                # `command` opcounter, so without this the dashboard's
                # Queries sparkline sits flat at zero.
                list(coll.find({"duration_s": {"$gte": 100}}).limit(5))
                coll.update_one({"session": f"live-{i:05d}"}, {"$set": {"seen": True}})
                if i % 3 == 0:
                    coll.delete_one({"session": f"live-{i - 2:05d}"})
                stop.wait(0.02)
        finally:
            client.close()

    workers = [threading.Thread(target=_work, daemon=True, name=f"shot-load-{n}") for n in range(3)]
    for worker in workers:
        worker.start()
    try:
        yield
    finally:
        stop.set()
        for worker in workers:
            worker.join(timeout=5.0)


def _dashboard(page: Any, harness: AdminHarness) -> None:
    """Wait for the metrics feed, then let the charts fill under load."""
    page.wait_for_function(
        "() => document.querySelector('.connection-status')?.textContent.trim() === 'live'",
        timeout=15_000,
    )
    with _background_load(harness.server_uri):
        # ~1 sample/second; a dozen gives the charts a readable shape.
        _settle(page, 13_000)


def _run_query(page: Any) -> None:
    find = page.locator("#query-find")
    find.locator("[name=db]").fill("shop")
    find.locator("[name=coll]").fill("orders")
    find.locator("[name=filter]").fill('{"status": "shipped"}')
    find.locator("[name=sort]").fill('{"placed_at": -1}')
    # Run is a form post: the page that answers is a new document.
    with page.expect_navigation():
        find.get_by_role("button", name="Run").click()
    _settle(page, 600)


def _fill_insert(page: Any) -> None:
    page.fill('input[name="db"]', "shop")
    page.fill('input[name="coll"]', "customers")
    page.fill(
        'textarea[name="docs"]',
        '{"_id": 7, "name": "Radia Perlman", "email": "radia@example.com",\n'
        ' "tier": "gold", "city": "Boston"}',
    )
    _settle(page)


def _watch_changestream(page: Any, harness: AdminHarness) -> None:
    """The page's address names what to watch, so it is tailing already:
    write from a driver so events land."""
    from pymongo import MongoClient

    page.wait_for_function(
        "() => document.querySelector('#changestream-status')?.textContent === 'tailing'",
        timeout=15_000,
    )
    client: MongoClient[dict[str, Any]] = MongoClient(harness.server_uri)
    try:
        coll = client["shop"]["orders"]
        coll.insert_one({"order_no": "ORD-20269001", "status": "placed", "total": 129.0})
        coll.update_one({"order_no": "ORD-20269001"}, {"$set": {"status": "picking"}})
        coll.update_one({"order_no": "ORD-20269001"}, {"$set": {"status": "shipped"}})
        coll.delete_one({"order_no": "ORD-20269001"})
    finally:
        client.close()
    page.wait_for_function(
        "() => document.querySelectorAll('.cs-event').length >= 4", timeout=15_000
    )
    _settle(page, 400)


def _busy_connections(page: Any, harness: AdminHarness) -> None:
    """Reload the connections table while several clients are actually busy."""
    with _background_load(harness.server_uri):
        _settle(page, 1200)
        page.reload()
        _settle(page, 1200)


def _open_cursor(page: Any, harness: AdminHarness) -> None:
    """Leave a batched cursor open so the Cursors page has a row."""
    from pymongo import MongoClient

    client: MongoClient[dict[str, Any]] = MongoClient(harness.server_uri)
    cursors = [client["shop"]["orders"].find({}, batch_size=10) for _ in range(3)]
    for cursor in cursors:
        next(cursor, None)
    page.reload()
    _settle(page, 800)
    for cursor in cursors:
        cursor.close()
    client.close()


def _fill_backup(page: Any, harness: AdminHarness) -> None:
    """Type the paths an operator would, so the page is not three empty forms.
    Nothing is submitted: the page's commands write on the server's machine."""
    page.locator("#backup-archive input[name=output_path]").fill(
        f"{DISPLAY_STORAGE_PATH}-backups/nightly-2026-01-07.tar.gz"
    )
    _settle(page, 200)


@dataclass(frozen=True)
class Shot:
    """One documented screenshot."""

    slug: str
    path: str
    caption: str
    # Runs after navigation, before the shutter. Takes (page, harness).
    prepare: Callable[[Any, AdminHarness], None] | None = None
    full_page: bool = False
    # Extra settle time for pages that poll (metrics, logs).
    settle_ms: int = 500
    # Where this shot is reused outside docs/admin.md: "readme" for the
    # README's hero, "website" for the secantusdb.com landing page. Neither
    # surface is written by this script — the README links the file in git,
    # and the Pelican build copies its four out of docs/screenshots/ (see
    # website/tasks.py SITE_SCREENSHOTS). These tags are what
    # tests/test_docs_screenshots.py checks both of those against.
    tags: tuple[str, ...] = field(default=())
    # Set when a failed HTTP response is the subject of the shot, so the
    # browser's "Failed to load resource" console line isn't reported as a
    # bug. Only silences resource errors — a thrown exception still fails.
    allow_http_errors: bool = False


# An address the console answers with its error page.
ERROR_PATH = "/db/shop/orders/docs/not-a-document"

SHOTS: tuple[Shot, ...] = (
    Shot(
        "dashboard",
        "/",
        "The dashboard: live server metrics, operation counters and per-second charts.",
        prepare=_dashboard,
        tags=("readme", "website"),
    ),
    Shot(
        "server",
        "/server",
        "The Server page: what the server is and how it was started.",
    ),
    Shot(
        "databases",
        "/db",
        "The Databases page: every database with its collection and size totals.",
    ),
    Shot(
        "collections",
        "/db/shop",
        "A database's collections, with document counts and storage sizes.",
    ),
    Shot(
        "collection",
        "/db/shop/orders",
        "The collection browser: paginated documents with a JSON viewer.",
        tags=("readme",),
    ),
    Shot(
        "indexes",
        "/db/shop/orders/indexes",
        "The Indexes page: every index with its key and its kind.",
    ),
    Shot(
        "explain",
        "/db/shop/orders/explain?filter=%7B%22status%22%3A%20%22shipped%22%7D"
        "&sort=%7B%22placed_at%22%3A%20-1%7D",
        "Explain: the winning plan for a filter and a sort, stage by stage.",
        tags=("website",),
    ),
    Shot(
        "schema",
        "/db/shop/orders/schema",
        "The Schema page: field paths with their BSON types across a sample of documents.",
    ),
    Shot(
        "geo",
        "/db/shop/stores/geo",
        "The Geo page: the geometries of a 2dsphere-indexed collection.",
    ),
    Shot(
        "query",
        "/query",
        "The Query page running a find, with results and the query history.",
        prepare=lambda page, _h: _run_query(page),
        tags=("readme", "website"),
    ),
    Shot(
        "insert",
        "/insert",
        "The Insert page: one document or an array, written to any collection.",
        prepare=lambda page, _h: _fill_insert(page),
    ),
    Shot("users", "/users", "The Users page: the users of a database with their roles."),
    Shot("roles", "/roles", "The Roles page: every role and what it allows."),
    Shot(
        # Scoped to one collection, and named in the address: the page
        # watches at once what its address names.
        "changestream",
        "/changestream?scope=coll&db=shop&coll=orders",
        "The change stream page: live insert, update and delete events with resume tokens.",
        prepare=_watch_changestream,
        tags=("website",),
    ),
    Shot(
        "connections",
        "/connections",
        "The Connections page: current clients, with a kill control for each operation.",
        prepare=_busy_connections,
    ),
    Shot(
        "cursors",
        "/cursors",
        "The Cursors page: open cursors and what opened each.",
        prepare=_open_cursor,
    ),
    Shot(
        "oplog",
        "/oplog",
        "The Oplog page: recent entries with their operation, namespace and timestamp.",
    ),
    Shot(
        "profiler",
        "/profiler?db=shop",
        "The Profiler page: the profiling level and the operations it recorded.",
    ),
    Shot(
        "maintenance",
        "/maintenance",
        "The Maintenance page: checkpoint, prune, validate, compact and drop.",
    ),
    Shot("logs", "/logs", "The Logs page: the server's recent log lines.", settle_ms=1200),
    Shot(
        "backup",
        "/backup",
        "The Backup page: write an archive, extract one, take a base snapshot.",
        prepare=_fill_backup,
    ),
    Shot(
        # A document asked for by a token that names none: the console's
        # own error page, with status 404.
        "error",
        ERROR_PATH,
        "The error page: what went wrong, with the sidebar and a way back.",
        allow_http_errors=True,
    ),
)


# --------------------------------------------------------------------------
# Empty-state detection
# --------------------------------------------------------------------------

# A screenshot of a page saying "nothing here" documents nothing, and it is
# the failure mode this harness is most likely to drift into, because
# seeding that stops populating a page still produces a perfectly
# valid-looking PNG. The console's templates mark every such message with
# the class ``empty``.

# Pages whose empty state is not the subject: the error page has no table.
_EMPTY_STATE_OK: frozenset[str] = frozenset({"error"})


def _empty_state(page: Any) -> str | None:
    """The text of an empty-state message visible on the page, if any."""
    found = page.evaluate(
        """() => {
            for (const el of document.querySelectorAll('.empty')) {
                if (el.offsetParent !== null && el.textContent.trim()) {
                    return el.textContent.trim().replace(/\\s+/g, ' ');
                }
            }
            return null;
        }"""
    )
    return str(found) if found else None


# --------------------------------------------------------------------------
# Anonymisation
# --------------------------------------------------------------------------

_SCRUB_JS = """
([replacements, posixPrefixes]) => {
  // A prefix rule leaves the REST of a Windows path backslashed, so
  // `/var/lib/secantus\\\\backups` survives the replace. Re-slash only the
  // run of path characters immediately following a placeholder we just
  // wrote — never backslashes elsewhere on the page.
  const escapeRe = (s) => s.replace(/[.*+?^${}()|[\\]\\\\]/g, '\\\\$&');
  const tailRes = (posixPrefixes || []).map(
    (p) => new RegExp(escapeRe(p) + '[^\\\\s"\\'<>]*', 'g')
  );
  const apply = (value) => {
    let next = value;
    for (const [from, to] of replacements) {
      if (next.includes(from)) next = next.split(from).join(to);
    }
    for (const re of tailRes) {
      next = next.replace(re, (m) => m.replace(/\\\\/g, '/'));
    }
    return next;
  };
  const walker = document.createTreeWalker(document.body, NodeFilter.SHOW_TEXT);
  const nodes = [];
  while (walker.nextNode()) nodes.push(walker.currentNode);
  for (const node of nodes) {
    const next = apply(node.nodeValue);
    if (next !== node.nodeValue) node.nodeValue = next;
  }
  // Same for attributes that surface paths (title=, value=, placeholder=).
  for (const el of document.querySelectorAll('[title], [value], [placeholder]')) {
    for (const attr of ['title', 'value', 'placeholder']) {
      const cur = el.getAttribute(attr);
      if (!cur) continue;
      const next = apply(cur);
      if (next !== cur) el.setAttribute(attr, next);
    }
  }
  // Input elements hold their live value off-attribute.
  for (const el of document.querySelectorAll('input, textarea')) {
    if (!el.value) continue;
    const next = apply(el.value);
    if (next !== el.value) el.value = next;
  }
}
"""


def _scrub(page: Any, harness: AdminHarness) -> None:
    """Rewrite machine-specific strings out of the DOM before capture.

    Anything that names this developer's machine — the temp storage path,
    the home directory, the console's token — becomes a neutral placeholder,
    so a committed PNG carries nothing but the fictional dataset.
    """
    replacements = [
        [str(harness.data_dir / "storage"), DISPLAY_STORAGE_PATH],
        [str(harness.data_dir), DISPLAY_STORAGE_PATH],
        [str(Path.home()), "/home/user"],
        [harness.token, "<token>"],
        [socket.gethostname(), "localhost"],
    ]
    # Each rule above rewrites a PREFIX, so on Windows any path segments
    # *after* the prefix keep their backslashes and a placeholder renders
    # as ``/var/lib/secantus\backups`` or ``/home/user\.secantus``. Hand
    # the POSIX placeholders to the scrubber so it can normalise the tail
    # it just created — without touching backslashes anywhere else.
    posix_prefixes = [to for _, to in replacements if to.startswith("/")]
    page.evaluate(_SCRUB_JS, [replacements, posix_prefixes])


# --------------------------------------------------------------------------
# Capture
# --------------------------------------------------------------------------


def capture(
    harness: AdminHarness,
    shots: tuple[Shot, ...],
    *,
    out_dir: Path,
    width: int,
    height: int,
    scale: int,
    headed: bool,
) -> tuple[list[Path], list[str]]:
    """Capture every shot; return the files written and any JS errors seen.

    The browser errors are not incidental output: a page that throws
    during ``init()`` still screenshots fine while being completely dead, so
    the caller treats a script error as a failure. (The console's own
    browser tests are ``tests/test_rust_admin_console_browser.py``.)
    """
    from playwright.sync_api import sync_playwright

    out_dir.mkdir(parents=True, exist_ok=True)
    written: list[Path] = []
    js_errors: list[str] = []
    empty_pages: list[str] = []
    current = ""
    allow_http = False

    def _note_console(msg: Any) -> None:
        if msg.type != "error":
            return
        if allow_http and "Failed to load resource" in msg.text:
            return
        js_errors.append(f"{current or 'startup'}: console.{msg.type}: {msg.text}")

    with sync_playwright() as pw:
        browser = pw.chromium.launch(headless=not headed)
        try:
            context = browser.new_context(
                viewport={"width": width, "height": height},
                device_scale_factor=scale,
                # Pinned so date / number rendering in the UI doesn't shift
                # with whatever locale the capturing machine happens to use.
                locale="en-GB",
                timezone_id="UTC",
                color_scheme="dark",
            )
            page = context.new_page()
            page.on("pageerror", lambda exc: js_errors.append(f"{current or 'startup'}: {exc}"))
            page.on("console", _note_console)
            # One tokened navigation seeds the cookie; every later request
            # rides that instead of putting the token in each URL.
            page.goto(f"{harness.base_url}/?t={harness.token}", wait_until="load")
            _settle(page, 800)

            for shot in shots:
                current = shot.slug
                allow_http = shot.allow_http_errors
                target = f"{harness.base_url}{shot.path}"
                page.goto(target, wait_until="load")
                _settle(page, shot.settle_ms)
                if shot.prepare is not None:
                    shot.prepare(page, harness)
                empty = None if shot.slug in _EMPTY_STATE_OK else _empty_state(page)
                _scrub(page, harness)
                path = out_dir / f"admin-{shot.slug}.png"
                page.screenshot(path=str(path), full_page=shot.full_page)
                written.append(path)
                suffix = f"   ⚠ empty: {empty!r}" if empty else ""
                shown = path.relative_to(REPO_ROOT) if path.is_relative_to(REPO_ROOT) else path
                print(f"  {shown}{suffix}")
                if empty:
                    empty_pages.append(f"{shot.slug}: {empty!r}")
        finally:
            browser.close()
    return written, js_errors, empty_pages


def _parse_args(argv: list[str] | None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        prog="admin-screenshots",
        description="Capture the admin console screenshots used by the docs, README and website.",
    )
    parser.add_argument(
        "--out",
        type=Path,
        default=DEFAULT_OUT_DIR,
        help=f"Output directory (default: {DEFAULT_OUT_DIR.relative_to(REPO_ROOT)}).",
    )
    parser.add_argument(
        "--only",
        action="append",
        default=[],
        metavar="SLUG",
        help="Capture only this page (repeatable). Default: all of them.",
    )
    parser.add_argument(
        "--server-port",
        type=int,
        default=DEFAULT_SERVER_PORT,
        help=f"Port for the throwaway SecantusDB (default: {DEFAULT_SERVER_PORT}).",
    )
    parser.add_argument("--width", type=int, default=1440, help="Viewport width (default: 1440).")
    parser.add_argument("--height", type=int, default=900, help="Viewport height (default: 900).")
    parser.add_argument(
        "--scale",
        type=int,
        default=2,
        choices=(1, 2),
        help="Device scale factor; 2 gives retina-sharp PNGs (default: 2).",
    )
    parser.add_argument("--headed", action="store_true", help="Show the browser while capturing.")
    parser.add_argument(
        "--keep-data",
        action="store_true",
        help="Leave the seeded storage directory on disk for inspection.",
    )
    parser.add_argument("--list", action="store_true", help="List the page slugs and exit.")
    parser.add_argument(
        "--binary",
        type=Path,
        default=None,
        metavar="PATH",
        help=(
            "The secantusd-mdb the console is pointed at. Default: "
            "SECANTUSDB_BIN, else the newest of crates/secantusdb/target/{release,debug}."
        ),
    )
    parser.add_argument(
        "--console",
        type=Path,
        default=None,
        metavar="PATH",
        help=(
            "The secantus-mdb-admin photographed. Default: SECANTUS_ADMIN_BIN, else "
            "the newest of crates/target/{release,debug}."
        ),
    )
    return parser.parse_args(argv)


def _neutral_client_metadata() -> None:
    """The driver puts this machine into every connection's handshake, and
    the server's log, which the Logs page shows, keeps it: the operating
    system's build and the tool the script was run from. Neither belongs
    in a committed picture, so the script's clients say neither."""
    from pymongo import pool_options

    for name, _ in getattr(pool_options, "_AGENT_ENV_VARS", ()):
        os.environ.pop(name, None)
    generic = getattr(pool_options, "_GENERIC_AGENT_ENV_VAR", None)
    if generic:
        os.environ.pop(generic, None)
    described = getattr(pool_options, "_METADATA", {}).get("os")
    if isinstance(described, dict) and "version" in described:
        described["version"] = DISPLAY_OS_VERSION


def main(argv: list[str] | None = None) -> int:
    args = _parse_args(argv)
    _neutral_client_metadata()

    if args.list:
        for shot in SHOTS:
            print(f"{shot.slug:<14} {shot.path}")
        return 0

    shots = SHOTS
    if args.only:
        wanted = set(args.only)
        unknown = wanted - {s.slug for s in SHOTS}
        if unknown:
            print(f"unknown page(s): {', '.join(sorted(unknown))}", file=sys.stderr)
            print(f"known: {', '.join(s.slug for s in SHOTS)}", file=sys.stderr)
            return 2
        shots = tuple(s for s in SHOTS if s.slug in wanted)

    try:
        from playwright.sync_api import sync_playwright  # noqa: F401
    except ModuleNotFoundError:
        print(
            "playwright is not installed. Install the screenshots extra and the browser:\n"
            "  uv sync --extra screenshots\n"
            "  uv run playwright install chromium",
            file=sys.stderr,
        )
        return 2

    binary = find_binary(args.binary)
    console = find_console(args.console)
    harness = AdminHarness(
        server_port=args.server_port,
        keep_data=args.keep_data,
        binary=binary,
        console=console,
    )
    try:
        print(f"starting {binary} on 127.0.0.1:{args.server_port} and seeding demo data...")
        harness.start()
        # Never the token: this line is read in a terminal and in CI logs.
        print(f"admin console at {harness.base_url}; capturing {len(shots)} page(s):")
        written, js_errors, empty_pages = capture(
            harness,
            shots,
            out_dir=args.out,
            width=args.width,
            height=args.height,
            scale=args.scale,
            headed=args.headed,
        )
    except KeyboardInterrupt:
        print("\ninterrupted — shutting down", file=sys.stderr)
        return 130
    finally:
        harness.stop()

    total = sum(p.stat().st_size for p in written)
    print(f"wrote {len(written)} screenshot(s), {total / 1_000_000:.1f} MB total")

    if empty_pages:
        print(f"\n{len(empty_pages)} page(s) shot in an empty state:", file=sys.stderr)
        for entry in empty_pages:
            print(f"  {entry}", file=sys.stderr)
        print(
            "Seed data for those pages in seed() — an empty page documents nothing.",
            file=sys.stderr,
        )

    if js_errors:
        print(f"\n{len(js_errors)} JavaScript error(s) in the admin console:", file=sys.stderr)
        for err in js_errors:
            print(f"  {err}", file=sys.stderr)
        print(
            "\nThe PNGs were still written, but a page that throws during init "
            "renders dead controls — fix the errors before committing the shots.",
            file=sys.stderr,
        )
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
