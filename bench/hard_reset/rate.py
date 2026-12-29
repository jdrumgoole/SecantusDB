"""Durable inserts a second on this machine, and how many share a disk flush.

    rate.py SECANTUSD_MDB MONGOD SECONDS REPEAT

Every arm runs at 1, 8 and 64 clients, the arms taking turns. Prints one JSON
object. ``writes_per_flush`` reads the disk's own flush counter.
"""

import json
import multiprocessing as mp
import os
import shutil
import subprocess
import sys
import threading
import time
from pathlib import Path

from pymongo import MongoClient, WriteConcern

URI = "mongodb://127.0.0.1:27019/?directConnection=true"


def flushes() -> int:
    rows = (line.split() for line in Path("/proc/diskstats").read_text().splitlines())
    return sum(int(r[18]) for r in rows if r[2] == "vda")


def clients(n: int, first: int, j: bool, start: float, stop: float, out: object) -> None:
    c: MongoClient = MongoClient(URI)
    coll = c.get_database("r", write_concern=WriteConcern(w=1, j=j)).c
    coll.find_one()
    counts = [0] * n

    def run(i: int) -> None:
        time.sleep(max(0, start - time.time()))
        k = 0
        while time.time() < stop:
            coll.insert_one({"_id": f"{start}-{first + i}-{k}", "pad": "x" * 200})
            k += 1
        counts[i] = k

    ts = [threading.Thread(target=run, args=(i,)) for i in range(n)]
    for t in ts:
        t.start()
    for t in ts:
        t.join()
    out.put(sum(counts))


def trial(n: int, j: bool, seconds: float) -> dict:
    procs = min(n, 8)
    q: mp.Queue = mp.Queue()
    start = time.time() + 1.5
    ps = [
        mp.Process(target=clients, args=(n // procs, i * n, j, start, start + seconds, q))
        for i in range(procs)
    ]
    for p in ps:
        p.start()
    time.sleep(max(0, start - time.time()))
    before = flushes()
    time.sleep(seconds)
    used = flushes() - before
    done = sum(q.get(timeout=60) for _ in ps)
    for p in ps:
        p.join()
    return {"rate": round(done / seconds), "writes_per_flush": round(done / max(used, 1), 1)}


def fdatasync_rate(seconds: float = 3) -> int:
    fd = os.open("/root/probe", os.O_CREAT | os.O_WRONLY)
    os.write(fd, b"x" * 1048576)
    os.fsync(fd)
    n, end = 0, time.time() + seconds
    while time.time() < end:
        os.pwrite(fd, b"y" * 4096, (n % 256) * 4096)
        os.fdatasync(fd)
        n += 1
    os.close(fd)
    os.unlink("/root/probe")
    return round(n / seconds)


def main() -> None:
    mdb, mongod, seconds, repeat = sys.argv[1], sys.argv[2], float(sys.argv[3]), int(sys.argv[4])
    ours = [mdb, "--port", "27019", "--storage-path"]
    theirs = [mongod, "--replSet", "r", "--bind_ip", "127.0.0.1", "--port", "27019", "--dbpath"]
    arms = {
        "secantusd-mdb --sync-on-commit": (ours, ["--sync-on-commit"], False),
        "secantusd-mdb": (ours, [], False),
        "secantusd-mdb, j: true": (ours, [], True),
        "mongod, j: true": (theirs, [], True),
        "mongod, j: false": (theirs, [], False),
    }
    out: dict = {"fdatasync_per_second": fdatasync_rate(), "seconds": seconds, "arms": {}}
    for _ in range(repeat):
        for name, (cmd, extra, j) in arms.items():
            store = "/root/rate-store"
            shutil.rmtree(store, ignore_errors=True)
            os.mkdir(store)
            with open("/root/rate.log", "w") as log:
                server = subprocess.Popen([*cmd, store, *extra], stdout=log, stderr=log)
            c: MongoClient = MongoClient(URI, serverSelectionTimeoutMS=60000)
            if cmd is theirs:
                one = {"_id": "r", "members": [{"_id": 0, "host": "127.0.0.1:27019"}]}
                c.admin.command({"replSetInitiate": one})
            while not c.admin.command("hello")["isWritablePrimary"]:
                time.sleep(0.2)
            for n in (1, 8, 64):
                got = trial(n, j, seconds)
                out["arms"].setdefault(name, {}).setdefault(str(n), []).append(got)
            c.close()
            server.terminate()
            server.wait(60)
    print(json.dumps(out))


if __name__ == "__main__":
    main()
