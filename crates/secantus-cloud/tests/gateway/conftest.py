"""Run `secantusd-cloud` with its two workers.

Run by hand, not by `cargo test`. The base directory must not be a long
path: Unix sockets lie below it, and a socket's path has 107 bytes at most.

    SECANTUS_CLOUD_BIN=.../secantusd-cloud \
    SECANTUS_CLOUD_WORKER_MDB=.../secantus-cloud-worker-mdb \
    SECANTUS_CLOUD_WORKER_PG=.../secantus-cloud-worker-pg \
    python -m pytest -c crates/secantus-cloud/tests/gateway/pytest.ini
"""

import http.client
import json
import os
import signal
import subprocess
import time
from dataclasses import dataclass
from pathlib import Path

import psycopg
import pymongo
import pytest

TOKEN = "a-token"
KEEPER_TOKEN = "a token of thirty-two characters or more"


def program(variable: str) -> str:
    path = os.environ.get(variable)
    if not path or not Path(path).exists():
        pytest.fail(f"{variable} must name a program; see {__file__}")
    return path


@dataclass
class Answer:
    status: int
    body: dict


class Gateway:
    def __init__(self, home: Path, *flags: str):
        self.home = home
        self.flags = flags
        self.log = home / "gateway.log"
        (home / "token").write_text(TOKEN + "\n")
        self.start()

    def start(self) -> None:
        command = [
            program("SECANTUS_CLOUD_BIN"),
            *("--data-dir", str(self.home / "data")),
            *("--store", f"file://{self.home / 'store'}"),
            *("--api-token-file", str(self.home / "token")),
            *("--mongodb-listen", "127.0.0.1:0"),
            *("--postgresql-listen", "127.0.0.1:0"),
            *("--api-listen", "127.0.0.1:0"),
            *("--mongodb-worker", program("SECANTUS_CLOUD_WORKER_MDB")),
            *("--postgresql-worker", program("SECANTUS_CLOUD_WORKER_PG")),
            *("--pool-size", "1"),
            *self.flags,
        ]
        with self.log.open("ab") as log:
            self.process = subprocess.Popen(command, stdout=subprocess.PIPE, stderr=log)
        line = self.process.stdout.readline()
        assert line, self.log.read_text()
        addresses = json.loads(line)
        self.ports = {k: int(v.rsplit(":", 1)[1]) for k, v in addresses.items()}

    def stop(self, how=signal.SIGTERM) -> int:
        self.process.send_signal(how)
        status = self.process.wait(60)
        self.process.stdout.close()
        return status

    def ask(self, method: str, path: str, body=None, token=TOKEN) -> Answer:
        connection = http.client.HTTPConnection("127.0.0.1", self.ports["api"], timeout=60)
        headers = {"Authorization": f"Bearer {token}"} if token else {}
        connection.request(method, path, None if body is None else json.dumps(body), headers)
        response = connection.getresponse()
        answer = Answer(response.status, json.loads(response.read()))
        connection.close()
        return answer

    def create(self, engine: str, **more) -> dict:
        answer = self.ask("POST", "/v1/databases", {"engine": engine, **more})
        assert answer.status == 201, answer
        return answer.body

    def state(self, database: dict) -> str:
        return self.ask("GET", f"/v1/databases/{database['id']}").body["state"]

    def sleep(self, database: dict) -> Answer:
        return self.ask("POST", f"/v1/databases/{database['id']}/sleep")

    def wait_until(self, database: dict, state: str, within: float = 20) -> None:
        wait_for(lambda: self.state(database) == state, within, f"{state}\n{self.log.read_text()}")

    def stats(self) -> dict:
        return self.ask("GET", "/v1/stats").body

    def mongo(self, database: dict, **options) -> pymongo.MongoClient:
        options = {"serverSelectionTimeoutMS": 20000, **options}
        return pymongo.MongoClient(database["connection_string"], **options)

    def pg(self, database: dict, **options) -> psycopg.Connection:
        return psycopg.connect(database["connection_string"], **{"autocommit": True, **options})

    def worker_pid(self, database: dict) -> int:
        """The database server behind an awake database, by its cached files."""
        needle = f"/cache/{database['id']}/"
        for link in Path("/proc").glob("[0-9]*/fd/*"):
            try:
                if needle in os.readlink(link):
                    return int(link.parts[2])
            except OSError:
                continue
        raise AssertionError(f"{database['id']} has no process")


class Keeper:
    """A log keeper, which stays on the port it first got."""

    def __init__(self, home: Path, *flags: str):
        home.mkdir()
        self.home, self.flags, self.port = home, flags, 0
        (home / "token").write_text(KEEPER_TOKEN + "\n")
        self.start()

    def start(self) -> None:
        command = [
            *(program("SECANTUS_CLOUD_BIN"), "keeper"),
            *("--data-dir", str(self.home / "data")),
            *("--token-file", str(self.home / "token")),
            *("--listen", f"127.0.0.1:{self.port}"),
            *self.flags,
        ]
        with (self.home / "log").open("ab") as log:
            self.process = subprocess.Popen(command, stdout=subprocess.PIPE, stderr=log)
        line = self.process.stdout.readline()
        assert line, (self.home / "log").read_text()
        self.port = int(json.loads(line)["keeper"].rsplit(":", 1)[1])

    def stop(self, how=signal.SIGKILL) -> int:
        self.process.send_signal(how)
        status = self.process.wait(20)
        self.process.stdout.close()
        return status


class Keepers:
    """Three of them, and what a gateway is told to use them."""

    def __init__(self, home: Path, *flags: str):
        self.home = home
        self.all = [Keeper(home / f"k{i}", *flags) for i in range(3)]

    def flags(self, host="127.0.0.1", upload_after=2) -> list[str]:
        out = []
        for keeper in self.all:
            out += ["--log-keeper", f"{host}:{keeper.port}"]
        out += ["--log-keeper-token-file", str(self.home / "k0" / "token")]
        return [*out, "--log-upload-seconds", str(upload_after)]

    def stop(self) -> list[int]:
        return [k.stop(signal.SIGTERM) for k in self.all if k.process.poll() is None]


def with_port(database: dict, gateway: Gateway) -> str:
    """Its connection string, on the port this run of the gateway has."""
    before, _, after = database["connection_string"].rpartition(":")
    return f"{before}:{gateway.ports[database['engine']]}/{after.partition('/')[2]}"


def wait_for(what, within: float = 20, why: str = "") -> None:
    deadline = time.monotonic() + within
    while not what():
        assert time.monotonic() < deadline, f"not within {within} s: {why}"
        time.sleep(0.02)


@pytest.fixture
def start(tmp_path_factory):
    """Start a gateway with these flags. It must stop cleanly at the end."""
    started = []

    def begin(*flags) -> Gateway:
        # Not `tmp_path`, whose test's name makes a socket's path too long.
        home = tmp_path_factory.mktemp("g")
        gateway = Gateway(home, *flags)
        started.append(gateway)
        return gateway

    yield begin
    failures = []
    for gateway in started:
        if gateway.process.poll() is None and gateway.stop() != 0:
            failures.append(gateway.log.read_text())
    assert not failures, failures


@pytest.fixture
def keepers(tmp_path_factory):
    """Start three log keepers. They stop after every gateway of the test."""
    started = []

    def begin(*flags) -> Keepers:
        started.append(Keepers(tmp_path_factory.mktemp("k"), *flags))
        return started[-1]

    yield begin
    statuses = [k.stop() for k in started]
    assert not any(any(some) for some in statuses), statuses


@pytest.fixture
def gateway(start) -> Gateway:
    """One that puts nothing to sleep unasked."""
    return start("--idle-seconds", "3600")
