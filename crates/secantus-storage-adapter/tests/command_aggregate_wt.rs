//! Real-WiredTiger ports of the `aggregate` command unit tests. Source and
//! foreign collections are seeded with real `insert` commands; `$out` / `$merge`
//! targets are verified by reading the destination back through `find`.

mod common;

use bson::{doc, Bson, Document};
use common::with_wt;
use secantus_commands::{dispatch, CommandContext};

fn first_batch(reply: &Document) -> Vec<Bson> {
    reply
        .get_document("cursor")
        .unwrap()
        .get_array("firstBatch")
        .unwrap()
        .clone()
}

fn docs_of(reply: &Document) -> Vec<Document> {
    first_batch(reply)
        .iter()
        .map(|b| b.as_document().unwrap().clone())
        .collect()
}

fn seed(c: &mut CommandContext, coll: &str, docs: Vec<Document>) {
    dispatch(
        &doc! {"insert": coll, "documents": docs.into_iter().map(Bson::Document).collect::<Vec<_>>()},
        c,
    );
}

/// The cursor batch as decoded docs. A streamed read (a no-projection `find`,
/// an `aggregate` whose pipeline streams) hands its batch to the server as
/// pre-encoded blobs via `ctx.pending_batch` (the raw-BSON reply fast path)
/// rather than a `firstBatch` array in the reply document; other replies
/// still carry `firstBatch` inline. Read whichever the handler produced.
fn batch_docs(reply: &Document, c: &CommandContext) -> Vec<Document> {
    match &c.pending_batch {
        Some(pb) => pb
            .batch
            .iter()
            .map(|b| Document::from_reader(&mut &b[..]).unwrap())
            .collect(),
        None => docs_of(reply),
    }
}

/// All docs in `coll`, read back through a real `find`.
fn read_all(c: &mut CommandContext, coll: &str) -> Vec<Document> {
    let reply = dispatch(&doc! {"find": coll}, c);
    batch_docs(&reply, c)
}

#[test]
fn aggregate_match_then_count() {
    with_wt(|c| {
        seed(
            c,
            "c",
            vec![
                doc! {"_id": 1, "x": 1},
                doc! {"_id": 2, "x": 2},
                doc! {"_id": 3, "x": 1},
            ],
        );
        let reply = dispatch(
            &doc! {"aggregate": "c", "pipeline": [{"$match": {"x": 1}}, {"$count": "n"}], "cursor": {}},
            c,
        );
        let fb = first_batch(&reply);
        assert_eq!(fb.len(), 1);
        assert_eq!(fb[0].as_document().unwrap().get_i32("n").unwrap(), 2);
        assert_eq!(
            reply.get_document("cursor").unwrap().get_str("ns").unwrap(),
            "t.c"
        );
    });
}

#[test]
fn aggregate_group_sum() {
    with_wt(|c| {
        seed(
            c,
            "c",
            vec![
                doc! {"_id": 1, "v": 10},
                doc! {"_id": 2, "v": 20},
                doc! {"_id": 3, "v": 30},
            ],
        );
        let reply = dispatch(
            &doc! {"aggregate": "c", "pipeline": [
                {"$group": {"_id": Bson::Null, "total": {"$sum": "$v"}}}
            ], "cursor": {}},
            c,
        );
        let fb = first_batch(&reply);
        assert_eq!(fb.len(), 1);
        assert_eq!(fb[0].as_document().unwrap().get_i32("total").unwrap(), 60);
    });
}

#[test]
fn aggregate_sort_then_limit() {
    with_wt(|c| {
        seed(c, "c", (1..=4).map(|i| doc! {"_id": i}).collect());
        let reply = dispatch(
            &doc! {"aggregate": "c", "pipeline": [{"$sort": {"_id": -1}}, {"$limit": 2}], "cursor": {}},
            c,
        );
        let ids: Vec<i32> = batch_docs(&reply, c)
            .iter()
            .map(|d| d.get_i32("_id").unwrap())
            .collect();
        assert_eq!(ids, vec![4, 3]);
    });
}

#[test]
fn aggregate_unrecognized_stage_is_location_40324() {
    with_wt(|c| {
        seed(c, "c", vec![doc! {"_id": 1}]);
        let reply = dispatch(
            &doc! {"aggregate": "c", "pipeline": [{"$notARealStage": {}}], "cursor": {}},
            c,
        );
        // An unrecognized stage name is validated up-front as Location40324
        // ("Unrecognized pipeline stage name"), matching mongod / the Python server.
        assert_eq!(reply.get_i32("code").unwrap(), 40324);
        assert_eq!(reply.get_str("codeName").unwrap(), "Location40324");
    });
}

#[test]
fn aggregate_list_local_sessions_source_stage() {
    with_wt(|c| {
        // The stage lists the sessions commands have come in, which is how
        // a driver's test finds one row; before any, there is none.
        c.server_params = Some(std::sync::Arc::new(
            secantus_commands::params::ServerParams::new(),
        ));
        let pipeline = vec![
            doc! {"$listLocalSessions": {}},
            doc! {"$limit": 1},
            doc! {"$addFields": {"dummy": "dummy field"}},
            doc! {"$project": {"_id": 0, "dummy": 1}},
        ];
        let bare = dispatch(
            &doc! {"aggregate": 1, "pipeline": pipeline.clone(), "cursor": {}},
            c,
        );
        assert_eq!(first_batch(&bare).len(), 0);
        let lsid = doc! {"id": bson::Binary {
            subtype: bson::spec::BinarySubtype::Uuid,
            bytes: vec![7; 16],
        }};
        let reply = dispatch(
            &doc! {"aggregate": 1, "pipeline": pipeline, "cursor": {}, "lsid": lsid},
            c,
        );
        let fb = first_batch(&reply);
        assert_eq!(fb.len(), 1);
        assert_eq!(
            fb[0].as_document().unwrap().get_str("dummy").unwrap(),
            "dummy field"
        );
    });
}

#[test]
fn aggregate_current_op_synthetic_shape() {
    with_wt(|c| {
        // `$currentOp` runs against `admin` and nowhere else (mongod 8.2.11).
        c.db_name = "admin".to_string();
        let reply = dispatch(
            &doc! {"aggregate": 1, "pipeline": [{"$currentOp": {}}], "cursor": {}},
            c,
        );
        let fb = first_batch(&reply);
        assert_eq!(fb.len(), 1);
        let row = fb[0].as_document().unwrap();
        assert_eq!(row.get_str("type").unwrap(), "op");
        assert_eq!(row.get_str("op").unwrap(), "command");
        let cmd = row.get_document("command").unwrap();
        assert!(cmd.contains_key("aggregate"));
        assert_eq!(cmd.get_str("$db").unwrap(), "admin");
    });
}

#[test]
fn geo_near_sorts_by_distance_and_attaches_field() {
    with_wt(|c| {
        seed(
            c,
            "c",
            vec![
                doc! {"_id": 1, "loc": [0.0, 0.0]},
                doc! {"_id": 2, "loc": [3.0, 4.0]},
                doc! {"_id": 3, "loc": [1.0, 0.0]},
            ],
        );
        // A legacy `near` reads a `2d` index: without one mongod refuses the
        // stage (291).
        dispatch(
            &doc! {"createIndexes": "c", "indexes": [{"key": {"loc": "2d"}, "name": "loc_2d"}]},
            c,
        );
        let reply = dispatch(
            &doc! {"aggregate": "c", "pipeline": [
                {"$geoNear": {"near": [0.0, 0.0], "key": "loc", "distanceField": "d"}}
            ], "cursor": {}},
            c,
        );
        let out = batch_docs(&reply, c);
        let ids: Vec<i32> = out.iter().map(|d| d.get_i32("_id").unwrap()).collect();
        assert_eq!(ids, vec![1, 3, 2]);
        let dists: Vec<f64> = out.iter().map(|d| d.get_f64("d").unwrap()).collect();
        assert_eq!(dists, vec![0.0, 1.0, 5.0]);
    });
}

#[test]
fn geo_near_max_distance_and_multiplier() {
    with_wt(|c| {
        seed(
            c,
            "c",
            vec![
                doc! {"_id": 1, "loc": [0.0, 0.0]},
                doc! {"_id": 2, "loc": [3.0, 4.0]},
            ],
        );
        dispatch(
            &doc! {"createIndexes": "c", "indexes": [{"key": {"loc": "2d"}, "name": "loc_2d"}]},
            c,
        );
        let reply = dispatch(
            &doc! {"aggregate": "c", "pipeline": [
                {"$geoNear": {"near": [0.0, 0.0], "key": "loc", "distanceField": "d",
                              "maxDistance": 2.0, "distanceMultiplier": 10.0}}
            ], "cursor": {}},
            c,
        );
        let out = batch_docs(&reply, c);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].get_i32("_id").unwrap(), 1);
        assert_eq!(out[0].get_f64("d").unwrap(), 0.0);
    });
}

#[test]
fn aggregate_changestream_standalone_rejected() {
    with_wt(|c| {
        // replica_set_name is None ⇒ standalone.
        let reply = dispatch(
            &doc! {"aggregate": "c", "pipeline": [{"$changeStream": {}}], "cursor": {}},
            c,
        );
        assert_eq!(reply.get_i32("code").unwrap(), 40573);
        assert_eq!(reply.get_str("codeName").unwrap(), "IllegalOperation");
    });
}

#[test]
fn change_stream_invalid_match_errors_at_open() {
    with_wt(|c| {
        // Change streams require a replica-set persona.
        c.replica_set_name = Some("secantus".into());
        // Unknown operator in $match → error at aggregate (.begin()) time, not
        // lazily at the first getMore (mongo-cxx-driver invalid-pipeline test).
        let r = dispatch(
            &doc! {"aggregate": "c", "pipeline": [
                {"$changeStream": {}}, {"$match": {"$foo": -1}}
            ], "cursor": {}},
            c,
        );
        assert_eq!(r.get_f64("ok").unwrap(), 0.0);
        assert_eq!(r.get_i32("code").unwrap(), 2);
        // A valid $match opens the stream fine (live cursor returned).
        let r = dispatch(
            &doc! {"aggregate": "c", "pipeline": [
                {"$changeStream": {}}, {"$match": {"operationType": "insert"}}
            ], "cursor": {}},
            c,
        );
        assert_eq!(r.get_f64("ok").unwrap(), 1.0);
        assert!(r.get_document("cursor").is_ok());
    });
}

#[test]
fn lookup_simple_form_joins_foreign_docs() {
    with_wt(|c| {
        seed(
            c,
            "c",
            vec![doc! {"_id": 1, "k": 10}, doc! {"_id": 2, "k": 20}],
        );
        seed(
            c,
            "o",
            vec![
                doc! {"_id": 100, "fk": 10, "v": "a"},
                doc! {"_id": 101, "fk": 10, "v": "b"},
                doc! {"_id": 102, "fk": 20, "v": "c"},
            ],
        );
        // The `$sort` runs ahead of the `$lookup` (RM-827), whose sorted
        // front sends its batch as raw BSON: read it back as the wire does.
        let reply = common::dispatch_full(
            &doc! {"aggregate": "c", "pipeline": [
                {"$lookup": {"from": "o", "localField": "k", "foreignField": "fk", "as": "j"}},
                {"$sort": {"_id": 1}}
            ], "cursor": {}},
            c,
        );
        let out = docs_of(&reply);
        assert_eq!(out[0].get_array("j").unwrap().len(), 2);
        assert_eq!(out[1].get_array("j").unwrap().len(), 1);
        assert_eq!(
            out[1].get_array("j").unwrap()[0]
                .as_document()
                .unwrap()
                .get_str("v")
                .unwrap(),
            "c"
        );
    });
}

#[test]
fn lookup_pipeline_form_with_let_binding() {
    with_wt(|c| {
        seed(c, "c", vec![doc! {"_id": 1, "k": 5}]);
        seed(
            c,
            "o",
            vec![doc! {"_id": 1, "n": 3}, doc! {"_id": 2, "n": 9}],
        );
        let reply = dispatch(
            &doc! {"aggregate": "c", "pipeline": [
                {"$lookup": {
                    "from": "o",
                    "let": {"kk": "$k"},
                    "pipeline": [{"$match": {"$expr": {"$gt": ["$n", "$$kk"]}}}],
                    "as": "j"
                }}
            ], "cursor": {}},
            c,
        );
        let out = batch_docs(&reply, c);
        let j = out[0].get_array("j").unwrap();
        assert_eq!(j.len(), 1);
        assert_eq!(j[0].as_document().unwrap().get_i32("n").unwrap(), 9);
    });
}

#[test]
fn sample_returns_requested_size_subset() {
    with_wt(|c| {
        seed(c, "c", (0..10).map(|i| doc! {"_id": i}).collect());
        let reply = dispatch(
            &doc! {"aggregate": "c", "pipeline": [{"$sample": {"size": 3}}], "cursor": {}},
            c,
        );
        let out = docs_of(&reply);
        assert_eq!(out.len(), 3);
        let mut ids: Vec<i32> = out.iter().map(|d| d.get_i32("_id").unwrap()).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), 3);
    });
}

#[test]
fn sample_size_ge_len_returns_all() {
    with_wt(|c| {
        seed(c, "c", vec![doc! {"_id": 1}, doc! {"_id": 2}]);
        let reply = dispatch(
            &doc! {"aggregate": "c", "pipeline": [{"$sample": {"size": 50}}], "cursor": {}},
            c,
        );
        assert_eq!(docs_of(&reply).len(), 2);
    });
}

#[test]
fn coll_stats_reports_count_and_index_sizes() {
    with_wt(|c| {
        seed(
            c,
            "c",
            vec![doc! {"_id": 1}, doc! {"_id": 2}, doc! {"_id": 3}],
        );
        let reply = dispatch(
            &doc! {"aggregate": "c", "pipeline": [{"$collStats": {"storageStats": {}, "count": {}}}], "cursor": {}},
            c,
        );
        let out = docs_of(&reply);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].get_str("ns").unwrap(), "t.c");
        let ss = out[0].get_document("storageStats").unwrap();
        // Counts are int32 until they need more, as mongod sends them.
        assert_eq!(ss.get_i32("count").unwrap(), 3);
        assert_eq!(ss.get_i32("nindexes").unwrap(), 1);
        assert!(ss.get_document("indexSizes").unwrap().contains_key("_id_"));
        assert_eq!(out[0].get_i32("count").unwrap(), 3);
    });
}

/// The oplog has no catalog entry, but `$collStats` answers it as mongod
/// 8.2.11 does any capped collection: its entries counted and sized, with
/// `capped`, `max` and `maxSize` (RM-419: it was NamespaceNotFound, and
/// `collStats` sized it 0).
#[test]
fn coll_stats_answers_the_oplog() {
    with_wt(|c| {
        seed(c, "c", vec![doc! {"_id": 1}, doc! {"_id": 2}]);
        c.db_name = "local".into();
        let reply = dispatch(
            &doc! {"aggregate": "oplog.rs", "pipeline": [{"$collStats": {"storageStats": {}, "count": {}}}], "cursor": {}},
            c,
        );
        let out = docs_of(&reply);
        assert_eq!(out.len(), 1, "{reply:?}");
        assert_eq!(out[0].get_str("ns").unwrap(), "local.oplog.rs");
        let ss = out[0].get_document("storageStats").unwrap();
        assert!(ss.get_i32("count").unwrap() >= 2, "{ss:?}");
        assert!(ss.get_i32("size").unwrap() > 0, "{ss:?}");
        assert_eq!(ss.get_bool("capped"), Ok(true));
        assert_eq!(ss.get_i32("max"), Ok(0));
        assert!(ss.contains_key("maxSize"), "{ss:?}");
        let stats = dispatch(&doc! {"collStats": "oplog.rs"}, c);
        assert_eq!(stats.get_bool("capped"), Ok(true), "{stats:?}");
        assert_eq!(stats.get_i32("size"), ss.get_i32("size"));
    });
}

#[test]
fn index_stats_one_doc_per_index() {
    with_wt(|c| {
        seed(c, "c", vec![doc! {"_id": 1}]);
        dispatch(
            &doc! {"createIndexes": "c", "indexes": [{"key": {"x": 1}, "name": "x_1"}]},
            c,
        );
        let reply = dispatch(
            &doc! {"aggregate": "c", "pipeline": [{"$indexStats": {}}], "cursor": {}},
            c,
        );
        let out = docs_of(&reply);
        assert_eq!(out.len(), 2);
        let names: Vec<&str> = out.iter().map(|d| d.get_str("name").unwrap()).collect();
        assert!(names.contains(&"_id_") && names.contains(&"x_1"));
    });
}

#[test]
fn out_replaces_target_collection() {
    with_wt(|c| {
        seed(
            c,
            "c",
            vec![doc! {"_id": 1, "v": 1}, doc! {"_id": 2, "v": 2}],
        );
        // Pre-existing junk in the target must be wiped by $out.
        seed(c, "dst", vec![doc! {"_id": 99, "stale": true}]);
        let reply = dispatch(
            &doc! {"aggregate": "c", "pipeline": [{"$out": "dst"}], "cursor": {}},
            c,
        );
        assert_eq!(docs_of(&reply).len(), 0, "$out emits nothing downstream");
        let mut ids: Vec<i32> = read_all(c, "dst")
            .iter()
            .map(|d| d.get_i32("_id").unwrap())
            .collect();
        ids.sort();
        assert_eq!(ids, vec![1, 2]);
    });
}

#[test]
fn out_or_merge_not_last_stage_is_rejected() {
    with_wt(|c| {
        seed(c, "c", vec![doc! {"_id": 1}]);
        // $out before the end → Location40601, nothing written.
        let r = dispatch(
            &doc! {"aggregate": "c", "pipeline": [{"$out": "dst"}, {"$match": {}}], "cursor": {}},
            c,
        );
        assert_eq!(r.get_f64("ok").unwrap(), 0.0);
        assert_eq!(r.get_i32("code").unwrap(), 40601);
        assert_eq!(r.get_str("codeName").unwrap(), "Location40601");
        // $merge non-terminal too.
        let r = dispatch(
            &doc! {"aggregate": "c", "pipeline": [{"$merge": {"into": "dst"}}, {"$limit": 1}], "cursor": {}},
            c,
        );
        assert_eq!(r.get_i32("code").unwrap(), 40601);
        // Target was never created (rejected before executing any stage).
        assert!(read_all(c, "dst").is_empty());
    });
}

#[test]
fn out_enforces_target_validator_unless_bypassed() {
    with_wt(|c| {
        seed(c, "c", vec![doc! {"_id": 1, "n": 5}]);
        dispatch(&doc! {"create": "dst", "validator": {"n": {"$gt": 100}}}, c);

        // n=5 fails the validator → 121.
        let reply = dispatch(
            &doc! {"aggregate": "c", "pipeline": [{"$out": "dst"}], "cursor": {}},
            c,
        );
        assert_eq!(reply.get_f64("ok").unwrap(), 0.0);
        assert_eq!(reply.get_i32("code").unwrap(), 121);
        assert_eq!(
            reply.get_str("codeName").unwrap(),
            "DocumentValidationFailure"
        );

        // bypassDocumentValidation: true → the write goes through.
        let reply = dispatch(
            &doc! {"aggregate": "c", "pipeline": [{"$out": "dst"}],
            "bypassDocumentValidation": true, "cursor": {}},
            c,
        );
        assert_eq!(reply.get_f64("ok").unwrap(), 1.0);
        assert_eq!(read_all(c, "dst").len(), 1);
    });
}

#[test]
fn merge_sets_each_field_whole_and_inserts_unmatched() {
    with_wt(|c| {
        seed(
            c,
            "c",
            vec![
                doc! {"_id": 1, "a": {"x": 1}, "new": "f"},
                doc! {"_id": 2, "fresh": true},
            ],
        );
        seed(c, "dst", vec![doc! {"_id": 1, "a": {"y": 2}, "keep": "g"}]);
        let reply = dispatch(
            &doc! {"aggregate": "c", "pipeline": [{"$merge": {"into": "dst"}}], "cursor": {}},
            c,
        );
        assert_eq!(docs_of(&reply).len(), 0);
        let dst = read_all(c, "dst");
        let merged = dst.iter().find(|d| d.get_i32("_id") == Ok(1)).unwrap();
        // Each top-level field is set whole, as mongod's `$set` of the
        // document does (8.2.11): `a` is the new `a`, not the two merged.
        // This asserted the opposite, from the Python server's behaviour.
        assert_eq!(merged.get_document("a").unwrap(), &doc! {"x": 1});
        assert_eq!(merged.get_str("keep").unwrap(), "g");
        assert_eq!(merged.get_str("new").unwrap(), "f");
        assert!(
            dst.iter().any(|d| d.get_i32("_id") == Ok(2)),
            "unmatched inserted"
        );
    });
}

#[test]
fn merge_keep_existing_skips_matched() {
    with_wt(|c| {
        seed(c, "c", vec![doc! {"_id": 1, "v": "new"}]);
        seed(c, "dst", vec![doc! {"_id": 1, "v": "old"}]);
        dispatch(
            &doc! {"aggregate": "c", "pipeline": [
                {"$merge": {"into": "dst", "whenMatched": "keepExisting"}}
            ], "cursor": {}},
            c,
        );
        let dst = read_all(c, "dst");
        assert_eq!(dst[0].get_str("v").unwrap(), "old");
    });
}

#[test]
fn aggregate_explain_option_returns_plan_without_running() {
    // The inline `explain: true` aggregate flag (mongo-php-library
    // AggregateFunctionalTest::testExplainOption*) returns the plan instead of a
    // cursor and must NOT execute a write stage.
    with_wt(|c| {
        seed(
            c,
            "c",
            vec![doc! {"_id": 1}, doc! {"_id": 2}, doc! {"_id": 3}],
        );
        let r = dispatch(
            &doc! {"aggregate": "c", "pipeline": [{"$match": {"_id": {"$ne": 2}}}], "explain": true},
            c,
        );
        assert_eq!(r.get_f64("ok").unwrap(), 1.0);
        // The planner takes a lone `$match` whole: one plan, no stages (8.2.11).
        assert!(r.get("stages").is_none(), "{r}");
        assert!(r.get_document("queryPlanner").is_ok());

        // $out as the final stage with explain:true returns stages and is a dry
        // run — the target collection is never written.
        let r = dispatch(
            &doc! {"aggregate": "c", "pipeline": [
                {"$match": {"_id": {"$ne": 2}}}, {"$out": "c.output"}
            ], "explain": true},
            c,
        );
        assert_eq!(r.get_f64("ok").unwrap(), 1.0);
        assert!(r.get_array("stages").is_ok());
        assert!(
            read_all(c, "c.output").is_empty(),
            "$out not executed under explain"
        );
    });
}

#[test]
fn bucket_auto_chunks_by_count() {
    // php-lib Builder{Collection,Database}FunctionalTest::testAggregate.
    //
    // This asserted "pure count-chunking (Python parity): 3 docs / 2 buckets ->
    // chunks of 1 then 2", and both halves were wrong. mongod never splits
    // EQUAL values across buckets, and it gives the remainder to the EARLIER
    // bucket (measured 8.2.11, 2026-09-09):
    //
    //     x: [10, 10, 10], buckets 2 -> ONE bucket of 3
    //     x: [1, 2, 3],    buckets 2 -> counts 2 then 1
    //
    // The citation is the tell: "Python parity" describes the other engine, not
    // the server this project imitates, and the other engine was wrong too.
    with_wt(|c| {
        // Three identical values collapse into ONE bucket.
        seed(c, "c", vec![doc! {"x": 10}, doc! {"x": 10}, doc! {"x": 10}]);
        let r = dispatch(
            &doc! {"aggregate": "c", "pipeline": [
                {"$bucketAuto": {"groupBy": "$x", "buckets": 2}}
            ], "cursor": {}},
            c,
        );
        assert_eq!(r.get_f64("ok").unwrap(), 1.0);
        let out = docs_of(&r);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].get_i32("count").unwrap(), 3);

        // Database variant: $documents source + $bucketAuto over distinct values.
        let r = dispatch(
            &doc! {"aggregate": 1, "pipeline": [
                {"$documents": [{"x": 1}, {"x": 2}, {"x": 3}]},
                {"$bucketAuto": {"groupBy": "$x", "buckets": 2}}
            ], "cursor": {}},
            c,
        );
        let out = docs_of(&r);
        assert_eq!(out.len(), 2);
        // The remainder goes to the EARLIER bucket: 2 then 1, not 1 then 2.
        assert_eq!(out[0].get_i32("count").unwrap(), 2);
        assert_eq!(out[1].get_i32("count").unwrap(), 1);
        assert_eq!(
            out[0].get_document("_id").unwrap().get_i32("min").unwrap(),
            1
        );
        // `max` is the first value of the NEXT bucket.
        assert_eq!(
            out[0].get_document("_id").unwrap().get_i32("max").unwrap(),
            3
        );
    });
}

#[test]
fn fill_locf_over_sorted_docs() {
    // $fill locf carries the last observed value forward over the sorted docs.
    with_wt(|c| {
        seed(
            c,
            "c",
            vec![
                doc! {"_id": 1, "t": 1, "v": 10},
                doc! {"_id": 2, "t": 2},
                doc! {"_id": 3, "t": 3, "v": 30},
                doc! {"_id": 4, "t": 4},
            ],
        );
        let r = dispatch(
            &doc! {"aggregate": "c", "pipeline": [
                {"$fill": {"sortBy": {"t": 1}, "output": {"v": {"method": "locf"}}}}
            ], "cursor": {}},
            c,
        );
        let vs: Vec<i32> = docs_of(&r)
            .iter()
            .map(|d| d.get_i32("v").unwrap())
            .collect();
        assert_eq!(vs, vec![10, 10, 30, 30], "{r:?}");
    });
}

#[test]
fn union_with_concatenates_collections() {
    // $unionWith appends docs from another collection (bare-name and
    // {coll, pipeline} forms), input docs first.
    with_wt(|c| {
        seed(
            c,
            "a",
            vec![doc! {"_id": 1, "src": "a"}, doc! {"_id": 2, "src": "a"}],
        );
        seed(
            c,
            "b",
            vec![doc! {"_id": 10, "n": 5}, doc! {"_id": 11, "n": 1}],
        );
        let ids = |r: &Document, c: &CommandContext| -> Vec<i32> {
            batch_docs(r, c)
                .iter()
                .map(|d| d.get_i32("_id").unwrap())
                .collect()
        };
        // Bare form: all of a, then all of b.
        let r = dispatch(
            &doc! {"aggregate": "a", "pipeline": [{"$unionWith": "b"}], "cursor": {}},
            c,
        );
        assert_eq!(ids(&r, c), vec![1, 2, 10, 11], "{r:?}");
        // {coll, pipeline} form: b filtered by a sub-pipeline.
        let r = dispatch(
            &doc! {"aggregate": "a", "pipeline": [
                {"$unionWith": {"coll": "b", "pipeline": [{"$match": {"n": {"$gt": 1}}}]}}
            ], "cursor": {}},
            c,
        );
        assert_eq!(ids(&r, c), vec![1, 2, 10], "filtered union {r:?}");
    });
}

#[test]
fn redact_prunes_and_descends() {
    // $redact with $$PRUNE/$$DESCEND prunes a high-level sub-doc, keeps the rest
    // (mongo-cxx-driver redact/aggregation).
    with_wt(|c| {
        seed(
            c,
            "c",
            vec![doc! {
                "_id": 1, "level": 1,
                "secret": {"level": 5, "data": "x"},
                "public": {"level": 1, "data": "y"},
            }],
        );
        let r = dispatch(
            &doc! {"aggregate": "c", "pipeline": [
                {"$redact": {"$cond": {
                    "if": {"$gt": ["$level", 3]},
                    "then": "$$PRUNE",
                    "else": "$$DESCEND"
                }}}
            ], "cursor": {}},
            c,
        );
        let out = batch_docs(&r, c);
        assert_eq!(out.len(), 1);
        // secret (level 5) pruned; public (level 1) kept; scalars retained.
        assert!(out[0].get("secret").is_none());
        assert!(out[0].get_document("public").is_ok());
        assert_eq!(out[0].get_i32("level").unwrap(), 1);
    });
}

#[test]
fn aggregate_batches_into_cursor() {
    with_wt(|c| {
        seed(c, "c", (0..5).map(|i| doc! {"_id": i}).collect());
        let reply = dispatch(
            &doc! {"aggregate": "c", "pipeline": [{"$sort": {"_id": 1}}], "cursor": {"batchSize": 2}},
            c,
        );
        let cursor = reply.get_document("cursor").unwrap();
        assert_eq!(batch_docs(&reply, c).len(), 2);
        assert_ne!(cursor.get_i64("id").unwrap(), 0, "remaining ⇒ live cursor");
    });
}

/// An unknown expression operator: mongod answers three different ways, and
/// which one depends on POSITION rather than on the stage alone.
///
/// Measured against mongod 8.2.11 (2026-09-17) --
/// `tools/probes/unknown_expression_errors.py`, 13 shapes, both servers now
/// 0 divergent. Before this, nine of them came back as the blanket
/// `2 BadValue "aggregation pipeline uses a stage or operator not supported by
/// the Rust server"`, which told the client the server could not do
/// `$addFields` when the operator inside it was the problem.
#[test]
fn unknown_expression_operator_code_depends_on_position() {
    with_wt(|c| {
        seed(c, "c", vec![doc! {"_id": 1, "a": 1}]);
        let agg = |c: &mut CommandContext, stage: Document| {
            dispatch(
                &doc! {"aggregate": "c", "pipeline": [stage], "cursor": {}},
                c,
            )
        };

        // TOP level of a `$project` field: the PROJECTION parser's own code and
        // wording -- "Unknown", operator UNQUOTED.
        let r = agg(c, doc! {"$project": {"n": {"$nosuch": 1}}});
        assert_eq!(r.get_i32("code").unwrap(), 31325);
        assert_eq!(r.get_str("codeName").unwrap(), "Location31325");
        assert_eq!(
            r.get_str("errmsg").unwrap(),
            "Invalid $project :: caused by :: Unknown expression $nosuch"
        );

        // One level DEEPER in the same stage: the generic expression parser,
        // so 168 and the operator QUOTED. This answered 31325 until the
        // top-level check stopped recursing.
        let r = agg(c, doc! {"$project": {"n": {"$add": [{"$nosuch": 1}, 1]}}});
        assert_eq!(r.get_i32("code").unwrap(), 168);
        assert_eq!(r.get_str("codeName").unwrap(), "InvalidPipelineOperator");
        assert_eq!(
            r.get_str("errmsg").unwrap(),
            "Invalid $project :: caused by :: Unrecognized expression '$nosuch'"
        );

        // `$addFields` / `$set` use 168 in BOTH positions, under their own
        // stage envelope.
        let r = agg(c, doc! {"$addFields": {"n": {"$nosuch": 1}}});
        assert_eq!(r.get_i32("code").unwrap(), 168);
        assert_eq!(
            r.get_str("errmsg").unwrap(),
            "Invalid $addFields :: caused by :: Unrecognized expression '$nosuch'"
        );

        // `$group` / `$replaceWith` / `$match`'s `$expr`: NO envelope at all.
        for stage in [
            doc! {"$group": {"_id": {"$nosuch": 1}}},
            doc! {"$replaceWith": {"$nosuch": 1}},
            doc! {"$match": {"$expr": {"$nosuch": 1}}},
        ] {
            let r = agg(c, stage);
            assert_eq!(r.get_i32("code").unwrap(), 168);
            assert_eq!(
                r.get_str("errmsg").unwrap(),
                "Unrecognized expression '$nosuch'"
            );
        }
    });
}

/// The unknown-operator check must not reject VALID pipelines, which is the
/// failure mode that matters here.
///
/// `$push` / `$addToSet` / `$count` / `$topN` are absent from `KNOWN_EXPR_OPS`
/// because they are ACCUMULATORS, not expressions -- legal in a `$group` output
/// field and unknown in a `$project`. Walking them would reject
/// `{$group: {_id: "$g", p: {$push: "$s"}}}`, the plainest valid pipeline there
/// is; the Python server did exactly that before its own check excluded them.
/// `$literal` is the other trap: its argument is data, so it is intercepted
/// before the operator dispatch it would otherwise be looked up in.
#[test]
fn accumulators_and_literal_are_not_unknown_expressions() {
    with_wt(|c| {
        seed(
            c,
            "c",
            vec![
                doc! {"_id": 1, "g": "a", "s": "x"},
                doc! {"_id": 2, "g": "a"},
            ],
        );
        for pipeline in [
            doc! {"$group": {"_id": "$g", "p": {"$push": "$s"}}},
            doc! {"$group": {"_id": "$g", "v": {"$addToSet": "$s"}}},
            doc! {"$group": {"_id": "$g", "n": {"$count": {}}}},
            doc! {"$project": {"n": {"$literal": 5}}},
        ] {
            let reply = dispatch(
                &doc! {"aggregate": "c", "pipeline": [pipeline.clone()], "cursor": {}},
                c,
            );
            assert_eq!(
                reply.get_f64("ok").unwrap(),
                1.0,
                "valid pipeline rejected: {pipeline:?} -> {reply:?}"
            );
        }
    });
}

/// Decoding only the fields a pipeline's leading stages read must not change
/// its answer. Each pipeline runs as written, and again behind an identity
/// `$replaceWith` that the field analysis does not look through, so the second
/// run decodes whole documents; the two must agree exactly.
#[test]
fn narrow_decode_ahead_of_a_group_or_count_changes_no_answer() {
    with_wt(|c| {
        let mut docs = Vec::new();
        for i in 0..60_i32 {
            let tags = match i % 6 {
                0 => Bson::Array(vec![]),
                1 => Bson::Null,
                2 => Bson::Int32(i % 4),
                3 => bson::bson!([{"x": [i % 3, 9]}, {"x": 1}, i % 5]),
                _ => bson::bson!([i % 3, (i + 1) % 3, "s"]),
            };
            let mut d = doc! {
                "_id": i, "wide": "w".repeat(64), "g": i % 4, "v": i * 2,
                "pos": {"keep": i}, "k": (i * 7) % 11, "e": {"f": i % 3},
                "active": i % 2 == 0,
            };
            if i % 9 != 0 {
                d.insert("tags", tags);
            }
            docs.push(d);
        }
        seed(c, "n", docs);
        let pipelines: Vec<Vec<Document>> = vec![
            vec![doc! {"$count": "n"}],
            vec![doc! {"$unwind": "$tags"}, doc! {"$count": "n"}],
            vec![
                doc! {"$unwind": "$tags"},
                doc! {"$group": {"_id": "$tags", "total": {"$sum": "$v"}, "n": {"$sum": 1}}},
                doc! {"$sort": {"total": -1, "_id": 1}},
            ],
            vec![
                doc! {"$unwind": {"path": "$tags", "preserveNullAndEmptyArrays": true,
                "includeArrayIndex": "pos.i"}},
                doc! {"$group": {"_id": "$pos.i", "keeps": {"$sum": "$pos.keep"},
                "first": {"$first": "$tags"}}},
                doc! {"$sort": {"_id": 1}},
            ],
            vec![
                doc! {"$unwind": "$tags"},
                doc! {"$unwind": "$tags.x"},
                doc! {"$sortByCount": "$tags.x"},
                doc! {"$sort": {"count": -1, "_id": 1}},
            ],
            vec![
                doc! {"$sort": {"k": -1, "_id": 1}},
                doc! {"$skip": 3},
                doc! {"$limit": 40},
                doc! {"$unwind": "$tags"},
                doc! {"$match": {"$or": [{"e.f": 1}, {"$expr": {"$gt": ["$v", "$k"]}}]}},
                doc! {"$group": {"_id": "$g", "last": {"$last": "$_id"}, "tags": {"$push": "$tags"}}},
                doc! {"$sort": {"_id": 1}},
            ],
            vec![
                doc! {"$unwind": "$tags"},
                doc! {"$match": {"active": true}},
                doc! {"$count": "n"},
            ],
        ];
        for pipeline in pipelines {
            let run = |c: &mut CommandContext, stages: Vec<Document>| {
                let reply = dispatch(
                    &doc! {"aggregate": "n", "pipeline": stages, "cursor": {"batchSize": 1000}},
                    c,
                );
                assert_eq!(reply.get_f64("ok").unwrap(), 1.0, "{reply}");
                docs_of(&reply)
            };
            let narrow = run(c, pipeline.clone());
            let mut whole_stages = vec![doc! {"$replaceWith": "$$ROOT"}];
            whole_stages.extend(pipeline.clone());
            let whole = run(c, whole_stages);
            assert!(!narrow.is_empty(), "{pipeline:?} returned nothing");
            assert_eq!(narrow, whole, "{pipeline:?}");
        }
    });
}

/// `$count` over no documents emits no document (mongod 8.2.11 answers `[]`).
/// It used to emit `{n: 0}`, which also put a phantom row in every
/// sub-pipeline that counted no match.
#[test]
fn count_over_no_input_emits_nothing() {
    with_wt(|c| {
        seed(c, "a", (0..3).map(|i| doc! {"_id": i, "g": i}).collect());
        seed(c, "b", (0..3).map(|i| doc! {"_id": i, "g": 1}).collect());
        let run = |c: &mut CommandContext, coll: &str, pipeline: Vec<Document>| {
            // The server sends each streamed batch with its reply.
            c.pending_batch = None;
            let reply = dispatch(
                &doc! {"aggregate": coll, "pipeline": pipeline, "cursor": {}},
                c,
            );
            assert_eq!(reply.get_f64("ok").unwrap(), 1.0, "{reply}");
            batch_docs(&reply, c)
        };
        assert!(run(
            c,
            "a",
            vec![doc! {"$match": {"_id": -1}}, doc! {"$count": "n"}]
        )
        .is_empty());
        assert!(run(c, "nosuch", vec![doc! {"$count": "n"}]).is_empty());
        assert_eq!(run(c, "a", vec![doc! {"$count": "n"}]), vec![doc! {"n": 3}]);
        let joined = run(
            c,
            "a",
            vec![
                doc! {"$lookup": {"from": "b", "localField": "g", "foreignField": "g",
                "pipeline": [{"$count": "n"}], "as": "m"}},
                doc! {"$sort": {"_id": 1}},
                doc! {"$project": {"_id": 0, "m": 1}},
            ],
        );
        assert_eq!(
            joined,
            vec![doc! {"m": []}, doc! {"m": [{"n": 3}]}, doc! {"m": []}]
        );
        let unioned = run(
            c,
            "a",
            vec![
                doc! {"$limit": 1},
                doc! {"$unionWith": {"coll": "b", "pipeline": [{"$match": {"g": 9}}, {"$count": "n"}]}},
            ],
        );
        assert_eq!(unioned, vec![doc! {"_id": 0, "g": 0}]);
        let faceted = run(
            c,
            "a",
            vec![doc! {"$facet": {"x": [{"$match": {"_id": -1}}, {"$count": "n"}]}}],
        );
        assert_eq!(faceted, vec![doc! {"x": []}]);
    });
}
