"""Differential-probe `$text` and text indexes against a real mongod.

Four sweeps, each over both servers with the same random (seeded) input:

- `scores`: text indexes of random specs (weights, languages, wildcard,
  prefix and suffix fields) over random documents, and random searches of
  them: words, phrases, negations, every language, case and diacritic
  sensitivity. Compared: the refusal of a document or a spec, the listed
  index, `validate`'s key count, the parsed search `explain` prints, and the
  `(_id, score)` of every document found, to the last digit.
- `filters`: a `$text` at a random place in a random tree of `$and`, `$or`
  and `$nor`. Compared: `explain`'s parsed query and winning plan, or the
  refusal, and the documents found.
- `code-points`: what a search makes of each code point between two letters,
  which is how the tables of `secantus_core::fts` were measured. Slow.
- `stop-words`: every word of every language's list, searched for in one
  language a round.

    python tools/probes/text_search.py scores --seed 1 --rounds 20 \
        --mongod mongodb://127.0.0.1:27017 --server mongodb://127.0.0.1:27018

Exit status 1 when anything differs. The documents a plan with several scans
finds come in no order mongod promises, so results are compared sorted.
"""

from __future__ import annotations

import argparse
import random
import re
import sys
from pathlib import Path
from typing import Any

import pymongo
from bson import json_util
from pymongo.errors import OperationFailure

WORDS = [
    "the",
    "a",
    "fox",
    "foxes",
    "Fox",
    "FOX",
    "jumping",
    "jumps",
    "Jump",
    "don't",
    "can't",
    "été",
    "Été",
    "ete",
    "ETE",
    "élève",
    "élèves",
    "running",
    "runs",
    "I",
    "i",
    "İstanbul",
    "ISTANBUL",
    "ıspanak",
    "œuvre",
    "Straße",
    "STRASSE",
    "straße",
    "日本語",
    "über",
    "ÜBER",
    "uber",
    "naïve",
    "co-op",
    "a_b",
    "x1",
    "X1",
    "1.5",
    "e.g.",
    "\ufeffcat",
    "ca\ufefft",
    "café",
    "café",
    "Привет",
    "привет",
    "ёлка",
    "книги",
    "Ελλάδα",
    "ΕΛΛΆΔΑ",
    "σοφός",
    "quick",
    "brown",
    "quick-brown",
    '"quoted"',
    "hello,world",
    "hello.World",
    "y'",
    "'tis",
    "l'eau",
    "d'un",
    "q\x00z",
]
SEPARATORS = [" "] * 5 + list(",.\n\t-_\u00a0—\r'\0\u3000") + [" -", ' "', '" ', " - ", '"']
LANGUAGES = [
    "none",
    "danish",
    "dutch",
    "english",
    "finnish",
    "french",
    "german",
    "hungarian",
    "italian",
    "norwegian",
    "portuguese",
    "romanian",
    "russian",
    "spanish",
    "swedish",
    "turkish",
    "en",
    "fr",
]
FIELDS = [
    "a",
    "b",
    "c",
    "a.b",
    "a.b.c",
    "b.c",
    "0",
    "a.0",
    "a.language",
    "b.0.a",
    "aa",
    "language",
    "_id",
    "a._id",
    "c.aa",
    "$**",
]


class Random(random.Random):
    """The documents, specs and searches of one seed."""

    def words(self) -> str:
        return "".join(
            self.choice(WORDS) + self.choice(SEPARATORS) for _ in range(self.randint(0, 6))
        )

    def document(self, depth: int = 0) -> dict[str, Any]:
        names = ["a", "b", "c", "language", "aa", "0"] + (["$x", "d.e", "_id"] if depth else [])
        return {
            f: self.choice(LANGUAGES) if f == "language" else self.value(depth + 1)
            for f in self.sample(names, self.randint(1, 4))
        }

    def value(self, depth: int) -> Any:
        x = self.random()
        if x < 0.55 or depth > 4:
            return self.words()
        if x < 0.72:
            return self.document(depth)
        if x < 0.92:
            return [self.value(depth + 1) for _ in range(self.randint(0, 3))]
        return self.choice([1, None, True, 2.5])

    def index(self) -> dict[str, Any]:
        fields = self.sample(FIELDS, self.randint(1, 4))
        key: dict[str, Any] = {f: "text" for f in fields}
        if self.random() < 0.2:
            key = {"n": 1, **key}
        if self.random() < 0.2:
            key = {**key, "m": self.choice([1, -1])}
        spec: dict[str, Any] = {"key": key, "name": "t"}
        if self.random() < 0.8:
            spec["weights"] = {f: self.choice([1, 2, 3, 7, 10, 5.0, 99]) for f in fields}
        if self.random() < 0.5:
            spec["default_language"] = self.choice(LANGUAGES)
        if self.random() < 0.15:
            spec["language_override"] = self.choice(["a", "lang", "b"])
        return spec

    def search(self, docs: list[dict[str, Any]]) -> dict[str, Any]:
        strings: list[str] = []

        def gather(v: Any) -> None:
            if isinstance(v, str):
                strings.append(v)
            elif isinstance(v, dict):
                for x in v.values():
                    gather(x)
            elif isinstance(v, list):
                for x in v:
                    gather(x)

        gather(self.choice(docs))
        parts = []
        for _ in range(self.randint(1, 4)):
            x = self.random()
            word = self.choice(WORDS)
            if x < 0.65:
                parts.append(("-" if x > 0.5 else "") + word)
                continue
            source = self.choice(strings or [word])
            at = self.randint(0, len(source))
            piece = source[at : at + self.randint(0, 9)].replace('"', "").replace("\0", "")
            if self.random() < 0.4:
                piece = piece.swapcase()
            parts.append(("-" if x < 0.75 else "") + f'"{piece}"')
        text: dict[str, Any] = {"$search": " ".join(parts)}
        if self.random() < 0.7:
            text["$language"] = self.choice(LANGUAGES)
        if self.random() < 0.3:
            text["$caseSensitive"] = self.random() < 0.8
        if self.random() < 0.3:
            text["$diacriticSensitive"] = self.random() < 0.8
        return text


def refusal(e: OperationFailure) -> str:
    """An error as `code: message`, without a build's UUIDs and its time."""
    message = str((e.details or {}).get("errmsg"))
    message = re.sub(r"[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}", "UUID", message)
    return f"{e.code}: {re.sub(r'durationMillis: [0-9]+', 'durationMillis: N', message)}"


def show(v: Any) -> str:
    return json_util.dumps(v, ensure_ascii=False)


def plan(node: dict[str, Any]) -> list[Any]:
    """A plan's stages, what each tests and which index each reads."""
    kept = {k: node[k] for k in ("filter", "indexName", "indexPrefix", "indexBounds") if k in node}
    below = [node["inputStage"]] if "inputStage" in node else node.get("inputStages", [])
    return [node["stage"], kept, *map(plan, below)]


def searched(node: dict[str, Any]) -> Any:
    """The parsed search of the plan's TEXT_MATCH."""
    if "parsedTextQuery" in node:
        return node["parsedTextQuery"]
    below = [node["inputStage"]] if "inputStage" in node else node.get("inputStages", [])
    return next((found for n in below if (found := searched(n)) is not None), None)


def scores(db: Any, seed: int) -> list[tuple[str, str]]:
    r = Random(seed)
    out: list[tuple[str, str]] = []
    db.drop_collection("t")
    db.create_collection("t")
    spec = r.index()
    docs = [
        {"_id": i, "n": r.choice([1, 2]), "m": r.randint(0, 3), **r.document()} for i in range(40)
    ]
    late = r.random() < 0.5
    for doc in docs[: 20 if late else 0]:
        db.t.insert_one(doc)
    try:
        db.command({"createIndexes": "t", "indexes": [spec]})
    except OperationFailure as e:
        return [(f"index {show(spec)}", refusal(e))]
    out.append((f"index {show(spec)}", show(list(db.t.list_indexes()))))
    for doc in docs[20 if late else 0 :]:
        try:
            db.t.insert_one(doc)
        except pymongo.errors.WriteError as e:
            out.append((f"insert {show(doc)}", refusal(e)))
    out.append((f"validate {show(spec)}", show(db.command("validate", "t")["keysPerIndex"])))
    for _ in range(60):
        search = {"$text": r.search(docs), **({"n": 1} if "n" in spec["key"] else {})}
        score = {"_id": 1, "s": {"$meta": "textScore"}}
        name = f"find {show(search)} over {show(spec)}"
        try:
            found = sorted((d["_id"], d["s"]) for d in db.t.find(search, score))
            said = db.command(
                {"explain": {"find": "t", "filter": search}, "verbosity": "queryPlanner"}
            )
            out.append((name, show([found, searched(said["queryPlanner"]["winningPlan"])])))
        except OperationFailure as e:
            out.append((name, refusal(e)))
    return out


def filters(db: Any, seed: int) -> list[tuple[str, str]]:
    r = Random(seed)
    text = {"$text": {"$search": "coffee"}}
    leaves: list[dict[str, Any]] = [
        {"n": 1},
        {"n": {"$ne": 1}},
        {"m": 2},
        {"n": {"$gt": 0}},
        {"m": {"$in": [1, 2]}},
        {"b": {"$not": {"$eq": 2}}},
        {"n": {"$exists": True}},
        {"_id": 3},
        {"b": 1},
    ]

    def tree(depth: int, holds: bool) -> dict[str, Any]:
        if depth == 0 or r.random() < 0.25:
            return text if holds else r.choice(leaves)
        op = r.choice(["$and", "$or", "$and", "$or", "$nor"])
        n = r.randint(1, 3)
        at = r.randrange(n)
        return {op: [tree(depth - 1, holds and i == at) for i in range(n)]}

    db.drop_collection("t")
    db.t.insert_many(
        [
            {"_id": i, "a": "coffee" if i % 2 else "tea", "n": i % 3, "m": i % 4, "b": i % 5}
            for i in range(24)
        ]
    )
    db.t.create_index([("a", "text")])
    db.t.create_index("n")
    db.t.create_index([("m", 1), ("n", 1)])
    out = []
    for _ in range(100):
        f = tree(3, True)
        spec = {"s": {"$meta": "textScore"}} if r.random() < 0.3 else None
        command: dict[str, Any] = {"find": "t", "filter": f}
        if spec:
            command["projection"] = spec
        try:
            said = db.command({"explain": command, "verbosity": "queryPlanner"})["queryPlanner"]
            answer = [said["parsedQuery"], plan(said["winningPlan"])]
            answer.append(sorted((d["_id"], d.get("s")) for d in db.t.find(f, spec)))
            out.append((show(command), show(answer)))
        except OperationFailure as e:
            out.append((show(command), refusal(e)))
    return out


def code_points(db: Any, seed: int) -> list[tuple[str, str]]:
    """One chunk of 400 code points, `seed` counting the chunks."""
    points = [p for p in range(seed * 400 + 1, seed * 400 + 401) if not 0xD800 <= p < 0xE000]
    db.drop_collection("t")
    db.create_collection("t")
    db.t.create_index([("a", "text")])
    search = " ".join(f"{p:06x}q{chr(p)}q" for p in points if chr(p) not in '"-')
    out = []
    for language in LANGUAGES[:-2]:
        text = {"$search": search, "$language": language}
        said = db.command(
            {"explain": {"find": "t", "filter": {"$text": text}}, "verbosity": "queryPlanner"}
        )
        parsed = searched(said["queryPlanner"]["winningPlan"])
        out += [(f"{language}, chunk {seed}", term) for term in parsed["terms"]]
    return out


def stop_words(db: Any, seed: int) -> list[tuple[str, str]]:
    """Every word of every list, searched for in one language."""
    source = Path(__file__).parents[2] / "crates/secantus-core/src/fts/stop_words.rs"
    words = sorted(set(re.findall(r'"([^"]+)"', source.read_text(encoding="utf-8"))))
    language = LANGUAGES[seed % len(LANGUAGES)]
    db.drop_collection("t")
    db.create_collection("t")
    db.t.create_index([("a", "text")])
    out = []
    # One at a time says which word it is; a chunk is quicker, and enough.
    for at in range(0, len(words), 40):
        text = {"$search": " ".join(words[at : at + 40]), "$language": language}
        said = db.command(
            {"explain": {"find": "t", "filter": {"$text": text}}, "verbosity": "queryPlanner"}
        )
        parsed = searched(said["queryPlanner"]["winningPlan"])
        out.append((f"{language}: {text['$search']}", show(sorted(parsed["terms"]))))
    return out


SWEEPS = {
    "scores": scores,
    "filters": filters,
    "code-points": code_points,
    "stop-words": stop_words,
}


def main() -> int:
    parser = argparse.ArgumentParser(description=(__doc__ or "").split("\n")[0])
    parser.add_argument("sweep", choices=SWEEPS)
    parser.add_argument("--mongod", default="mongodb://127.0.0.1:27017")
    parser.add_argument("--server", default="mongodb://127.0.0.1:27018")
    parser.add_argument("--seed", type=int, default=1)
    parser.add_argument("--rounds", type=int, default=10)
    parser.add_argument("--show", type=int, default=10, help="differences to print")
    args = parser.parse_args()
    dbs = [
        pymongo.MongoClient(uri, directConnection=True)["probe_text"]
        for uri in (args.mongod, args.server)
    ]
    compared = different = 0
    for seed in range(args.seed, args.seed + args.rounds):
        theirs, ours = (SWEEPS[args.sweep](db, seed) for db in dbs)
        if len(theirs) != len(ours):
            print(f"seed {seed}: {len(theirs)} answers of mongod's, {len(ours)} of ours")
            different += 1
        for (name, a), (_, b) in zip(theirs, ours, strict=False):
            compared += 1
            if a != b:
                different += 1
                if different <= args.show:
                    print(f"seed {seed}: {name}\n  mongod:       {a}\n  secantusd-mdb: {b}")
    print(f"{args.sweep}: {compared} compared, {different} different")
    return 1 if different else 0


if __name__ == "__main__":
    sys.exit(main())
