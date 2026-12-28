"""Run `secantusd-cloud` in front of real, released database servers.

Run by hand, not by `cargo test`. The base directory must not be a long
path: Unix sockets lie below it, and a socket's path has 107 bytes at most.

    SECANTUS_CLOUD_BIN=.../secantusd-cloud SECANTUS_STANDIN_WORKER=.../standin-worker \
    SECANTUS_MDB_BIN=.../secantusd-mdb SECANTUS_PG_BIN=.../secantusd-pg \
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
    def __init__(self, home: Path, *flags: str, env: dict | None = None, engines=None):
        self.home = home
        self.flags = flags
        self.env = env or {}
        self.log = home / "gateway.log"
        (home / "token").write_text(TOKEN + "\n")
        for engine, variable in (("mongodb", "SECANTUS_MDB_BIN"), ("postgresql", "SECANTUS_PG_BIN")):
            script = home / f"worker-{engine}"
            script.write_text(
                "#!/bin/sh\n"
                f"export STANDIN_ENGINE={engine} STANDIN_SERVER='{program(variable)}'\n"
                f"exec '{program('SECANTUS_STANDIN_WORKER')}'\n"
            )
            script.chmod(0o755)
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
            *("--mongodb-worker", str(self.home / "worker-mongodb")),
            *("--postgresql-worker", str(self.home / "worker-postgresql")),
            *("--pool-size", "1"),
            *self.flags,
        ]
        with self.log.open("ab") as log:
            self.process = subprocess.Popen(
                command, stdout=subprocess.PIPE, stderr=log, env={**os.environ, **self.env}
            )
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
        """The database server behind an awake database, by its store."""
        needle = str(self.home / "store" / database["id"]).encode()
        for proc in Path("/proc").iterdir():
            if proc.name.isdigit():
                try:
                    if needle in (proc / "cmdline").read_bytes().split(b"\0"):
                        return int(proc.name)
                except OSError:
                    continue
        raise AssertionError(f"{database['id']} has no process")


def wait_for(what, within: float = 20, why: str = "") -> None:
    deadline = time.monotonic() + within
    while not what():
        assert time.monotonic() < deadline, f"not within {within} s: {why}"
        time.sleep(0.02)


@pytest.fixture
def start(tmp_path_factory):
    """Start a gateway with these flags. It must stop cleanly at the end."""
    started = []

    def begin(*flags, **options) -> Gateway:
        # Not `tmp_path`, whose test's name makes a socket's path too long.
        home = tmp_path_factory.mktemp("g")
        gateway = Gateway(home, *flags, **options)
        started.append(gateway)
        return gateway

    yield begin
    failures = []
    for gateway in started:
        if gateway.process.poll() is None and gateway.stop() != 0:
            failures.append(gateway.log.read_text())
    assert not failures, failures


@pytest.fixture
def gateway(start) -> Gateway:
    """One that puts nothing to sleep unasked."""
    return start("--idle-seconds", "3600")
