"""Does ``secantusd-mdb --sync-on-commit`` keep every acknowledged write
through a hard reset? Run it on one DigitalOcean droplet (RM-004).

    python bench/hard_reset/run.py --env-file .env --out DIR [--version 0.5.3-beta.201]
    python bench/hard_reset/run.py --env-file .env --out DIR --destroy

A killed process proves nothing here: the page cache outlives it. So the
machine is reset under load, two ways: ``sysrq b``, which restarts the kernel
without writing anything back, and DigitalOcean's ``power_cycle``. The writers
run on the droplet and print a line for each acknowledged write; the lines are
kept on this side of the connection, so they survive the reset. Afterwards
the server reopens the same store and ``checker.py`` looks for each one.

A third of the trials run WITHOUT ``--sync-on-commit``. Those should lose
writes: if they lose none, the resets are not discarding unsynced data and the
other trials show nothing.

Creates one droplet and one ssh key, deletes only those two, by the ids it
was given, however it ends. ``--destroy`` deletes what a killed run left.
"""

from __future__ import annotations

import argparse
import json
import signal
import subprocess
import sys
import time
import urllib.error
import urllib.request
from pathlib import Path

HERE = Path(__file__).parent
API = "https://api.digitalocean.com/v2/"
URI = "mongodb://127.0.0.1:27017/?directConnection=true"
RELEASES = "https://github.com/jdrumgoole/SecantusDB/releases/download"
MONGOD = "mongodb-linux-x86_64-ubuntu2404-8.2.11"
# (how, --sync-on-commit, seconds of writes before the reset). 75 s is past a
# checkpoint; 2 s is a store that was only just created.
TRIALS = [
    ("sysrq", True, 2),
    ("sysrq", False, 6),
    ("sysrq", True, 8),
    ("power_cycle", True, 6),
    ("sysrq", True, 75),
    ("power_cycle", False, 6),
    ("sysrq", True, 12),
    ("power_cycle", True, 20),
    ("sysrq", False, 9),
    ("sysrq", True, 5),
    ("power_cycle", True, 3),
    ("sysrq", True, 15),
]


def note(text: str) -> None:
    print(f"{time.strftime('%H:%M:%S')} {text}", flush=True)


class Cloud:
    def __init__(self, env_file: Path) -> None:
        for line in env_file.read_text().splitlines():
            key, _, value = line.strip().removeprefix("export ").partition("=")
            if key.strip() == "DIGITALOCEAN_TOKEN":
                self._token = value.strip().strip("\"'")
                return
        raise SystemExit("no DIGITALOCEAN_TOKEN in the env file")

    def __call__(self, method: str, path: str, body: dict | None = None) -> dict:
        request = urllib.request.Request(
            API + path,
            method=method,
            data=json.dumps(body).encode() if body is not None else None,
            headers={
                "Authorization": f"Bearer {self._token}",
                "Content-Type": "application/json",
                "User-Agent": "do-hard-reset",
            },
        )
        with urllib.request.urlopen(request, timeout=60) as reply:
            text = reply.read()
        return json.loads(text) if text else {}


class Droplet:
    def __init__(self, cloud: Cloud, out: Path) -> None:
        self.cloud, self.out, self.state = cloud, out, out / "droplet.json"
        self.ids = json.loads(self.state.read_text()) if self.state.exists() else {}
        self.key = out / "key"

    def _save(self) -> None:
        self.state.write_text(json.dumps(self.ids))

    def create(self, size: str, region: str) -> None:
        if self.ids:
            raise SystemExit(f"{self.state} names a droplet already: --destroy it first")
        quiet = ["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-C", "hard-reset", "-f"]
        subprocess.run([*quiet, str(self.key)], check=True)
        public = self.key.with_suffix(".pub").read_text().strip()
        name = f"secantus-hard-reset-{int(time.time())}"
        made = self.cloud("POST", "account/keys", {"name": name, "public_key": public})
        self.ids["key"] = made["ssh_key"]["id"]
        self._save()
        spec = {
            "name": name,
            "region": region,
            "size": size,
            "image": "ubuntu-24-04-x64",
            "ssh_keys": [self.ids["key"]],
        }
        self.ids["droplet"] = self.cloud("POST", "droplets", spec)["droplet"]["id"]
        self._save()
        note(f"created droplet {self.ids['droplet']} ({size}, {region})")
        while "ip" not in self.ids:
            time.sleep(4)
            d = self.cloud("GET", f"droplets/{self.ids['droplet']}")["droplet"]
            public_ips = [n["ip_address"] for n in d["networks"]["v4"] if n["type"] == "public"]
            if d["status"] == "active" and public_ips:
                self.ids["ip"] = public_ips[0]
        self._save()

    def destroy(self) -> None:
        for kind, path in (("droplet", "droplets"), ("key", "account/keys")):
            if kind not in self.ids:
                continue
            for _ in range(20):
                try:
                    self.cloud("DELETE", f"{path}/{self.ids[kind]}")
                except urllib.error.HTTPError as e:
                    if e.code == 404:  # gone: the only way out that counts
                        break
                    note(f"deleting the {kind}: HTTP {e.code}")
                except OSError as e:
                    note(f"deleting the {kind}: {type(e).__name__}")
                time.sleep(5)
            else:
                raise SystemExit(f"COULD NOT CONFIRM {kind} {self.ids[kind]} IS DELETED")
            note(f"{kind} {self.ids[kind]} is deleted")
        self.state.unlink(missing_ok=True)

    def ssh_command(self, script: str) -> list[str]:
        options = [
            f"UserKnownHostsFile={self.out / 'known_hosts'}",
            "StrictHostKeyChecking=accept-new",
            "IdentitiesOnly=yes",
            "BatchMode=yes",
            "ConnectTimeout=8",
            "ServerAliveInterval=2",
            "ServerAliveCountMax=3",
            "LogLevel=ERROR",
        ]
        flat = [part for o in options for part in ("-o", o)]
        return ["ssh", "-i", str(self.key), *flat, f"root@{self.ids['ip']}", script]

    def ssh(self, script: str, stdin: bytes | None = None, timeout: float = 600) -> str:
        done = subprocess.run(
            self.ssh_command(script), input=stdin, capture_output=True, timeout=timeout
        )
        if done.returncode:
            tail = (done.stdout + done.stderr).decode(errors="replace")[-1500:]
            raise RuntimeError(f"on the droplet, exit {done.returncode}: {tail}")
        return done.stdout.decode()

    def put(self, data: bytes, path: str) -> None:
        self.ssh(f"cat > {path}", data)

    def boot_id(self, wait: float = 240) -> str:
        end = time.time() + wait
        while True:
            try:
                return self.ssh("cat /proc/sys/kernel/random/boot_id", timeout=20).strip()
            except (RuntimeError, subprocess.TimeoutExpired):
                if time.time() > end:
                    raise
                time.sleep(2)

    def reset(self, how: str) -> None:
        if how == "power_cycle":
            body = {"type": "power_cycle"}
            self.cloud("POST", f"droplets/{self.ids['droplet']}/actions", body)
            return
        # The machine dies under this command, so it cannot answer.
        subprocess.run(
            self.ssh_command("echo b > /proc/sysrq-trigger"), capture_output=True, timeout=60
        )


def install(box: Droplet, version: str) -> None:
    name = f"secantusdb-{version}-x86_64-unknown-linux-gnu.tar.gz"
    box.ssh(
        f"""set -e; cloud-init status --wait >/dev/null || true
export DEBIAN_FRONTEND=noninteractive
apt-get -qq -o DPkg::Lock::Timeout=300 update >/dev/null
apt-get -qq -o DPkg::Lock::Timeout=300 install -y python3-venv libcurl4 >/dev/null
python3 -m venv /root/v; /root/v/bin/pip -q install 'pymongo>=4.10,<5'
mkdir -p /root/dl /root/bin; cd /root/dl
curl -fsSLO {RELEASES}/secantusdb-v{version}/{name}
curl -fsSLO {RELEASES}/secantusdb-v{version}/{name}.sha256
sha256sum -c {name}.sha256; tar xzf {name}
cp "$(find . -name secantusd-mdb -type f)" /root/bin/
curl -fsSLO https://fastdl.mongodb.org/linux/{MONGOD}.tgz
curl -fsSLO https://fastdl.mongodb.org/linux/{MONGOD}.tgz.sha256
sha256sum -c {MONGOD}.tgz.sha256; tar xzf {MONGOD}.tgz; cp {MONGOD}/bin/mongod /root/bin/
systemctl disable --now unattended-upgrades apt-daily.timer apt-daily-upgrade.timer \
  >/dev/null 2>&1 || true
sync"""
    )
    for script in ("writer.py", "checker.py", "rate.py"):
        box.put((HERE / script).read_bytes(), f"/root/{script}")
    box.ssh("sync")


def start_server(box: Droplet, sync: bool, log: str) -> None:
    flag = "--sync-on-commit" if sync else ""
    box.ssh(
        f"""cd /root; setsid nohup bin/secantusd-mdb --port 27017 --storage-path /root/store \
{flag} > {log} 2>&1 < /dev/null &
for i in $(seq 300); do grep -q listening /root/{log} 2>/dev/null && exit 0; sleep 0.2; done
tail -c 1200 /root/{log}; exit 1"""
    )


def trial(box: Droplet, number: int, how: str, sync: bool, seconds: float) -> dict:
    box.ssh("pkill -x secantusd-mdb; while pgrep -x secantusd-mdb; do sleep .2; done; true")
    box.ssh("rm -rf /root/store && mkdir /root/store && sync")
    start_server(box, sync, "before.log")
    before, acks = box.boot_id(), box.out / f"acks-{number}"
    with acks.open("wb") as sink:
        writer = subprocess.Popen(
            box.ssh_command(f"exec /root/v/bin/python /root/writer.py '{URI}' 8 8"),
            stdout=sink,
            stderr=subprocess.PIPE,
        )
        end = time.time() + 60
        while acks.stat().st_size == 0 and writer.poll() is None and time.time() < end:
            time.sleep(0.1)
        time.sleep(seconds)
        if writer.poll() is not None or acks.stat().st_size == 0:
            raise RuntimeError("the writers stopped before the reset")
        box.reset(how)
        writer.wait(120)
    while box.boot_id() == before:  # power_cycle takes a moment to act
        time.sleep(1)
    start_server(box, sync, "after.log")
    box.put(acks.read_bytes(), "/root/acks")
    result = json.loads(box.ssh(f"/root/v/bin/python /root/checker.py '{URI}' /root/acks"))
    log = box.ssh("cat /root/after.log")
    (box.out / f"after-{number}.log").write_text(log)
    bad = [x for x in log.splitlines() if "WT_PANIC" in x or '"s":"E"' in x or '"s":"F"' in x]
    return {"how": how, "sync": sync, "seconds": seconds, **result, "log_errors": bad[:5]}


LOSSES = ("lost_inserts", "lost_transactions", "lost_updates", "lost_deletes")
FAULTS = ("torn_transactions", "index_differs", "invalid", "writer_errors", "log_errors")


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--env-file", type=Path, required=True)
    ap.add_argument("--out", type=Path, required=True)
    ap.add_argument("--version", default="0.5.3-beta.201")
    ap.add_argument("--size", default="c-16")
    ap.add_argument("--region", default="lon1")
    ap.add_argument("--destroy", action="store_true")
    args = ap.parse_args()
    args.out.mkdir(parents=True, exist_ok=True)
    box = Droplet(Cloud(args.env_file), args.out)
    if args.destroy:
        box.destroy()
        return 0
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))
    signal.signal(signal.SIGHUP, lambda *_: sys.exit(129))
    out: dict = {"version": args.version, "size": args.size, "trials": []}
    results = args.out / "results.json"
    try:
        box.create(args.size, args.region)
        box.boot_id()
        install(box, args.version)
        out["machine"] = box.ssh(
            "lscpu | grep 'Model name' | cut -d: -f2 | xargs; uname -r; "
            "findmnt -no FSTYPE,OPTIONS /"
        ).splitlines()
        note("installed")
        for number, (how, sync, seconds) in enumerate(TRIALS, 1):
            got = trial(box, number, how, sync, seconds)
            out["trials"].append(got)
            results.write_text(json.dumps(out, indent=1))
            lost = {k: got[k] for k in LOSSES if got[k]}
            faults = {k: got[k] for k in FAULTS if got[k]}
            note(f"{number} {how} sync={sync} {seconds}s acked={got['acked']} {lost=} {faults=}")
        box.ssh("pkill -x secantusd-mdb; while pgrep -x secantusd-mdb; do sleep .2; done; true")
        rate = "/root/v/bin/python /root/rate.py /root/bin/secantusd-mdb /root/bin/mongod 4 3"
        out["rate"] = json.loads(box.ssh(rate, timeout=1200))
        results.write_text(json.dumps(out, indent=1))
        note(json.dumps(out["rate"]))
    finally:
        box.destroy()
    synced = [t for t in out["trials"] if t["sync"]]
    control = [t for t in out["trials"] if not t["sync"]]
    kept = not any(t[k] for t in synced for k in LOSSES)
    sound = not any(t[k] for t in out["trials"] for k in FAULTS)
    shown = all(any(t[k] for k in LOSSES) for t in control)
    note(f"synced trials kept every write: {kept}; every store sound: {sound}")
    note(f"every control lost some, so the resets do discard unsynced data: {shown}")
    return 0 if kept and sound and shown else 1


if __name__ == "__main__":
    raise SystemExit(main())
