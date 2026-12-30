### Queries, `$pull` and array filters by reference, as MongoDB reads them

`{$pull: {refs: DBRef("c", 1)}}` was refused with "unknown top level operator:
$ref", as was any query that names `$ref`, `$id` or `$db` as a field. An array
filter was checked less than a query is, so an operator MongoDB does not know
was ignored and the update ran, and `$pull` took a condition that begins with
`$not`, which MongoDB refuses, and removed what it matched. A validator, a partial index's filter and a change stream's
`$match` were each checked by a list of their own, so a reference was refused
in two of them, and a validator naming an operator or a variable that does not
exist was stored. Each is compared with MongoDB 8.2.11 in
`tests/mongod_live/test_dbref_queries.py` and
`tests/mongod_live/test_filters_that_are_not_queries.py`.

#### Fixed

- `$ref`, `$id` and `$db` are field names at the top level of a query and in an `$elemMatch`, a `$pull` condition, a `$graphLookup` restriction and what an upsert takes from its query. A condition is a reference when it holds `$ref` and `$id` in any order, and with one of them alone it is refused.
- An upsert whose query equals a reference stores the reference.
- An array filter is refused wherever a query would be, with MongoDB's message; so are `$text`, `$where`, `$expr`, `$jsonSchema` and `$near` in one.
- `$pull` refuses a condition that begins with `$not`, and names the first problem in the condition and its path that MongoDB names.
- `$jsonSchema` is refused inside `$pull`, array filters and `$elemMatch` projections (224).
- An `$elemMatch` projection takes `$and`, `$or`, `$nor` and `$comment`, tests elements that are arrays, and follows the collation in its object form.
- `$sampleRate` in an `$elemMatch` is refused.
- `explain` shows the query under a `$not` of an `$elemMatch` parsed, gathers an `$elemMatch`'s `$or` of equalities into an `$in`, and leaves a comparison's value as given.
- A `partialFilterExpression` and a change stream's `$match` take what a query takes, and are refused with a query's message. One a partial index does not support is printed whole, nested conditions included.
- A validator is refused when an `$expr` in it does not parse, names a variable that does not exist, or uses `$rand` or `$function`, and when it samples (`$sampleRate` between 0 and 1).
- What a refused document is told of a validator that names a reference is what MongoDB tells it.
