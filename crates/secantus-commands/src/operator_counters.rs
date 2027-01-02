//! `serverStatus.metrics.aggStageCounters` and `metrics.operatorCounters`:
//! how many times each aggregation stage, expression, query operator and
//! accumulator has been asked for.
//!
//! mongod 8.2.11 counts what a statement WRITES, as it parses it (measured
//! 2026-12-31, one statement at a time):
//!
//! - Each mention counts once, however many documents it is then run over,
//!   and whether or not the statement goes on to fail. A statement that does
//!   not parse counts nothing.
//! - `{x: 1}` is an `$eq`; an implied `$and` is nothing. A `$jsonSchema`, an
//!   `$elemMatch` in an `$all`, a `$literal`'s value and a `find`'s
//!   projection are not looked into.
//! - `$bucket`, `$count`, `$fill`, `$sortByCount` and `$sampleRate` also
//!   count the operators mongod makes them of.
//! - A `count` or `distinct` counts nothing, except of a view.
//! - Of an `update`'s statements only the first is counted, but each of a
//!   `delete` and of a `bulkWrite`. A write by `_id` alone counts no query,
//!   nor does one whose update is a pipeline.
//! - A `find` of a view counts its own operators, then those of the
//!   aggregation it becomes, the view's pipeline included. A time-series
//!   collection's reads are parsed twice, over an `$_internalUnpackBucket`.
//! - A `validator` counts when it is set, not when it is applied; a
//!   time-series collection's buckets have one, a `$jsonSchema`.
//!
//! Not reproduced: what mongod builds for itself out of `$changeStream`,
//! `$listSessions`, `$rankFusion`, `$score` and `$scoreFusion` (a change
//! stream is some eighty query operators nobody wrote), the operators of a
//! view a `$lookup` reads, and an update of a time-series collection. Those
//! stages, and what the client wrote in them, do count.

use std::sync::atomic::{AtomicI64, Ordering::Relaxed};

use bson::{Bson, Document};

use crate::storage::Storage;

/// The stages, as mongod 8.2.11 lists them.
const STAGES: [&str; 88] = [
    "$_addReshardingResumeId",
    "$_analyzeShardKeyReadWriteDistribution",
    "$_internalAllCollectionStats",
    "$_internalApplyOplogUpdate",
    "$_internalBoundedSort",
    "$_internalChangeStreamAddPostImage",
    "$_internalChangeStreamAddPreImage",
    "$_internalChangeStreamCheckInvalidate",
    "$_internalChangeStreamCheckResumability",
    "$_internalChangeStreamCheckTopologyChange",
    "$_internalChangeStreamHandleTopologyChange",
    "$_internalChangeStreamInjectControlEvents",
    "$_internalChangeStreamOplogMatch",
    "$_internalChangeStreamTransform",
    "$_internalChangeStreamUnwindTransaction",
    "$_internalComputeGeoNearDistance",
    "$_internalConvertBucketIndexStats",
    "$_internalDensify",
    "$_internalFindAndModifyImageLookup",
    "$_internalInhibitOptimization",
    "$_internalListCollections",
    "$_internalReshardingIterateTransaction",
    "$_internalReshardingOwnershipMatch",
    "$_internalSearchIdLookup",
    "$_internalSetWindowFields",
    "$_internalShardServerInfo",
    "$_internalShredDocuments",
    "$_internalSplitPipeline",
    "$_internalStreamingGroup",
    "$_internalUnpackBucket",
    "$_unpackBucket",
    "$addFields",
    "$bucket",
    "$bucketAuto",
    "$changeStream",
    "$changeStreamSplitLargeEvent",
    "$collStats",
    "$count",
    "$currentOp",
    "$densify",
    "$documents",
    "$facet",
    "$fill",
    "$geoNear",
    "$graphLookup",
    "$group",
    "$indexStats",
    "$limit",
    "$listCachedAndActiveUsers",
    "$listCatalog",
    "$listClusterCatalog",
    "$listLocalSessions",
    "$listMqlEntities",
    "$listSampledQueries",
    "$listSearchIndexes",
    "$listSessions",
    "$lookup",
    "$match",
    "$merge",
    "$mergeCursors",
    "$out",
    "$planCacheStats",
    "$project",
    "$querySettings",
    "$queryStats",
    "$queue",
    "$rankFusion",
    "$redact",
    "$replaceRoot",
    "$replaceWith",
    "$sample",
    "$score",
    "$scoreFusion",
    "$search",
    "$searchBeta",
    "$searchMeta",
    "$set",
    "$setMetadata",
    "$setVariableFromSubPipeline",
    "$setWindowFields",
    "$shardedDataDistribution",
    "$skip",
    "$sort",
    "$sortByCount",
    "$unionWith",
    "$unset",
    "$unwind",
    "$vectorSearch",
];

/// `operatorCounters.expressions`
const EXPRESSIONS: [&str; 170] = [
    "$_internalFindAllValuesAtPath",
    "$_internalFleBetween",
    "$_internalFleEq",
    "$_internalIndexKey",
    "$_internalJsEmit",
    "$_internalKeyStringValue",
    "$_internalOwningShard",
    "$_internalSortKey",
    "$abs",
    "$acos",
    "$acosh",
    "$add",
    "$allElementsTrue",
    "$and",
    "$anyElementTrue",
    "$arrayElemAt",
    "$arrayToObject",
    "$asin",
    "$asinh",
    "$atan",
    "$atan2",
    "$atanh",
    "$avg",
    "$binarySize",
    "$bitAnd",
    "$bitNot",
    "$bitOr",
    "$bitXor",
    "$bsonSize",
    "$ceil",
    "$cmp",
    "$concat",
    "$concatArrays",
    "$cond",
    "$const",
    "$convert",
    "$cos",
    "$cosh",
    "$dateAdd",
    "$dateDiff",
    "$dateFromParts",
    "$dateFromString",
    "$dateSubtract",
    "$dateToParts",
    "$dateToString",
    "$dateTrunc",
    "$dayOfMonth",
    "$dayOfWeek",
    "$dayOfYear",
    "$degreesToRadians",
    "$divide",
    "$encStrContains",
    "$encStrEndsWith",
    "$encStrNormalizedEq",
    "$encStrStartsWith",
    "$eq",
    "$exp",
    "$expr",
    "$filter",
    "$first",
    "$firstN",
    "$floor",
    "$function",
    "$getField",
    "$gt",
    "$gte",
    "$hour",
    "$ifNull",
    "$in",
    "$indexOfArray",
    "$indexOfBytes",
    "$indexOfCP",
    "$isArray",
    "$isNumber",
    "$isoDayOfWeek",
    "$isoWeek",
    "$isoWeekYear",
    "$last",
    "$lastN",
    "$let",
    "$literal",
    "$ln",
    "$log",
    "$log10",
    "$lt",
    "$lte",
    "$ltrim",
    "$map",
    "$max",
    "$maxN",
    "$median",
    "$mergeObjects",
    "$meta",
    "$millisecond",
    "$min",
    "$minN",
    "$minute",
    "$mod",
    "$month",
    "$multiply",
    "$ne",
    "$not",
    "$objectToArray",
    "$or",
    "$percentile",
    "$pow",
    "$radiansToDegrees",
    "$rand",
    "$range",
    "$reduce",
    "$regexFind",
    "$regexFindAll",
    "$regexMatch",
    "$replaceAll",
    "$replaceOne",
    "$reverseArray",
    "$round",
    "$rtrim",
    "$second",
    "$setDifference",
    "$setEquals",
    "$setField",
    "$setIntersection",
    "$setIsSubset",
    "$setUnion",
    "$sigmoid",
    "$similarityCosine",
    "$similarityDotProduct",
    "$similarityEuclidean",
    "$sin",
    "$sinh",
    "$size",
    "$slice",
    "$sortArray",
    "$split",
    "$sqrt",
    "$stdDevPop",
    "$stdDevSamp",
    "$strLenBytes",
    "$strLenCP",
    "$strcasecmp",
    "$substr",
    "$substrBytes",
    "$substrCP",
    "$subtract",
    "$sum",
    "$switch",
    "$tan",
    "$tanh",
    "$toBool",
    "$toDate",
    "$toDecimal",
    "$toDouble",
    "$toHashedIndexKey",
    "$toInt",
    "$toLong",
    "$toLower",
    "$toObjectId",
    "$toString",
    "$toUUID",
    "$toUpper",
    "$trim",
    "$trunc",
    "$tsIncrement",
    "$tsSecond",
    "$type",
    "$unsetField",
    "$week",
    "$year",
    "$zip",
];

/// `operatorCounters.groupAccumulators`
const GROUP_ACCUMULATORS: [&str; 27] = [
    "$_internalConstructStats",
    "$_internalJsReduce",
    "$accumulator",
    "$addToSet",
    "$avg",
    "$bottom",
    "$bottomN",
    "$concatArrays",
    "$count",
    "$first",
    "$firstN",
    "$last",
    "$lastN",
    "$max",
    "$maxN",
    "$median",
    "$mergeObjects",
    "$min",
    "$minN",
    "$percentile",
    "$push",
    "$setUnion",
    "$stdDevPop",
    "$stdDevSamp",
    "$sum",
    "$top",
    "$topN",
];

/// `operatorCounters.match`
const MATCH: [&str; 35] = [
    "$all",
    "$alwaysFalse",
    "$alwaysTrue",
    "$and",
    "$bitsAllClear",
    "$bitsAllSet",
    "$bitsAnyClear",
    "$bitsAnySet",
    "$comment",
    "$elemMatch",
    "$eq",
    "$exists",
    "$expr",
    "$geoIntersects",
    "$geoWithin",
    "$gt",
    "$gte",
    "$in",
    "$jsonSchema",
    "$lt",
    "$lte",
    "$mod",
    "$ne",
    "$near",
    "$nearSphere",
    "$nin",
    "$nor",
    "$not",
    "$or",
    "$regex",
    "$sampleRate",
    "$size",
    "$text",
    "$type",
    "$where",
];

/// `operatorCounters.windowAccumulators`
const WINDOW_ACCUMULATORS: [&str; 35] = [
    "$addToSet",
    "$avg",
    "$bottom",
    "$bottomN",
    "$concatArrays",
    "$count",
    "$covariancePop",
    "$covarianceSamp",
    "$denseRank",
    "$derivative",
    "$documentNumber",
    "$expMovingAvg",
    "$first",
    "$firstN",
    "$integral",
    "$last",
    "$lastN",
    "$linearFill",
    "$locf",
    "$max",
    "$maxN",
    "$median",
    "$min",
    "$minMaxScaler",
    "$minN",
    "$percentile",
    "$push",
    "$rank",
    "$setUnion",
    "$shift",
    "$stdDevPop",
    "$stdDevSamp",
    "$sum",
    "$top",
    "$topN",
];

type Counts<const N: usize> = [AtomicI64; N];

static STAGE_COUNTS: Counts<{ STAGES.len() }> = [const { AtomicI64::new(0) }; STAGES.len()];
static EXPRESSION_COUNTS: Counts<{ EXPRESSIONS.len() }> =
    [const { AtomicI64::new(0) }; EXPRESSIONS.len()];
static GROUP_COUNTS: Counts<{ GROUP_ACCUMULATORS.len() }> =
    [const { AtomicI64::new(0) }; GROUP_ACCUMULATORS.len()];
static MATCH_COUNTS: Counts<{ MATCH.len() }> = [const { AtomicI64::new(0) }; MATCH.len()];
static WINDOW_COUNTS: Counts<{ WINDOW_ACCUMULATORS.len() }> =
    [const { AtomicI64::new(0) }; WINDOW_ACCUMULATORS.len()];

thread_local! {
    static QUIET: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Run `f` counting nothing: a statement already counted, or one this server
/// writes for itself.
pub(crate) fn quietly<T>(f: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            QUIET.with(|q| q.set(self.0));
        }
    }
    let _restore = Restore(QUIET.with(|q| q.replace(true)));
    f()
}

/// What one statement mentions, counted together once all of it is read.
#[derive(Default)]
struct Mentions {
    found: Vec<&'static AtomicI64>,
    /// It holds a query operator there is none of: it does not parse.
    unparsed: bool,
    /// What is read is the pipeline of a `$unionWith`, or one parsed again:
    /// its operators do not count, but those of the `$lookup`s in it do.
    held: bool,
    /// What is read is parsed again, which no stage counts for.
    again: bool,
}

impl Mentions {
    fn add(&mut self, names: &[&str], counts: &'static [AtomicI64], name: &str) -> bool {
        let at = names.binary_search(&name);
        if let (Ok(i), false) = (at, self.held) {
            self.found.push(&counts[i]);
        }
        at.is_ok()
    }

    fn stage(&mut self, name: &str) {
        if let (Ok(i), false) = (STAGES.binary_search(&name), self.again) {
            self.found.push(&STAGE_COUNTS[i]);
        }
    }

    fn operator(&mut self, name: &str) -> bool {
        self.add(&EXPRESSIONS, &EXPRESSION_COUNTS, name)
    }

    fn query(&mut self, name: &str) -> bool {
        self.add(&MATCH, &MATCH_COUNTS, name)
    }

    fn group_accumulator(&mut self, name: &str) {
        self.add(&GROUP_ACCUMULATORS, &GROUP_COUNTS, name);
    }

    fn window_accumulator(&mut self, name: &str) {
        self.add(&WINDOW_ACCUMULATORS, &WINDOW_COUNTS, name);
    }

    fn count(self) {
        if self.unparsed || QUIET.with(std::cell::Cell::get) {
            return;
        }
        for counter in self.found {
            counter.fetch_add(1, Relaxed);
        }
    }

    /// An expression, or a document or array of them.
    fn expression(&mut self, value: &Bson) {
        match value {
            Bson::Document(d) => {
                for (name, value) in d {
                    if name.starts_with('$') {
                        self.operator(name);
                        if matches!(name.as_str(), "$literal" | "$const") {
                            continue;
                        }
                    }
                    // A sort is not an expression.
                    if name != "sortBy" {
                        self.expression(value);
                    }
                }
            }
            Bson::Array(items) => items.iter().for_each(|v| self.expression(v)),
            _ => {}
        }
    }

    /// A query.
    fn filter(&mut self, filter: &Document) {
        for (name, value) in filter {
            if !name.starts_with('$') {
                self.predicate(value);
                continue;
            }
            self.unparsed |= !self.query(name);
            match (name.as_str(), value) {
                ("$and" | "$or" | "$nor", Bson::Array(branches)) => {
                    for branch in branches.iter().filter_map(Bson::as_document) {
                        self.filter(branch);
                    }
                }
                ("$expr", value) => self.expression(value),
                // Refused: there is no JavaScript engine to parse it for.
                ("$where", _) => self.unparsed = true,
                // `{$expr: {$lt: [{$rand: {}}, <rate>]}}`
                ("$sampleRate", _) => {
                    self.operator("$lt");
                    self.operator("$rand");
                }
                _ => {}
            }
        }
    }

    /// What a query asks of one field.
    fn predicate(&mut self, value: &Bson) {
        match value {
            Bson::RegularExpression(_) => {
                self.query("$regex");
            }
            Bson::Document(d) if is_operators(d) => self.operators(d),
            _ => {
                self.query("$eq");
            }
        }
    }

    fn operators(&mut self, operators: &Document) {
        for (name, value) in operators {
            if !self.query(name) {
                // What only qualifies another operator, and the old name of
                // `$geoWithin`, which mongod counts nowhere.
                self.unparsed |= !matches!(
                    name.as_str(),
                    "$options" | "$maxDistance" | "$minDistance" | "$within" | "$uniqueDocs"
                );
                continue;
            }
            match (name.as_str(), value) {
                ("$not", value) => self.predicate(value),
                ("$elemMatch", Bson::Document(d)) => self.element(d),
                ("$all", Bson::Array(items)) => {
                    for item in items.iter().filter_map(Bson::as_document) {
                        if let Ok(d) = item.get_document("$elemMatch") {
                            self.element(d);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// An `$elemMatch`, or a `$pull`: of values, or of documents.
    fn element(&mut self, d: &Document) {
        let logical = d
            .keys()
            .next()
            .is_some_and(|k| matches!(k.as_str(), "$and" | "$or" | "$nor" | "$expr"));
        if is_operators(d) && !logical {
            self.operators(d);
        } else {
            self.filter(d);
        }
    }

    fn pipeline(&mut self, stages: &[Bson]) {
        for stage in stages.iter().filter_map(Bson::as_document) {
            if let Some((name, spec)) = stage.iter().next() {
                self.stage(name);
                self.stage_spec(name, spec);
            }
        }
    }

    fn nested(&mut self, pipeline: Option<&Bson>) {
        if let Some(Bson::Array(stages)) = pipeline {
            self.pipeline(stages);
        }
    }

    /// The pipeline of a `$lookup` or a `$unionWith`, parsed with the stage
    /// and, unless that is itself parsed again, once more with the view it
    /// reads put in front (measured 8.2.11, 2027-01-02, over each nesting of
    /// the two and a `$facet` three deep: `$lookup` in `$lookup` counts the
    /// operators of the inner twice, and a third time for each document the
    /// outer joins, [`joined_again`]).
    fn joined(&mut self, pipeline: Option<&Bson>, held: bool) {
        let outside = (self.held, self.again);
        self.held = held;
        self.nested(pipeline);
        if !outside.1 {
            (self.held, self.again) = (true, true);
            self.nested(pipeline);
        }
        (self.held, self.again) = outside;
    }

    fn stage_spec(&mut self, name: &str, spec: &Bson) {
        match (name, spec) {
            ("$match", Bson::Document(filter)) => self.filter(filter),
            (
                "$project" | "$addFields" | "$set" | "$replaceRoot" | "$replaceWith" | "$redact"
                | "$documents",
                spec,
            ) => self.expression(spec),
            ("$score", Bson::Document(d)) => {
                if let Some(score) = d.get("score") {
                    self.expression(score);
                }
            }
            ("$group", Bson::Document(d)) => {
                for (field, value) in d {
                    if field == "_id" {
                        self.expression(value);
                    } else {
                        self.accumulators(value);
                    }
                }
            }
            ("$bucketAuto", Bson::Document(d)) => {
                if let Some(by) = d.get("groupBy") {
                    self.expression(by);
                }
                // Its default count of documents is no accumulator.
                if d.contains_key("output") {
                    self.output(d);
                }
            }
            ("$bucket", Bson::Document(d)) => self.bucket(d),
            ("$count", _) => self.group_accumulator("$sum"),
            ("$sortByCount", by) => {
                self.expression(by);
                self.group_accumulator("$sum");
            }
            ("$setWindowFields", Bson::Document(d)) => {
                if let Some(by) = d.get("partitionBy") {
                    self.expression(by);
                }
                let output = d.get_document("output").ok();
                for spec in output.into_iter().flatten().map(|(_, v)| v) {
                    for (function, value) in spec.as_document().into_iter().flatten() {
                        if function != "window" {
                            self.window_accumulator(function);
                            self.expression(value);
                        }
                    }
                }
            }
            ("$fill", Bson::Document(d)) => self.fill(d),
            ("$facet", Bson::Document(facets)) => {
                facets.iter().for_each(|(_, p)| self.nested(Some(p)));
            }
            ("$lookup", Bson::Document(d)) => {
                if let Some(vars) = d.get("let") {
                    self.expression(vars);
                }
                self.joined(d.get("pipeline"), false);
            }
            ("$graphLookup", Bson::Document(d)) => {
                if let Some(start) = d.get("startWith") {
                    self.expression(start);
                }
                if let Ok(filter) = d.get_document("restrictSearchWithMatch") {
                    self.filter(filter);
                }
            }
            ("$unionWith", Bson::Document(d)) => self.joined(d.get("pipeline"), true),
            ("$merge", Bson::Document(d)) => {
                if let Some(vars) = d.get("let") {
                    self.expression(vars);
                }
                self.nested(d.get("whenMatched"));
            }
            ("$geoNear", Bson::Document(d)) => {
                if let Ok(filter) = d.get_document("query") {
                    self.filter(filter);
                }
            }
            ("$rankFusion" | "$scoreFusion", Bson::Document(d)) => {
                let input = d.get_document("input").ok();
                let pipelines = input.and_then(|i| i.get_document("pipelines").ok());
                for (_, pipeline) in pipelines.into_iter().flatten() {
                    self.nested(Some(pipeline));
                }
            }
            _ => {}
        }
    }

    /// `{<accumulator>: <expression>}`
    fn accumulators(&mut self, value: &Bson) {
        for (name, value) in value.as_document().into_iter().flatten() {
            self.group_accumulator(name);
            self.expression(value);
        }
    }

    /// The accumulators of a `$bucket`, which counts documents by default.
    fn output(&mut self, spec: &Document) {
        match spec.get_document("output") {
            Ok(output) => output.iter().for_each(|(_, v)| self.accumulators(v)),
            Err(_) => self.group_accumulator("$sum"),
        }
    }

    /// A `$switch` of a branch a bucket, each `{$and: [{$gte: [<groupBy>,
    /// <from>]}, {$lt: [<groupBy>, <to>]}]}`.
    fn bucket(&mut self, spec: &Document) {
        self.operator("$switch");
        let boundaries = spec.get_array("boundaries").map_or(0, Vec::len);
        for _ in 1..boundaries {
            for name in ["$and", "$gte", "$lt"] {
                self.operator(name);
            }
            if let Some(by) = spec.get("groupBy") {
                self.expression(by);
                self.expression(by);
            }
        }
        self.output(spec);
    }

    /// `$setWindowFields` for the methods, `{$ifNull: [<field>, <value>]}`
    /// for the values.
    fn fill(&mut self, spec: &Document) {
        if let Some(by) = spec.get("partitionBy") {
            self.expression(by);
        }
        let output = spec.get_document("output").ok();
        for (_, how) in output.into_iter().flatten() {
            let Some(how) = how.as_document() else {
                continue;
            };
            match how.get_str("method") {
                Ok("locf") => self.window_accumulator("$locf"),
                Ok("linear") => self.window_accumulator("$linearFill"),
                _ => {}
            }
            if let Some(value) = how.get("value") {
                self.operator("$ifNull");
                self.expression(value);
            }
        }
    }
}

/// `{$gt: 1}` and the like, rather than a value: a document whose first field
/// names an operator (a DBRef's do not).
fn is_operators(d: &Document) -> bool {
    d.keys()
        .next()
        .is_some_and(|k| k.starts_with('$') && !matches!(k.as_str(), "$ref" | "$id" | "$db"))
}

/// A query was parsed: a `find`'s, or a validator.
pub(crate) fn filter(filter: &Document) {
    let mut found = Mentions::default();
    found.filter(filter);
    found.count();
}

thread_local! {
    static JOINS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Run `f`, an explained pipeline's one real run, counting what its joins
/// parse again.
pub(crate) fn counting_joins<T>(f: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            JOINS.with(|j| j.set(self.0));
        }
    }
    let _restore = Restore(JOINS.with(|j| j.replace(true)));
    f()
}

/// A `$lookup`'s pipeline was parsed for one more document, or an explained
/// `$unionWith`'s to be run.
pub(crate) fn joined_again(pipeline: &[Bson]) {
    let modelled = crate::explain::order::is_uncounted() && !JOINS.with(std::cell::Cell::get);
    if modelled || crate::foreign_reads::is_modelled() {
        return;
    }
    let mut found = Mentions {
        held: true,
        again: true,
        ..Mentions::default()
    };
    found.pipeline(pipeline);
    found.count();
}

/// Whether a collection's options are neither a view's nor a time-series
/// collection's, so that a pipeline over it runs as it is written.
pub(crate) fn is_plain(options: &Document) -> bool {
    !options.contains_key("viewOn") && crate::ts_buckets::Layout::of(options).is_none()
}

/// A pipeline over `db.coll` was parsed: that of an `aggregate`, or of what
/// another read of a view becomes.
pub(crate) fn aggregation(
    storage: Option<&dyn Storage>,
    db: &str,
    coll: Option<&str>,
    pipeline: &[Bson],
) {
    let mut found = Mentions::default();
    let source = storage.zip(coll).filter(|(storage, coll)| {
        storage
            .get_collection_options(db, coll)
            .is_ok_and(|options| !is_plain(&options))
    });
    let resolved = source.and_then(|(storage, coll)| {
        crate::aggregate::resolve_view(storage, db, coll, pipeline.to_vec()).ok()
    });
    let Some((base, whole)) = resolved else {
        found.pipeline(pipeline);
        return found.count();
    };
    found.pipeline(&whole);
    if storage.is_some_and(|s| crate::ts_store::layout_of(s, db, &base).is_some()) {
        // Parsed again over the buckets, where only the stages of the first
        // parse are counted.
        found.stage("$_internalUnpackBucket");
        let mut again = Mentions::default();
        again.pipeline(&whole);
        let stages = STAGE_COUNTS.as_ptr_range();
        again
            .found
            .retain(|c| !stages.contains(&std::ptr::from_ref::<AtomicI64>(c)));
        found.found.append(&mut again.found);
    }
    found.count();
}

/// An `update` command was read: the stages of its statements that are
/// pipelines count at once, whatever becomes of the statements. (Those of a
/// `findAndModify` or an `explain` do not.)
pub(crate) fn update_stages(statements: &[Bson]) {
    let mut found = Mentions::default();
    for statement in statements.iter().filter_map(Bson::as_document) {
        let stages = statement.get_array("u").into_iter().flatten();
        for stage in stages.filter_map(Bson::as_document) {
            if let Some(name) = stage.keys().next() {
                found.stage(name);
            }
        }
    }
    found.count();
}

/// A statement of an `update` or a `delete`, or a `findAndModify`, was
/// parsed: `update` is what it does to a document it finds, `plain` that it
/// has neither a hint nor a collation of its own.
pub(crate) fn write(query: &Document, update: Option<&Bson>, plain: bool) {
    let mut found = Mentions::default();
    if let Some(Bson::Array(stages)) = update {
        // Its query is not counted.
        for stage in stages.iter().filter_map(Bson::as_document) {
            if let Some((name, spec)) = stage.iter().next() {
                found.stage_spec(name, spec);
            }
        }
    } else if !(plain && by_id(query)) {
        found.filter(query);
        let pulls = update
            .and_then(Bson::as_document)
            .and_then(|u| u.get_document("$pull").ok());
        for pull in pulls
            .into_iter()
            .flatten()
            .filter_map(|(_, v)| v.as_document())
        {
            found.element(pull);
        }
    }
    found.count();
}

/// A time-series insert looked for a stored bucket to reopen, which on mongod
/// is an aggregation over the buckets: these are what one mentions (measured
/// 8.2.11, 2026-12-31).
pub(crate) fn bucket_search(meta: bool) {
    let mut found = Mentions::default();
    for stage in ["$match", "$set", "$match", "$unset", "$limit"] {
        found.stage(stage);
    }
    found.operator("$bsonSize");
    for name in [
        "$and", "$and", "$or", "$eq", "$exists", "$exists", "$gt", "$lt", "$lte",
    ] {
        found.query(name);
    }
    // The meta field's value, or that there is none.
    found.query(if meta { "$eq" } else { "$exists" });
    found.count();
}

/// `{_id: 1}` or `{_id: {$eq: 1}}`, which mongod runs without parsing.
fn by_id(query: &Document) -> bool {
    let mut fields = query.iter();
    let (Some((name, value)), None) = (fields.next(), fields.next()) else {
        return false;
    };
    name == "_id"
        && match value {
            Bson::RegularExpression(_) => false,
            Bson::Document(d) if is_operators(d) => d.len() == 1 && d.contains_key("$eq"),
            _ => true,
        }
}

fn section(names: &[&str], counts: &[AtomicI64]) -> Document {
    names
        .iter()
        .zip(counts)
        .map(|(name, n)| (name.to_string(), Bson::Int64(n.load(Relaxed))))
        .collect()
}

/// `metrics.aggStageCounters`
pub(crate) fn stages() -> Document {
    section(&STAGES, &STAGE_COUNTS)
}

/// `metrics.operatorCounters`
pub(crate) fn operators() -> Document {
    bson::doc! {
        "expressions": section(&EXPRESSIONS, &EXPRESSION_COUNTS),
        "groupAccumulators": section(&GROUP_ACCUMULATORS, &GROUP_COUNTS),
        "match": section(&MATCH, &MATCH_COUNTS),
        "windowAccumulators": section(&WINDOW_ACCUMULATORS, &WINDOW_COUNTS),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_names_are_sorted_for_the_search() {
        for names in [
            &STAGES[..],
            &EXPRESSIONS,
            &GROUP_ACCUMULATORS,
            &MATCH,
            &WINDOW_ACCUMULATORS,
        ] {
            assert!(names.windows(2).all(|w| w[0] < w[1]));
        }
    }

    #[test]
    fn a_query_that_does_not_parse_is_marked() {
        let read = |d: Document| {
            let mut found = Mentions::default();
            found.filter(&d);
            (found.found.len(), found.unparsed)
        };
        assert_eq!(
            read(bson::doc! {"x": {"$gt": 1, "$lt": 2}, "y": 1}),
            (3, false)
        );
        assert_eq!(
            read(bson::doc! {"x": {"$gt": 1}, "y": {"$nope": 1}}),
            (1, true)
        );
        assert_eq!(read(bson::doc! {"$nope": 1}), (0, true));
    }
}
