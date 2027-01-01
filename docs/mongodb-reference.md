# MongoDB server reference

Everything `secantusd-mdb` accepts, in one place: commands, query and update
operators, aggregation stages, expression operators, accumulators, window
functions, index and collection types, and what it refuses and how.

The server is held to **`mongod` 8.2** (it reports version `8.2.11`): a
supported item behaves as `mongod`'s does, down to error codes and messages.
The lists below were read from a running `secantusd-mdb` 0.5.3-beta.199
(`listCommands`, and `tools/probes/mongodb_surface.py` in the repository,
which tries each name and records the answer).

## How an unsupported feature answers

The server refuses what it does not implement with the error `mongod` gives
for an unknown name, or for the missing component. It never accepts an
operation and silently does something else.

| What was sent | Code | Message |
| --- | --- | --- |
| An unknown command | 59 `CommandNotFound` | `no such command: '<name>'` |
| An unknown aggregation stage | 40324 | `Unrecognized pipeline stage name: '<name>'` |
| An unknown expression operator | 31325 (in `$project`) | `Unknown expression <name>` |
| An unknown query operator | 2 `BadValue` | `unknown operator: <name>` |
| An unknown update operator | 9 `FailedToParse` | `Unknown modifier: <name>...` |
| An unknown accumulator | 15952 | `unknown group operator '<name>'` |
| An unknown window function | 9 `FailedToParse` | `Unrecognized window function, <name>` |
| Server-side JavaScript: `mapReduce` with JS functions, `$accumulator` | 31264 | `Cannot run server-side javascript without the javascript engine enabled` |
| `$where` | 6108304 | `no globalScriptEngine in $where parsing` |
| `$function` | 31325 | `Unknown expression $function` |
| A text index | 67 `CannotCreateIndex` | `text indexes (field "<f>") are not supported...` |
| `$text` | 27 `IndexNotFound` | `text index required for $text query` |
| `$search`, `$searchMeta`, `$vectorSearch`, `$listSearchIndexes` | 31082 | `...requires additional configuration. Please connect to Atlas...` |

## Not supported

| Area | What | Why |
| --- | --- | --- |
| Topology | Replica sets of more than one member, sharding, elections | Single-node by design. The server answers `hello` as the primary of a one-member replica set named `secantus`, so change streams and transactions work. |
| JavaScript | `$where`, `$function`, `$accumulator`, `mapReduce` with JS functions | There is no JavaScript engine; the server answers as `mongod --noscripting` does. |
| Text search | Text indexes, `$text` | Not implemented. |
| Atlas | `$search`, `$searchMeta`, `$vectorSearch`, search indexes | Atlas services, as on a self-managed `mongod`. |
| Sharding stages | `$shardedDataDistribution`, `$listClusterCatalog` | No cluster. |
| Authentication | LDAP, Kerberos (GSSAPI), `MONGODB-AWS`, `MONGODB-OIDC`, keyfile cluster auth | SCRAM-SHA-256, SCRAM-SHA-1 and `MONGODB-X509` are supported. |
| Encryption | Queryable Encryption (`encryptedFields` on `create`) | Not implemented: `create` refuses the field (40415). |

## Commands

The 126 commands `listCommands` reports.

| Group | Commands |
| --- | --- |
| Handshake and diagnostics | `hello`, `isMaster`, `ping`, `buildInfo`, `whatsmyuri`, `hostInfo`, `features`, `listCommands`, `connectionStatus`, `getCmdLineOpts`, `getLog`, `serverStatus`, `top`, `currentOp`, `lockInfo`, `connPoolStats`, `getDiagnosticData`, `shardingState` |
| CRUD | `insert`, `find`, `update`, `delete`, `findAndModify`, `bulkWrite`, `count`, `distinct`, `aggregate`, `mapReduce` (see above), `getMore`, `killCursors`, `explain` |
| Collections and databases | `create`, `drop`, `dropDatabase`, `listCollections`, `listDatabases`, `renameCollection`, `collMod`, `collStats`, `dbStats`, `dataSize`, `dbHash`, `convertToCapped`, `cloneCollectionAsCapped`, `validate`, `validateDBMetadata`, `compact`, `autoCompact`, `filemd5` |
| Indexes | `createIndexes`, `dropIndexes`, `listIndexes`, `reIndex` |
| Sessions and transactions | `startSession`, `endSessions`, `refreshSessions`, `killSessions`, `killAllSessions`, `killAllSessionsByPattern`, `commitTransaction`, `abortTransaction` |
| Users and roles | `createUser`, `updateUser`, `dropUser`, `dropAllUsersFromDatabase`, `usersInfo`, `grantRolesToUser`, `revokeRolesFromUser`, `createRole`, `updateRole`, `dropRole`, `dropAllRolesFromDatabase`, `rolesInfo`, `grantRolesToRole`, `revokeRolesFromRole`, `grantPrivilegesToRole`, `revokePrivilegesFromRole`, `invalidateUserCache` |
| Authentication | `saslStart`, `saslContinue`, `authenticate`, `logout` |
| Server administration | `shutdown`, `fsync`, `fsyncUnlock`, `logRotate`, `rotateCertificates`, `profile`, `killOp`, `dropConnections`, `releaseMemory`, `setParameter`, `getParameter`, `setClusterParameter`, `getClusterParameter`, `setDefaultRWConcern`, `getDefaultRWConcern`, `setFeatureCompatibilityVersion`, `setUserWriteBlockMode`, `dbCheck`, `applyOps`, `appendOplogNote` |
| Query plans and settings | `planCacheClear`, `planCacheSetFilter`, `planCacheListFilters`, `planCacheClearFilters`, `setQuerySettings`, `removeQuerySettings` |
| Replica-set commands (of the one-member set) | `replSetGetStatus`, `replSetGetConfig`, `replSetInitiate`, `replSetReconfig`, `replSetResizeOplog`, `replSetStepDown`, `replSetFreeze`, `replSetMaintenance`, `replSetGetRBID` |
| Search indexes (answer as a `mongod` without Atlas) | `createSearchIndexes`, `updateSearchIndex`, `dropSearchIndex`, `listSearchIndexes` |
| SecantusDB's own | `secantusAdmin.backupArchive`, `secantusAdmin.restoreArchive`, `secantusAdmin.archiveBaseSnapshot`, `secantusAdmin.pruneOplog`, `secantusAdmin.pruneTtl` (see [Backup and recovery](recovery.md)) |

## Query operators

| Kind | Operators |
| --- | --- |
| Comparison | `$eq`, `$ne`, `$gt`, `$gte`, `$lt`, `$lte`, `$in`, `$nin` |
| Logical | `$and`, `$or`, `$nor`, `$not` |
| Element | `$exists`, `$type` |
| Evaluation | `$expr`, `$jsonSchema`, `$mod`, `$regex` (with `$options`), `$comment`, `$sampleRate` |
| Array | `$all`, `$elemMatch`, `$size` |
| Bitwise | `$bitsAllSet`, `$bitsAnySet`, `$bitsAllClear`, `$bitsAnyClear` |
| Geospatial | `$geoWithin`, `$geoIntersects`, `$near`, `$nearSphere`, with `$geometry`, `$center`, `$centerSphere`, `$box`, `$polygon`, `$minDistance`, `$maxDistance` (see [Geospatial](geospatial.md)) |
| Refused | `$where`, `$text` |

## Update operators

| Kind | Operators |
| --- | --- |
| Field | `$set`, `$unset`, `$setOnInsert`, `$inc`, `$mul`, `$min`, `$max`, `$rename`, `$currentDate`, `$bit` |
| Array | `$push`, `$addToSet`, `$pop`, `$pull`, `$pullAll` |
| Array modifiers | `$each`, `$position`, `$slice`, `$sort` |
| Positional | `$` (first match), `$[]` (all elements), `$[<identifier>]` with `arrayFilters` |
| Pipeline updates | an update given as an array of `$set` / `$addFields`, `$unset` / `$project`, `$replaceRoot` / `$replaceWith` stages |

## Aggregation stages

| Kind | Stages |
| --- | --- |
| Filter and shape | `$match`, `$project`, `$addFields`, `$set`, `$unset`, `$replaceRoot`, `$replaceWith`, `$redact` |
| Order and page | `$sort`, `$limit`, `$skip`, `$sample` |
| Group | `$group`, `$bucket`, `$bucketAuto`, `$sortByCount`, `$count`, `$facet` |
| Arrays | `$unwind` |
| Joins and unions | `$lookup`, `$graphLookup`, `$unionWith` |
| Window and gaps | `$setWindowFields`, `$densify` (numeric and date fields), `$fill` |
| Output | `$out`, `$merge` |
| Geospatial | `$geoNear` |
| Sources | `$documents`, `$collStats`, `$indexStats`, `$planCacheStats`, `$listCatalog`, `$currentOp`, `$listSessions`, `$listLocalSessions`, `$listSampledQueries`, `$querySettings`, `$queryStats` |
| Change streams | `$changeStream`, `$changeStreamSplitLargeEvent` (see [Change streams](change-streams.md)) |
| Ranking (new in 8.2) | `$rankFusion`, `$scoreFusion`, `$score` |
| Refused | `$search`, `$searchMeta`, `$vectorSearch`, `$listSearchIndexes` (31082); `$shardedDataDistribution`, `$listClusterCatalog` (40324) |

## `$group` accumulators

`$sum`, `$avg`, `$min`, `$max`, `$count`, `$first`, `$last`, `$push`,
`$addToSet`, `$mergeObjects`, `$stdDevPop`, `$stdDevSamp`, `$firstN`,
`$lastN`, `$minN`, `$maxN`, `$top`, `$bottom`, `$topN`, `$bottomN`,
`$median`, `$percentile`, `$concatArrays`, `$setUnion`.

Refused: `$accumulator` (JavaScript).

## Window functions (`$setWindowFields`)

Every accumulator above that `mongod` allows in a window, and: `$rank`,
`$denseRank`, `$documentNumber`, `$shift`, `$derivative`, `$integral`,
`$expMovingAvg`, `$linearFill`, `$locf`, `$covariancePop`, `$covarianceSamp`,
`$minMaxScaler`.

## Expression operators

| Kind | Operators |
| --- | --- |
| Arithmetic | `$abs`, `$add`, `$ceil`, `$divide`, `$exp`, `$floor`, `$ln`, `$log`, `$log10`, `$mod`, `$multiply`, `$pow`, `$round`, `$sqrt`, `$subtract`, `$trunc`, `$sigmoid` |
| Trigonometry | `$sin`, `$cos`, `$tan`, `$asin`, `$acos`, `$atan`, `$atan2`, `$sinh`, `$cosh`, `$tanh`, `$asinh`, `$acosh`, `$atanh`, `$degreesToRadians`, `$radiansToDegrees` |
| Comparison | `$cmp`, `$eq`, `$ne`, `$gt`, `$gte`, `$lt`, `$lte` |
| Boolean and conditional | `$and`, `$or`, `$not`, `$cond`, `$ifNull`, `$switch` |
| Strings | `$concat`, `$indexOfBytes`, `$indexOfCP`, `$ltrim`, `$rtrim`, `$trim`, `$regexFind`, `$regexFindAll`, `$regexMatch`, `$replaceOne`, `$replaceAll`, `$split`, `$strLenBytes`, `$strLenCP`, `$strcasecmp`, `$substr`, `$substrBytes`, `$substrCP`, `$toLower`, `$toUpper` |
| Arrays | `$arrayElemAt`, `$arrayToObject`, `$concatArrays`, `$filter`, `$first`, `$firstN`, `$in`, `$indexOfArray`, `$isArray`, `$last`, `$lastN`, `$map`, `$maxN`, `$minN`, `$objectToArray`, `$range`, `$reduce`, `$reverseArray`, `$size`, `$slice`, `$sortArray`, `$zip` |
| Sets | `$allElementsTrue`, `$anyElementTrue`, `$setDifference`, `$setEquals`, `$setIntersection`, `$setIsSubset`, `$setUnion` |
| Documents and fields | `$getField`, `$setField`, `$unsetField`, `$mergeObjects`, `$let`, `$literal`, `$const`, `$meta` |
| Dates | `$dateAdd`, `$dateSubtract`, `$dateDiff`, `$dateTrunc`, `$dateFromParts`, `$dateToParts`, `$dateFromString`, `$dateToString`, `$year`, `$month`, `$week`, `$dayOfYear`, `$dayOfMonth`, `$dayOfWeek`, `$hour`, `$minute`, `$second`, `$millisecond`, `$isoWeekYear`, `$isoWeek`, `$isoDayOfWeek` |
| Timestamps | `$tsSecond`, `$tsIncrement` |
| Types and conversion | `$type`, `$isNumber`, `$convert`, `$toBool`, `$toDate`, `$toDecimal`, `$toDouble`, `$toInt`, `$toLong`, `$toObjectId`, `$toString`, `$toUUID`, `$toHashedIndexKey` |
| Bitwise | `$bitAnd`, `$bitOr`, `$bitXor`, `$bitNot` |
| Size | `$bsonSize`, `$binarySize` |
| Accumulators used as expressions | `$sum`, `$avg`, `$min`, `$max`, `$stdDevPop`, `$stdDevSamp`, `$median`, `$percentile` |
| Vectors | `$similarityCosine`, `$similarityDotProduct`, `$similarityEuclidean` |
| Random | `$rand` |

Variables: `$$ROOT`, `$$CURRENT`, `$$REMOVE`, `$$NOW`, `$$CLUSTER_TIME`,
`$$DESCEND`, `$$PRUNE`, `$$KEEP`, and the ones `$let`, `$map`, `$filter`,
`$reduce` and `$lookup` bind.

Refused: `$function` (JavaScript).

## Indexes

| Index | Supported |
| --- | --- |
| Single field, compound, mixed direction | yes |
| Multikey (over an array field) | yes |
| Unique | yes |
| Sparse | yes |
| Partial (`partialFilterExpression`) | yes |
| TTL (`expireAfterSeconds`) | yes; documents expire every 60 seconds, as on `mongod` |
| Hashed | yes |
| Wildcard (`$**`, `wildcardProjection`) | yes |
| `2d`, `2dsphere` | yes (see [Geospatial](geospatial.md)) |
| Hidden | yes |
| Collation | yes, through the ICU `mongod` links |
| Text | no (67) |

[Indexes](indexes.md) describes how the planner uses them and what `explain`
reports.

## Collections

| Kind | Supported |
| --- | --- |
| Ordinary collections | yes |
| Capped (`capped`, `size`, `max`) | yes |
| Views (`viewOn`, `pipeline`) | yes |
| Time series (`timeseries`) | yes |
| Clustered (`clusteredIndex`) | yes |
| Schema validation (`validator`, `$jsonSchema`) | yes |
| Change-stream pre- and post-images (`changeStreamPreAndPostImages`) | yes |

## Sessions, transactions and concerns

| Feature | Supported |
| --- | --- |
| Logical sessions | yes |
| Multi-document transactions | yes, with the default replica-set persona (not with `--standalone`) |
| Retryable writes | yes |
| Change streams | yes, with the default replica-set persona |
| Write concern | `w: 1`, `w: "majority"` and `j` are honoured for the one member; `w: 2` or more fails with 100, `Not enough data-bearing nodes`, as on a one-member `mongod` set. See [Durability](configuration.md#durability--sync_on_commit). |
| Read concern | `local`, `available`, `majority`, `linearizable`, `snapshot` (with `atClusterTime` on a store created with the default logging mode). `majority`, `snapshot` and change streams show what is in the journal, as `mongod`'s do: a `w: 1` write is there within 100 ms, a journaled or `w: "majority"` one at once |

## Wire protocol and drivers

| Feature | Supported |
| --- | --- |
| `OP_MSG`, and legacy `OP_QUERY` for the handshake | yes |
| Wire compression (`OP_COMPRESSED`): `snappy`, `zstd`, `zlib` | yes |
| TLS and mutual TLS | yes (see [Configuration](configuration.md#tls)) |
| GridFS (a driver feature over ordinary collections, and `filemd5`) | yes |
| `mongosh`, `mongodump`, `mongorestore` | connect as to `mongod` |

## Connection strings

| Server started with | Connect with |
| --- | --- |
| `secantusd-mdb --port 27017` | `mongodb://127.0.0.1:27017/` |
| `--auth` | `mongodb://user:password@127.0.0.1:27017/?authSource=admin` |
| TLS | `mongodb://host:27017/?tls=true&tlsCAFile=ca.pem` |
| Python `MongoServer()` | `server.uri` |
| Rust `secantus_mdb::Server` | `server.uri()` |

The server answers `hello` as a one-member replica set, so a driver's default
topology discovery works with the plain URL. `?directConnection=true` skips
discovery and also works; `?replicaSet=secantus` is accepted.
