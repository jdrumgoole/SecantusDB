#!/usr/bin/env python3
"""Makes data/icudt57l.dat and data/icudt57b.dat from the ICU 57.1 release archive.

    python3 trim_icu_data.py icu_57.1.orig.tar.gz [--out data] [--work DIR] [--jobs 2]

Builds ICU's own icupkg and genrb from the archive, then packs the items below out of the
archive's source/data/in/icudt57l.dat. The same archive gives the same bytes. Needs a C and
C++ compiler and make. A --work directory that has the tools already is not built again.
"""

import argparse
import hashlib
import os
import subprocess
import sys
import tarfile
import tempfile
from pathlib import Path

ARCHIVE_SHA256 = "ff8c67cb65949b1e7808f2359f2b80f722697048e90e7cfc382ec1fe229e9581"

# The locales mongod 8.2.11 accepts in a collation, without a variant. ("simple" is not ICU's.)
#
# The release's other collation bundles stay out: with them ICU calls names such as he_IL,
# sr_Cyrl or zh_Hant_TW valid, or resolves "sh" to sr_Latn. mongod does neither.
LOCALES = """
af am ar as az be bg bn bo bs bs_Cyrl ca chr cs cy da de de_AT dsb dz ee el en en_US en_US_POSIX
eo es et fa fa_AF fi fil fo fr fr_CA ga gl gu ha haw he hi hr hsb hu hy id ig is it ja ka kk kl
km kn ko kok ky lb lkt ln lo lt lv mk ml mn mr ms mt my nb ne nl nn om or pa pl ps pt ro ru se
si sk sl smn sq sr sr_Latn sv sw ta te th to tr ug uk ur vi wae yi yo zh zh_Hant zu
""".split()

# mongod accepts "af" and orders U+0149 right after "N", at the third level; the release's data
# has no Afrikaans bundle. This rule gives mongod's sort keys.
AF = """af{
    Version{"2.1.19.14"}
    collations{
        standard{
            Sequence{"&N<<<\u0149"}
            Version{"29"}
        }
    }
}
"""

# No keyTypeData.res: with it "de-u-co-phonebk" becomes "de@collation=phonebook", and mongod
# answers "Did you mean 'de'?".
ITEMS = ["coll/ucadata.icu", "coll/root.res"] + [f"coll/{x}.res" for x in LOCALES]


def run(*cmd, **kw):
    r = subprocess.run([str(c) for c in cmd], stdout=subprocess.PIPE, stderr=subprocess.STDOUT, **kw)
    if r.returncode:
        sys.exit(f"{cmd[0]} failed:\n" + r.stdout.decode(errors="replace")[-4000:])
    return r.stdout.decode(errors="replace")


def build_tools(archive, work, jobs):
    source = work / "icu" / "source"
    if (source / "bin" / "icupkg").exists() and (source / "bin" / "genrb").exists():
        return source
    with tarfile.open(archive) as t:
        t.extractall(work, filter="data")
    env = dict(os.environ, CFLAGS="-O1 -w", CXXFLAGS="-O1 -w -std=c++11")
    off = ["tests", "samples", "layout", "layoutex", "extras", "icuio", "shared"]
    run("./configure", "--enable-static", "--with-data-packaging=archive",
        *(f"--disable-{x}" for x in off), cwd=source, env=env)
    run("make", f"-j{jobs}", cwd=source, env=env)
    return source


def main():
    p = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    p.add_argument("archive", type=Path)
    p.add_argument("--out", type=Path, default=Path(__file__).resolve().parent / "data")
    p.add_argument("--work", type=Path)
    p.add_argument("--jobs", type=int, default=2)
    a = p.parse_args()
    digest = hashlib.sha256(a.archive.read_bytes()).hexdigest()
    if digest != ARCHIVE_SHA256:
        sys.exit(f"{a.archive}: sha256 {digest}, expected {ARCHIVE_SHA256}")
    with tempfile.TemporaryDirectory() as tmp:
        work = (a.work or Path(tmp)).resolve()
        work.mkdir(parents=True, exist_ok=True)
        source = build_tools(a.archive.resolve(), work, a.jobs)
        icupkg, genrb = source / "bin" / "icupkg", source / "bin" / "genrb"
        data = source / "data" / "in"

        items = Path(tmp) / "items"
        (items / "coll").mkdir(parents=True)
        (Path(tmp) / "af.txt").write_text(AF, encoding="utf-8-sig")
        run(genrb, "-q", "-s", tmp, "-d", items / "coll", "-i", data, "af.txt")
        listing = Path(tmp) / "items.txt"
        listing.write_text("".join(x + "\n" for x in ITEMS if x != "coll/af.res"))
        run(icupkg, "-x", listing, "-d", items, data / "icudt57l.dat")
        listing.write_text("".join(x + "\n" for x in ITEMS))

        # icupkg takes the prefix of the item names from the file name, so that name is fixed.
        a.out.mkdir(parents=True, exist_ok=True)
        little, big = a.out / "icudt57l.dat", a.out / "icudt57b.dat"
        little.unlink(missing_ok=True)
        run(icupkg, "-tl", "-a", listing, "-s", items, "new", little)
        run(icupkg, "-tb", little, big)
        if sorted(run(icupkg, "-l", big).split()) != sorted(ITEMS):
            sys.exit(f"{big} does not hold the items asked for")
    for f in (little, big):
        print(hashlib.sha256(f.read_bytes()).hexdigest(), f.stat().st_size, f)


if __name__ == "__main__":
    main()
