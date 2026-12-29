"""Write to a server and print one line for each acknowledged write.

    writer.py URI PROCESSES THREADS

The lines go to stdout, which the driver reads over ssh: a line that arrived
there was acknowledged before the reset. Every write asks for ``w: 1, j:
false``, so the only thing that makes it durable is the server's own
``--sync-on-commit``.

    i W S   doc "W-S" inserted into ``ins``     u W S   counter W set to S
    t W S   "W-S" inserted into ``t1`` and ``t2`` in one transaction
    d W S   doc "W-S" deleted from ``ins`` (only ever S % 16 == 8)
"""

import multiprocessing as mp
import os
import sys
import threading

from pymongo import MongoClient, WriteConcern
from pymongo.errors import AutoReconnect

W1 = WriteConcern(w=1, j=False)


def say(line: str) -> None:
    os.write(1, (line + "\n").encode())  # one write below PIPE_BUF: never torn


def writer(client: MongoClient, w: int) -> None:
    db = client.get_database("hr", write_concern=W1)
    pad = "x" * 200
    s = 0
    try:
        with client.start_session() as session:
            while True:
                s += 1
                db.ins.insert_one({"_id": f"{w}-{s}", "w": w, "s": s, "pad": pad})
                say(f"i {w} {s}")
                if s % 4 == 0:
                    db.counters.update_one({"_id": w}, {"$set": {"s": s}}, upsert=True)
                    say(f"u {w} {s}")
                if s % 8 == 0:
                    with session.start_transaction(write_concern=W1):
                        db.t1.insert_one({"_id": f"{w}-{s}"}, session=session)
                        db.t2.insert_one({"_id": f"{w}-{s}"}, session=session)
                    say(f"t {w} {s}")
                if s % 16 == 0:
                    db.ins.delete_one({"_id": f"{w}-{s - 8}"})
                    say(f"d {w} {s - 8}")
    except AutoReconnect:
        os._exit(0)  # the server is gone
    except Exception as e:  # noqa: BLE001 - every other failure is a finding
        say(f"E {w} {s} {type(e).__name__}: {str(e)[:200]!r}")
        os._exit(1)


def process(uri: str, first: int, threads: int) -> None:
    client: MongoClient = MongoClient(uri, retryWrites=False, serverSelectionTimeoutMS=20000)
    ts = [threading.Thread(target=writer, args=(client, first + i)) for i in range(threads)]
    for t in ts:
        t.start()
    for t in ts:
        t.join()


def main() -> None:
    uri, processes, threads = sys.argv[1], int(sys.argv[2]), int(sys.argv[3])
    setup = MongoClient(uri).hr
    for name in ("ins", "counters", "t1", "t2"):
        setup.create_collection(name)
    setup.ins.create_index([("w", 1), ("s", 1)])
    ps = [mp.Process(target=process, args=(uri, i * threads, threads)) for i in range(processes)]
    for p in ps:
        p.start()
    for p in ps:
        p.join()


if __name__ == "__main__":
    main()
