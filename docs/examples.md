# Examples

Each example below runs end-to-end against a real `secantusd-mdb`, started from
Python with the `secantusdb` launcher (`pip install SecantusDB`).

Snippets use `MongoServer()`, which picks a free port and keeps the data in a
temporary directory removed on exit, so each one is self-contained. **A
deployed server is on-disk and single-port** — run `secantusd-mdb
--storage-path ./secantus-data --port 27017` as a daemon and connect with
`MongoClient("mongodb://127.0.0.1:27017")`. See [Quickstart](quickstart.md)
for the real-usage shape.

The running theme is a small wine-cellar app — bottles, regions, vintages.

## Connect

```python
from pymongo import MongoClient
from secantusdb import MongoServer

with MongoServer() as server:
    client = MongoClient(server.uri)
    db = client["wine_cellar"]
    print(db.command("ping"))   # {'ok': 1.0}
```

`server.uri` is a `mongodb://127.0.0.1:<port>` string — pass it straight
to `MongoClient`. The context manager starts the server and, on exit, stops
it, closes WiredTiger and removes the temporary data directory.

## Insert

```python
from pymongo import MongoClient
from secantusdb import MongoServer

with MongoServer() as server:
    bottles = MongoClient(server.uri)["wine_cellar"]["bottles"]

    one = bottles.insert_one(
        {"name": "Pommard 2018", "region": "Burgundy", "year": 2018}
    )
    print(one.inserted_id)      # auto-generated ObjectId

    many = bottles.insert_many(
        [
            {"_id": 2, "name": "Brunello 2015", "region": "Tuscany", "year": 2015},
            {"_id": 3, "name": "Barolo 2017", "region": "Piedmont", "year": 2017},
            {"_id": 4, "name": "Pommard 2020", "region": "Burgundy", "year": 2020},
        ]
    )
    print(many.inserted_ids)    # [2, 3, 4]

    print(bottles.count_documents({}))   # 4
```

`insert_one` returns auto-generated ObjectIds; explicit `_id` values are
preserved as-is, including non-string types (int, Decimal128, ObjectId,
UUID, BSON binary).

## Indexes

SecantusDB has a real query planner backed by WiredTiger B-trees. Indexes
accelerate equality, range, sort, and `$in` queries; `explain()` reports
which index was used.

```python
from pymongo import MongoClient
from secantusdb import MongoServer

with MongoServer() as server:
    bottles = MongoClient(server.uri)["wine_cellar"]["bottles"]

    # Single-field ascending.
    bottles.create_index([("year", 1)])

    # Compound, mixed direction. The planner can also serve a sort on
    # `region` ascending alone using this index's leading field.
    bottles.create_index([("region", 1), ("year", -1)])

    # Partial index — only docs that match the filter are entered.
    # Useful for keeping the index small when you only query a subset.
    bottles.create_index(
        [("year", 1)],
        name="year_recent",
        partialFilterExpression={"year": {"$gte": 2015}},
    )

    # Unique constraint.
    bottles.create_index([("name", 1)], unique=True)

    # See what's there.
    for ix in bottles.list_indexes():
        print(ix["name"], ix.get("key"))

    # Drop a single index.
    bottles.drop_index("year_recent")
```

For TTL indexes (`expireAfterSeconds`) and the full picker semantics, see
[Indexes](indexes.md).

## Query

```python
from pymongo import MongoClient
from secantusdb import MongoServer

with MongoServer() as server:
    bottles = MongoClient(server.uri)["wine_cellar"]["bottles"]
    bottles.insert_many(
        [
            {"_id": 1, "name": "Pommard 2018", "region": "Burgundy", "year": 2018},
            {"_id": 2, "name": "Brunello 2015", "region": "Tuscany", "year": 2015},
            {"_id": 3, "name": "Barolo 2017", "region": "Piedmont", "year": 2017},
            {"_id": 4, "name": "Pommard 2020", "region": "Burgundy", "year": 2020},
        ]
    )
    bottles.create_index([("year", 1)])

    # Equality.
    burgundies = list(bottles.find({"region": "Burgundy"}))

    # Range, with sort + projection.
    drinking_window = list(
        bottles.find(
            {"year": {"$gte": 2015, "$lte": 2018}},
            projection={"name": 1, "year": 1, "_id": 0},
        ).sort("year")
    )

    # $in.
    italian = list(bottles.find({"region": {"$in": ["Tuscany", "Piedmont"]}}))

    # Aggregation pipeline.
    by_region = list(
        bottles.aggregate(
            [
                {"$group": {
                    "_id": "$region",
                    "count": {"$sum": 1},
                    "oldest": {"$min": "$year"},
                }},
                {"$sort": {"_id": 1}},
            ]
        )
    )

    # explain() shows which index the planner picked (IXSCAN vs COLLSCAN).
    plan = bottles.find({"year": {"$gte": 2017}}).explain()
    stage = plan["queryPlanner"]["winningPlan"]["inputStage"]
    print(stage["stage"], stage.get("indexName"))   # IXSCAN year_1
```

## Update

```python
from pymongo import MongoClient
from secantusdb import MongoServer

with MongoServer() as server:
    bottles = MongoClient(server.uri)["wine_cellar"]["bottles"]
    bottles.insert_one({"_id": 1, "name": "Pommard 2018", "drunk": False})

    bottles.update_one({"_id": 1}, {"$set": {"drunk": True, "score": 92}})
    bottles.update_many({"region": "Burgundy"}, {"$inc": {"score": 1}})

    # Atomic findAndModify.
    doc = bottles.find_one_and_update(
        {"_id": 1},
        {"$set": {"notes": "Black cherry, earth"}},
        return_document=True,   # ReturnDocument.AFTER
    )
```

## Drop

```python
from pymongo import MongoClient
from secantusdb import MongoServer

with MongoServer() as server:
    client = MongoClient(server.uri)
    cellar = client["wine_cellar"]
    cellar["bottles"].insert_one({"name": "Pommard 2018"})
    cellar["tastings"].insert_one({"bottle": "Pommard 2018", "score": 92})

    # Drop one collection — indexes go with it.
    cellar["tastings"].drop()
    print(cellar.list_collection_names())     # ['bottles']

    # Drop the whole database.
    client.drop_database("wine_cellar")
    print("wine_cellar" in client.list_database_names())   # False
```

`drop_database` removes every collection, every index, and the database
metadata in one call. After it returns, the next `client["wine_cellar"]`
reference creates a fresh, empty database.

## Pytest fixture

Wrap the server in a fixture to get a fresh database per test. With
`pytest-xdist` each worker gets its own port, so the suite can fan out
freely.

```python
import pytest
from pymongo import MongoClient
from secantusdb import MongoServer


@pytest.fixture
def db():
    with MongoServer() as server:
        client = MongoClient(server.uri)
        try:
            yield client["wine_cellar"]
        finally:
            client.close()


def test_insert_round_trip(db):
    db["bottles"].insert_one({"_id": 1, "name": "Pommard 2018"})
    assert db["bottles"].find_one({"_id": 1})["name"] == "Pommard 2018"


def test_index_picks_correctly(db):
    db["bottles"].create_index([("year", 1)])
    db["bottles"].insert_many(
        [{"_id": i, "year": 2010 + i} for i in range(10)]
    )
    plan = db["bottles"].find({"year": {"$gte": 2015}}).explain()
    stage = plan["queryPlanner"]["winningPlan"]["inputStage"]
    assert stage["stage"] == "IXSCAN"
    assert stage["indexName"] == "year_1"
```

## Persistent storage

All examples above use a temporary directory so each snippet is
independent. To keep the data in a directory of your choice:

```python
from secantusdb import MongoServer

# Any directory path. Created on first run, reopened intact later.
server = MongoServer(storage_path="/var/lib/cellar", port=27017)
server.start()
try:
    # ... server is now persistent at /var/lib/cellar ...
    pass
finally:
    server.stop()
```

Reopening the same `storage_path` later restores all collections, indexes, and
documents.

## The PostgreSQL server

The same shape with `secantusd-pg` and `psycopg` (`pip install "psycopg[binary]"`).
`PostgresServer` runs the binary as a child process; `server.dsn` is a
`postgresql://postgres@127.0.0.1:<port>/postgres` URL. (The Windows wheel
carries no `secantusd-pg`: there, start the binary yourself as in
[The PostgreSQL server](postgres-server.md) and connect to its address.)

```python
import psycopg
from secantusdb import PostgresServer

with PostgresServer() as server, psycopg.connect(server.dsn) as conn:
    conn.execute("""
        CREATE TABLE bottles (
            id      serial PRIMARY KEY,
            name    text NOT NULL,
            region  text NOT NULL,
            vintage int  CHECK (vintage > 1900),
            notes   jsonb
        )""")
    conn.execute("CREATE INDEX bottles_region ON bottles (region)")
    with conn.cursor() as cur:
        cur.executemany(
            "INSERT INTO bottles (name, region, vintage, notes) VALUES (%s, %s, %s, %s)",
            [
                ("Barolo", "Piedmont", 2016, '{"score": 95}'),
                ("Barbaresco", "Piedmont", 2018, '{"score": 93}'),
                ("Chablis", "Burgundy", 2020, None),
            ],
        )
    conn.commit()

    rows = conn.execute(
        """SELECT region, count(*), max((notes->>'score')::int)
           FROM bottles GROUP BY region ORDER BY region"""
    ).fetchall()
    print(rows)   # [('Burgundy', 1, None), ('Piedmont', 2, 95)]

    # A constraint violation is PostgreSQL's error, with its SQLSTATE.
    try:
        with conn.transaction():
            conn.execute("UPDATE bottles SET vintage = 1800 WHERE name = 'Chablis'")
    except psycopg.errors.CheckViolation as exc:
        print(exc.sqlstate)   # 23514
```

The SQL the server runs is in the [SQL / PostgreSQL interface](sql.md).
