//! Change-stream watch handling — R3b for the Rust server.
//!
//! `aggregate` with a leading `$changeStream` stage opens a **tailable** cursor
//! over the oplog instead of running a pipeline. This module builds the watch
//! scope + projection options from the request, seeds the oplog position, and
//! registers a tailable cursor whose producer tails the oplog via the WT-free
//! [`Storage::change_stream_poll`](crate::storage::Storage::change_stream_poll)
//! seam (the projector itself lives in the WiredTiger-linked storage crate; the
//! command crate only sees event bytes).
//!
//! **R3b-a:** create the cursor (starting at the current oplog tail) and serve a
//! non-blocking tailable getMore. **R3b-b (this slice):** seed the position from
//! a resume point — resume tokens (`resumeAfter` / `startAfter`) and
//! `startAtOperationTime` — rejecting a resume point that has fallen off the back
//! of the oplog with `ChangeStreamHistoryLost` (286). The `awaitData` blocking
//! getMore and the empty-batch high-water-mark `postBatchResumeToken` live in
//! [`crate::cursors::get_more`]; the final `invalidate` event's cursor-close
//! semantics in [`crate::cursors::CursorRegistry::tailable_next_batch`].

use std::sync::Arc;

use bson::{doc, Bson, Document};
use secantus_core::resume_token::{self, Refused, Token};

use crate::argtypes::render_stage_value;
use crate::cursors::{CursorProducer, TailableOptions};
use crate::storage::{ChangeStreamOptions, ChangeStreamScope, Storage, StorageError};
use crate::util::as_i64;
use crate::{CommandContext, CommandError, HandlerResult, DEFAULT_BATCH_SIZE};

/// Aggregation stages a change-stream pipeline may contain after `$changeStream`
/// (mongod's allow-list). Anything else is rejected when the stream is opened.
const CHANGE_STREAM_PIPELINE_STAGES: &[&str] = &[
    "$addFields",
    "$set",
    "$project",
    "$replaceRoot",
    "$replaceWith",
    "$match",
    "$redact",
    "$unset",
    "$changeStreamSplitLargeEvent",
    "$score",
    secantus_core::aggregate::INHIBIT_OPTIMIZATION,
];

/// Stages mongod knows that are outside API version 1.
const KNOWN_STAGES: &[&str] = &[
    "$currentOp",
    "$listSampledQueries",
    "$queryStats",
    "$indexStats",
    "$listLocalSessions",
    "$listSessions",
    "$planCacheStats",
    "$sample",
    "$setWindowFields",
    "$densify",
    "$fill",
    "$documents",
    "$sortByCount",
    "$bucketAuto",
    "$searchMeta",
    "$search",
    "$vectorSearch",
    "$geoNear",
    "$graphLookup",
    "$unionWith",
    "$listSearchIndexes",
    "$querySettings",
    "$shardedDataDistribution",
    "$listCatalog",
    crate::cluster_catalog::STAGE,
];

/// The storage-backed producer stored in a change-stream cursor. Each `produce`
/// polls the oplog tail from the current position and advances it.
struct ChangeStreamProducer {
    storage: Arc<dyn Storage>,
    scope: ChangeStreamScope,
    opts: ChangeStreamOptions,
    position: i64,
    invalidated: bool,
    /// Max oplog rows scanned per poll — bounds a single getMore's work.
    limit: usize,
    /// User aggregation stages after `$changeStream` (e.g. `$project` / `$match`
    /// / `$addFields`), applied to each event before it reaches the client.
    pipeline: Vec<Bson>,
    /// `$changeStreamSplitLargeEvent` ends the pipeline: an event still too
    /// large after the other stages is sent in fragments.
    split: bool,
    /// Counts the events split.
    stats: Option<Arc<crate::topstats::TopStats>>,
    /// What ends the stream after the events before it: a stage that fails or
    /// changes the resume token (280), an event too large to send (10334).
    fatal_error: Option<CommandError>,
    /// The `_data` of the token the stream resumes from. mongod re-reads the
    /// token's own event and requires it to be the first the pipeline lets
    /// through; it is then not delivered. A stream on another namespace, or a
    /// pipeline that drops the event, cannot resume (280).
    expect_token: Option<String>,
    /// The resume token's own event was found, as the first one, and left out.
    matched_token: bool,
}

/// What mongod says when the token's event is not the first one seen:
/// `data` is the token of the event seen first.
fn resume_token_missing(data: &str) -> CommandError {
    CommandError::new(
        280,
        "ChangeStreamFatalError",
        format!(
            "Executor error during getMore :: caused by :: cannot resume stream; the resume \
             token was not found. {{_data: \"{data}\"}}"
        ),
    )
    .with_extra(doc! { "errorLabels": ["NonResumableChangeStreamError"] })
}

/// How many events, from this one, are fragments of one split event: its
/// `splitEvent.of` less those before it, or 1 for an event not split.
fn fragments_of(event: &[u8]) -> usize {
    let Ok(doc) = crate::bsondoc::from_bytes(event) else {
        return 1;
    };
    match doc.get_document("splitEvent") {
        Ok(se) => {
            let of = se.get_i32("of").unwrap_or(1);
            let at = se.get_i32("fragment").unwrap_or(1);
            usize::try_from(of - at + 1).unwrap_or(1).max(1)
        }
        Err(_) => 1,
    }
}

/// The `_data` of an encoded event's resume token.
fn token_data(event: &[u8]) -> Option<String> {
    let raw = bson::RawDocument::from_bytes(event).ok()?;
    let id = raw.get_document("_id").ok()?;
    id.get_str("_data").ok().map(str::to_string)
}

impl ChangeStreamProducer {
    /// Whether the token the stream resumed from was found, as mongod
    /// requires, and left out of the events.
    fn matched_token(&self) -> bool {
        self.matched_token
    }

    /// `events` as the pipeline passes them on, up to the first one it fails
    /// on, and that failure.
    fn passed(&self, events: Vec<Vec<u8>>) -> (Vec<Vec<u8>>, Option<CommandError>) {
        if self.pipeline.is_empty() && !self.split {
            return (events, None);
        }
        if let Ok(passed) = self.pass(&events) {
            return (passed, None);
        }
        // One event at a time, to send what comes before the failure.
        let mut passed = Vec::new();
        for event in events {
            match self.pass(std::slice::from_ref(&event)) {
                Ok(out) => passed.extend(out),
                Err(e) => return (passed, Some(e)),
            }
        }
        (passed, None)
    }

    fn pass(&self, events: &[Vec<u8>]) -> Result<Vec<Vec<u8>>, CommandError> {
        let internal = |e: String| during_get_more(1, &e);
        let decode = |e: &Vec<u8>| {
            secantus_core::bsondoc::from_bytes(e).map_err(|e| internal(e.to_string()))
        };
        let encode = |doc: &Document| {
            let mut bytes = Vec::new();
            crate::bsondoc::write(doc, &mut bytes).map_err(|e| internal(e.to_string()))?;
            Ok::<_, CommandError>(bytes)
        };
        let whole = if self.pipeline.is_empty() {
            events.to_vec()
        } else {
            let docs = events.iter().map(decode).collect::<Result<_, _>>()?;
            let docs = apply_event_pipeline(docs, &self.pipeline)?;
            docs.iter().map(encode).collect::<Result<_, _>>()?
        };
        if !self.split {
            return Ok(whole);
        }
        let mut out = Vec::with_capacity(whole.len());
        let mut splits = 0;
        for event in whole {
            // Its token is part of it, so this is under the limit with both.
            if event.len() <= crate::MAX_GETMORE_BATCH_BYTES / 2 {
                out.push(event);
                continue;
            }
            let fragments = self
                .storage
                .split_change_event(decode(&event)?)
                .map_err(storage_failure)?;
            splits += usize::from(fragments.len() > 1);
            for fragment in &fragments {
                out.push(encode(fragment)?);
            }
        }
        if let Some(stats) = &self.stats {
            for _ in 0..splits {
                stats.status.runs.split_event();
            }
        }
        Ok(out)
    }
}

/// An error a `getMore` meets as it runs the stream's pipeline.
fn during_get_more(code: i32, message: &str) -> CommandError {
    CommandError::new(
        code,
        crate::util::error_code_name(code),
        format!("Executor error during getMore :: caused by :: {message}"),
    )
}

/// The storage failed to read or to split the stream's events.
fn storage_failure(error: StorageError) -> CommandError {
    match error {
        StorageError::WriteError { code, errmsg, .. } | StorageError::Planner { code, errmsg } => {
            during_get_more(code, &errmsg)
        }
        StorageError::Internal(message) => during_get_more(1, &message),
        other => during_get_more(1, &format!("{other:?}")),
    }
}

impl ChangeStreamProducer {
    /// The events of one read of the oplog.
    fn poll(&mut self) -> Vec<Vec<u8>> {
        match self
            .storage
            .change_stream_poll(&self.scope, &self.opts, self.position, self.limit)
        {
            Ok(batch) => {
                self.position = batch.new_position;
                if batch.invalidated {
                    self.invalidated = true;
                }
                // A fatal projection error (e.g. fullDocument: required without
                // changeStreamPreAndPostImages) ends the stream with an ok: 0
                // reply at the next getMore.
                if let Some((code, msg)) = batch.fatal {
                    // Storage-side fatals are all missing-required-image, which
                    // mongod reports as 47 `NoMatchingDocument` with no error
                    // labels — a different condition, and a different code, from
                    // the 280 `ChangeStreamFatalError` raised below when a
                    // pipeline strips the resume token.
                    self.fatal_error = Some(CommandError::new(code, "NoMatchingDocument", msg));
                }
                let (mut events, failed) = self.passed(batch.events);
                if failed.is_some() {
                    self.fatal_error = failed;
                }
                if let Some(expected) = self.expect_token.clone() {
                    if let Some(first) = events.first() {
                        let found = token_data(first);
                        // A fragment's token names its place among the
                        // event's fragments: the stream resumes after it,
                        // so the fragments up to it go too (mongod 8.2).
                        let at = events
                            .iter()
                            .take(fragments_of(first))
                            .position(|e| token_data(e).as_deref() == Some(expected.as_str()));
                        if let Some(at) = at {
                            events.drain(..=at);
                            self.matched_token = true;
                        } else {
                            // mongod names the token of the event it found
                            // in its place (8.2.11), not the one asked for.
                            let shown = found.unwrap_or(expected);
                            self.fatal_error = Some(resume_token_missing(&shown));
                            events.clear();
                        }
                        self.expect_token = None;
                    }
                }
                let limit = crate::find::BSON_OBJ_MAX_INTERNAL_SIZE;
                if let Some(at) = events.iter().position(|e| e.len() > limit) {
                    self.fatal_error = Some(during_get_more(
                        10334,
                        &format!(
                            "Serializing Document failed :: caused by :: Size {} exceeds maximum \
                             {limit}",
                            events[at].len()
                        ),
                    ));
                    events.truncate(at);
                }
                if self.fatal_error.is_some() {
                    // The stream fails before it reaches the event that
                    // would have ended it.
                    self.invalidated = false;
                }
                events
            }
            // A write conflict passes, and an interrupted read is the
            // `getMore`'s to report: the next poll reads the same events.
            Err(StorageError::WriteConflict | StorageError::WriteError { code: 50, .. }) => {
                Vec::new()
            }
            Err(e) => {
                self.fatal_error = Some(storage_failure(e));
                Vec::new()
            }
        }
    }
}

impl CursorProducer for ChangeStreamProducer {
    fn produce(&mut self, want: usize) -> Vec<Vec<u8>> {
        // The end as it is now: writes that keep coming do not hold the batch.
        let end = self.storage.majority_tail_seq();
        let mut events = self.poll();
        let mut bytes: usize = events.iter().map(Vec::len).sum();
        let mut from = None;
        while events.len() < want
            && bytes < crate::MAX_GETMORE_BATCH_BYTES
            && self.position < end
            && from != Some(self.position)
            && !self.invalidated
            && self.fatal_error.is_none()
            && !crate::ops::current_killed()
        {
            from = Some(self.position);
            let more = self.poll();
            bytes += more.iter().map(Vec::len).sum::<usize>();
            events.extend(more);
        }
        events
    }

    fn position(&self) -> i64 {
        self.position
    }

    fn invalidated(&self) -> bool {
        self.invalidated
    }

    fn fatal_error(&self) -> Option<CommandError> {
        self.fatal_error.clone()
    }
}

/// Handle an `aggregate` whose first pipeline stage is `$changeStream`.
/// (The caller has already checked the replica-set persona / 40573 gate.)
pub fn open_change_stream(doc: &Document, ctx: &mut CommandContext) -> HandlerResult {
    // Change streams accept only the default / "majority" read concern; mongod
    // rejects an explicit "local" (or any other level) with InvalidOptions (72).
    if let Some(level) = doc
        .get("readConcern")
        .and_then(Bson::as_document)
        .and_then(|rc| rc.get_str("level").ok())
    {
        if level != "majority" {
            return Ok(CommandError::new(
                72,
                "InvalidOptions",
                format!(
                    "readConcern level '{level}' is not supported for change streams; \
                     only 'majority' (or the default) is allowed"
                ),
            )
            .into_reply());
        }
    }

    let storage = ctx
        .storage
        .as_ref()
        .ok_or_else(|| CommandError::new(1, "InternalError", "storage backend not configured"))?
        .clone();

    let cs_spec = match first_change_stream_value(doc) {
        Some(Bson::Document(d)) => d,
        Some(other) => {
            return Ok(CommandError::new(
                6188500,
                "Location6188500",
                format!(
                    "$changeStream must take a nested object but found: $changeStream: {}",
                    secantus_core::aggregate::render_value_compact(&other)
                ),
            )
            .into_reply())
        }
        None => Document::new(),
    };
    if let Some(problem) = spec_problem(&cs_spec) {
        return Ok(problem.into_reply());
    }
    let on_collection = doc.get("aggregate").and_then(Bson::as_str);
    if let Some(problem) = namespace_problem(&cs_spec, &ctx.db_name, on_collection) {
        return Ok(problem.into_reply());
    }

    // mongod filters the oplog by a regex built from the namespace it
    // watches, and PCRE2 refuses one whose bytes are not UTF-8: the stream is
    // 51091 with PCRE2's verdict (measured 8.2.11, 2026-10-27; RM-222).
    if let Some(problem) = namespace_regex_problem(&ctx.db_name, on_collection) {
        return Ok(problem.into_reply());
    }

    // Scope from the aggregate target + allChangesForCluster:
    //   coll.watch()   -> aggregate: "<coll>"            -> Coll
    //   db.watch()     -> aggregate: 1                   -> Db
    //   client.watch() -> aggregate: 1 + allChanges...   -> Cluster
    let scope = match doc.get("aggregate") {
        Some(Bson::String(coll)) => ChangeStreamScope::Coll {
            db: ctx.db_name.clone(),
            coll: coll.clone(),
        },
        Some(_) => {
            if cs_spec.get_bool("allChangesForCluster").unwrap_or(false) {
                ChangeStreamScope::Cluster
            } else {
                ChangeStreamScope::Db(ctx.db_name.clone())
            }
        }
        None => {
            return Err(CommandError::new(
                2,
                "BadValue",
                "$changeStream requires an aggregate target",
            ));
        }
    };

    let mut opts = ChangeStreamOptions {
        full_document: cs_spec
            .get_str("fullDocument")
            .unwrap_or("default")
            .to_string(),
        full_document_before_change: cs_spec
            .get_str("fullDocumentBeforeChange")
            .unwrap_or("off")
            .to_string(),
        show_expanded_events: cs_spec.get_bool("showExpandedEvents").unwrap_or(false),
        start_ts: match cs_spec.get("startAtOperationTime") {
            Some(Bson::Timestamp(ts)) => Some(*ts),
            _ => None,
        },
        resume_skip: None,
    };

    // Start position (events read are strictly after it). A position is an
    // oplog timestamp, so a resume token (mongod's own form, which ours is)
    // and `startAtOperationTime` name theirs directly:
    //   resumeAfter / startAfter -- the token's clusterTime: the entry is read
    //                               again, and the event the token names must
    //                               be the first one found (`expect_token`);
    //                               a high-water mark names no event, and an
    //                               invalidate's starts after its entry
    //   startAtOperationTime     -- the entries at or after the time
    //   neither                  -- the current oplog tail (fresh stream)
    // `resumeAfter` cannot point at an invalidate event's token -- the stream it
    // came from is over; mongod requires `startAfter` for that (InvalidResumeToken,
    // 260). `startAfter` with the same token is allowed.
    // The token's own checks come first, then the stream's of the token.
    let resume_token = cs_spec
        .get("resumeAfter")
        .or_else(|| cs_spec.get("startAfter"))
        .and_then(Bson::as_document);
    let tail = storage.oplog_tail_seq();
    // How the stream starts, for its first `postBatchResumeToken`.
    enum Start {
        Fresh,
        At(i64),
        Token(Document),
    }
    let mut start = Start::Fresh;
    let mut expect_token = None;
    let mut resumed_at = None;
    let position = if let Some(tok) = resume_token {
        // A token of an event this server never had, but one mongod reads, is
        // read as mongod reads it: from the token's time, where the token's
        // event must be the first found (8.2.11). None of this server's is, so
        // the first found fails the resume with 280, as on mongod; with none
        // yet, the stream waits for one.
        let token = usable_token(
            tok,
            matches!(scope, ChangeStreamScope::Coll { .. }),
            cs_spec.contains_key("resumeAfter"),
            pipeline_has_split_stage(doc),
        )?;
        let at = crate::storage::ts_position(token.time);
        resumed_at = Some(at);
        start = Start::Token(tok.clone());
        if token.from_invalidate {
            // The stream ended at the entry: it starts after it.
            opts.start_ts = Some(crate::storage::position_ts(at.saturating_add(1)));
            at.min(tail)
        } else {
            // Events are read from the token's time; an event of an earlier
            // time is none (the stream may be resumed from a time not
            // reached yet).
            opts.start_ts = Some(crate::storage::position_ts(at));
            if token.event {
                expect_token = tok.get_str("_data").ok().map(str::to_string);
                // An event inside an `applyOps` entry: the entry is read
                // again from its start and what precedes the token's event in
                // it is passed over.
                if token.position > 0 {
                    opts.resume_skip = Some((at, i64::from(token.position)));
                }
            }
            (at - 1).min(tail)
        }
    } else if let Some(Bson::Timestamp(ts)) = cs_spec.get("startAtOperationTime") {
        // The entries at or after the time, or the tail when there is none
        // yet; the poll leaves out anything before the time.
        let at = crate::storage::ts_position(*ts);
        start = Start::At(at);
        (at - 1).min(tail)
    } else {
        tail
    };

    // An explicit resume point that has already fallen off the back of the
    // oplog can't be honoured — mongod's ChangeStreamHistoryLost (286).
    if resume_token.is_some() {
        let floor = storage.oplog_floor_seq();
        if floor > 0 && position + 1 < floor {
            return Err(CommandError::new(
                286,
                "ChangeStreamHistoryLost",
                "Resume of change stream was not possible, as the resume point may \
                 no longer be in the oplog.",
            ));
        }
    }

    let ns = match doc.get("aggregate") {
        Some(Bson::String(c)) => format!("{}.{}", ctx.db_name, c),
        _ => format!("{}.$cmd.aggregate", ctx.db_name),
    };

    // User pipeline stages after `$changeStream` (e.g. `$project` / `$match`),
    // validated against the change-stream allow-list and applied to each event.
    let user_pipeline = extract_change_stream_pipeline(doc)?;

    // The open reply's firstBatch size (the rest is buffered for getMore).
    let batch_size = doc
        .get("cursor")
        .and_then(Bson::as_document)
        .and_then(|c| c.get("batchSize"))
        .and_then(as_i64)
        .unwrap_or(DEFAULT_BATCH_SIZE as i64)
        .max(0) as usize;

    if let (true, Some(stats)) = (opts.show_expanded_events, &ctx.top_stats) {
        stats.status.runs.expanded_stream();
    }
    let mut producer = Box::new(ChangeStreamProducer {
        storage: storage.clone(),
        scope,
        opts,
        position,
        invalidated: false,
        limit: 1000,
        pipeline: user_pipeline,
        split: pipeline_has_split_stage(doc),
        stats: ctx.top_stats.clone(),
        fatal_error: None,
        expect_token,
        matched_token: false,
    });

    // Poll once so events already available at the start position (the common
    // case when resuming past a token whose successors exist) ride the open
    // reply's firstBatch. pymongo's `_has_next()` only inspects the client-side
    // buffer, so an empty firstBatch on a resumed stream would be wrongly read as
    // "no changes"; mongod and the Python server populate it here too. The
    // producer advances its position past whatever it returns; the overflow
    // beyond `batchSize` is buffered for the first getMore.
    let start_position = producer.position();
    let mut initial = producer.produce(batch_size.max(1));
    let fits = crate::cursors::fitting(initial.iter().take(batch_size));
    let remainder = initial.split_off(fits);
    let first_batch_bytes = initial;
    let open_position = producer.position();
    // A resume whose token was not found fails the aggregate itself, under
    // its prefix; so does any other fatal the first batch reaches before it
    // is full (mongod 8.2.11: a missing `required` image fails the aggregate
    // with batchSize 2, and is left to the getMore with batchSize 1).
    if let Some(err) = producer.fatal_error() {
        let reached = remainder.is_empty() && first_batch_bytes.len() < batch_size;
        if err.code == 280 || reached {
            if let Some(stats) = &ctx.top_stats {
                stats.status.runs.stream_failed(&err);
            }
            let labelled = err.code == 280;
            let mut reply = CommandError::new(
                err.code,
                err.code_name.clone(),
                err.errmsg.replacen(
                    "Executor error during getMore :: caused by :: ",
                    &format!("Executor error during aggregate command on namespace: {ns} :: caused by :: "),
                    1,
                ),
            )
            .into_reply();
            if labelled {
                crate::transactions::add_label_first(&mut reply, "NonResumableChangeStreamError");
            }
            return Ok(reply);
        }
    }
    // Ended, unless the batch is full: a `getMore` sends what was held back
    // and finds the end.
    let invalidated = producer.invalidated();
    let invalidated_at_open =
        invalidated && remainder.is_empty() && first_batch_bytes.len() < batch_size;

    let hwm_token = |position| {
        let bytes = storage.high_water_mark_token(position);
        if bytes.is_empty() {
            None
        } else {
            secantus_core::bsondoc::from_bytes(bytes.as_slice())
                .ok()
                .map(Bson::Document)
        }
    };
    let matched_token = producer.matched_token();
    // Events held back for getMore (`batchSize` trimmed the poll) are NOT yet
    // delivered, so the token must not move past them.
    // Nor past the event the stream fails at, which the next getMore reports.
    // And a full batch stops at its last event, whatever was read after it.
    let held_back = !remainder.is_empty()
        || producer.fatal_error().is_some()
        || first_batch_bytes.len() == batch_size;
    let cursors = ctx.cursors()?;
    let cursor_id = if invalidated_at_open {
        0
    } else {
        cursors
            .register_tailable(
                &ns,
                producer,
                TailableOptions {
                    change_stream: true,
                    await_data: true,
                    no_cursor_timeout: false,
                    position_seq: open_position,
                    collection_uuid: None,
                    initial_remaining: remainder,
                    invalidated,
                },
            )
            .map_err(|e| {
                CommandError::new(
                    1,
                    "InternalError",
                    format!("cursor registration failed: {e:?}"),
                )
            })?
    };

    // firstBatch carries any events already pending at open (mongod returns an
    // empty firstBatch only when nothing was waiting); getMore drives the rest.
    let mut first_batch = Vec::with_capacity(first_batch_bytes.len());
    for bytes in first_batch_bytes {
        let d = secantus_core::bsondoc::from_bytes(bytes.as_slice())
            .map_err(|e| CommandError::new(1, "InternalError", e.to_string()))?;
        first_batch.push(Bson::Document(d));
    }
    let last_sent_id = match first_batch.last() {
        Some(Bson::Document(last)) => last.get("_id").cloned(),
        _ => None,
    };
    // mongod's order: the batch, its token, `invalidated` when the stream
    // ended in it, the id, the namespace.
    let mut cursor_doc = doc! { "firstBatch": Bson::Array(first_batch) };
    // `postBatchResumeToken` (measured 8.2.11). A resume from a token starts
    // at the entry it names and a high-water mark is read from its own time,
    // so a token is the one of the last entry read when that was an event:
    //   - events were sent and the last entry read was the last of them:
    //     that event's token; past it, a high-water mark at the last entry
    //     read (events at or after it are read again, and none of the stream
    //     is among them);
    //   - the token the stream resumed from, when its event is the last
    //     entry read;
    //   - nothing read: a new stream's mark is the next time (the entry read
    //     last is before the stream); a stream started at a time beyond the
    //     oplog's, that time; a resumed one, its token.
    // With events held back (`batchSize` trimmed the poll) the token must
    // not move past them: the last SENT event's, or where the stream began.
    // The post-poll mark pointed PAST the held-back events: a driver that
    // resumed after draining the first batch skipped them -- pymongo's "Test
    // consecutive resume" lost two of three inserts (2026-09-25).
    let start_pbrt = || match &start {
        Start::Fresh => hwm_token(start_position + 1),
        Start::At(at) => hwm_token(*at),
        Start::Token(tok) => Some(Bson::Document(tok.clone())),
    };
    let last_sent_at = last_sent_id
        .as_ref()
        .and_then(Bson::as_document)
        .and_then(resume_token::leading_time)
        .map(crate::storage::ts_position);
    let open_pbrt = if held_back {
        last_sent_id.or_else(start_pbrt)
    } else if last_sent_at.is_some_and(|at| at >= open_position) {
        last_sent_id
    } else if last_sent_at.is_none()
        && matched_token
        && resumed_at.is_some_and(|at| at == open_position)
    {
        match &start {
            Start::Token(tok) => Some(Bson::Document(tok.clone())),
            _ => None,
        }
    } else if open_position == start_position && last_sent_at.is_none() {
        // Nothing was read.
        start_pbrt()
    } else {
        hwm_token(open_position)
    };
    if let Some(tok) = open_pbrt {
        // A later empty batch moves the token only forward from this one.
        if cursor_id != 0 {
            cursors.remember_last_token(cursor_id, &tok);
        }
        cursor_doc.insert("postBatchResumeToken", tok);
    }
    if invalidated_at_open {
        cursor_doc.insert("invalidated", true);
    }
    cursor_doc.insert("id", Bson::Int64(cursor_id));
    cursor_doc.insert("ns", ns);
    Ok(doc! {
        "cursor": cursor_doc,
        "ok": 1.0,
    })
}

/// The `$changeStream` value of the first pipeline stage, whatever its type.
/// mongod's `regexEscapeNsForChangeStream`: a backslash before each regex
/// metacharacter.
fn regex_escape(name: &[u8], out: &mut Vec<u8>) {
    for b in name {
        if b"*+|()^?[]./\\$".contains(b) {
            out.push(b'\\');
        }
        out.push(*b);
    }
}

/// The refusal of a change stream on a database or collection whose name is
/// not UTF-8: mongod's namespace regex (`^<db>\.<coll>$` for a collection,
/// `^<db>\.` and more for a database) does not compile, and the error is
/// PCRE2's first fault in it.
fn namespace_regex_problem(db: &str, coll: Option<&str>) -> Option<CommandError> {
    let bytes = |s: &str| crate::bsondoc::key_bytes(s).map(|b| b.into_owned());
    let db_bytes = bytes(db)?;
    let mut pattern = b"^".to_vec();
    regex_escape(&db_bytes, &mut pattern);
    pattern.extend_from_slice(b"\\.");
    match coll {
        Some(c) => {
            regex_escape(&bytes(c)?, &mut pattern);
            pattern.push(b'$');
        }
        None => pattern.extend_from_slice(b"(?!(\\$|system\\.))"),
    }
    let fault = secantus_core::rawstr::pcre2_utf8_error(&pattern)?;
    Some(CommandError::new(
        51091,
        "Location51091",
        format!("Regular expression is invalid: {fault}"),
    ))
}

fn first_change_stream_value(doc: &Document) -> Option<Bson> {
    let pipeline = doc.get("pipeline")?.as_array()?;
    let first = pipeline.first()?.as_document()?;
    first.get("$changeStream").cloned()
}

/// What mongod refuses of a `$changeStream` as it parses one over `coll`.
pub(crate) fn stage_problem(spec: &Bson, db: &str, coll: Option<&str>) -> Result<(), CommandError> {
    let Bson::Document(spec) = spec else {
        return Ok(());
    };
    match spec_problem(spec).or_else(|| namespace_problem(spec, db, coll)) {
        Some(problem) => Err(problem),
        None => Ok(()),
    }
}

/// The databases and collections no change stream may be opened on.
fn namespace_problem(
    spec: &Document,
    db: &str,
    on_collection: Option<&str>,
) -> Option<CommandError> {
    // allChangesForCluster takes the admin database and no collection; the
    // internal databases and collections take no change stream at all.
    let all_changes = spec.get_bool("allChangesForCluster").unwrap_or(false);
    if all_changes && (db != "admin" || on_collection.is_some()) {
        return Some(CommandError::new(
            72,
            "InvalidOptions",
            format!(
                "A $changeStream with 'allChangesForCluster:true' may only be opened on the \
                 'admin' database, and with no collection name; found {}.{}",
                db,
                on_collection.unwrap_or("$cmd.aggregate")
            ),
        ));
    }
    if !all_changes && matches!(db, "admin" | "local" | "config") {
        return Some(CommandError::new(
            73,
            "InvalidNamespace",
            format!(
                "$changeStream may not be opened on the internal {} database",
                db
            ),
        ));
    }
    if let Some(coll) = on_collection.filter(|c| c.starts_with("system.")) {
        return Some(CommandError::new(
            73,
            "InvalidNamespace",
            format!(
                "$changeStream may not be opened on the internal {}.{coll} collection",
                db
            ),
        ));
    }
    None
}

/// What mongod 8.2.11 refuses in a `$changeStream` spec, in its words.
fn spec_problem(spec: &Document) -> Option<CommandError> {
    const FIELDS: &[&str] = &[
        "resumeAfter",
        "startAfter",
        "startAtOperationTime",
        "fullDocument",
        "fullDocumentBeforeChange",
        "allChangesForCluster",
        "showExpandedEvents",
        "allowToRunOnConfigDB",
        "allowToRunOnSystemNS",
        "showMigrationEvents",
        "showSystemEvents",
        "matchCollectionUUIDForUpdateLookup",
        "showRawUpdateDescription",
        "version",
    ];
    for key in spec.keys() {
        if !FIELDS.contains(&key.as_str()) {
            return Some(CommandError::new(
                40415,
                "IDLUnknownField",
                format!("BSON field '$changeStream.{key}' is an unknown field."),
            ));
        }
    }
    let wrong_type = |field: &str, v: &Bson, want: &str| {
        CommandError::new(
            14,
            "TypeMismatch",
            format!(
                "BSON field '$changeStream.{field}' is the wrong type '{}', expected type '{want}'",
                secantus_core::query::bson_type_name(v)
            ),
        )
    };
    for (field, allowed) in [
        (
            "fullDocument",
            &["default", "updateLookup", "whenAvailable", "required"][..],
        ),
        (
            "fullDocumentBeforeChange",
            &["off", "whenAvailable", "required"][..],
        ),
    ] {
        match spec.get(field) {
            None => {}
            Some(Bson::String(s)) if allowed.contains(&s.as_str()) => {}
            Some(Bson::String(s)) => {
                return Some(CommandError::new(
                    2,
                    "BadValue",
                    format!(
                        "Enumeration value '{s}' for field '$changeStream.{field}' is not a \
                         valid value."
                    ),
                ))
            }
            Some(other) => return Some(wrong_type(field, other, "string")),
        }
    }
    for field in ["showExpandedEvents", "allChangesForCluster"] {
        if let Some(v) = spec.get(field) {
            if !matches!(v, Bson::Boolean(_)) {
                return Some(CommandError::new(
                    14,
                    "TypeMismatch",
                    format!(
                        "Field '{field}' should be a boolean value, but found: {}",
                        secantus_core::query::bson_type_name(v)
                    ),
                ));
            }
        }
    }
    for field in ["resumeAfter", "startAfter"] {
        if let Some(v) = spec.get(field) {
            if !matches!(v, Bson::Document(_)) {
                return Some(wrong_type(field, v, "object"));
            }
        }
    }
    if let Some(v) = spec.get("startAtOperationTime") {
        if !matches!(v, Bson::Timestamp(_)) {
            return Some(wrong_type("startAtOperationTime", v, "timestamp"));
        }
    }
    if spec.contains_key("resumeAfter") && spec.contains_key("startAfter") {
        return Some(CommandError::new(
            50865,
            "Location50865",
            "Do not specify both 'resumeAfter' and 'startAfter' in a $changeStream stage",
        ));
    }
    for field in ["resumeAfter", "startAfter"] {
        let Some(Bson::Document(tok)) = spec.get(field) else {
            continue;
        };
        match tok.get("_data") {
            Some(Bson::String(hex)) => {
                let is_hex = hex.len() % 2 == 0 && hex.bytes().all(|b| b.is_ascii_hexdigit());
                if !is_hex {
                    return Some(CommandError::new(
                        9,
                        "FailedToParse",
                        "resume token string was not a valid hex string",
                    ));
                }
            }
            _ => {
                return Some(CommandError::new(
                    40647,
                    "Location40647",
                    format!(
                        "Bad resume token: _data of missing or of wrong type. Expected string, \
                         got {}",
                        secantus_core::aggregate::render_value_compact(&Bson::Document(
                            tok.clone()
                        ))
                    ),
                ))
            }
        }
    }
    None
}

/// A resume token as the stream it is given to can use it, or mongod's error:
/// for a token that cannot be read, or one that does not fit the stream.
fn usable_token(
    tok: &Document,
    one_collection: bool,
    resume_after: bool,
    splits: bool,
) -> Result<Token, CommandError> {
    let usable = || {
        let token = secantus_core::engine_text::read_resume_token(tok)?;
        resume_token::for_stream(&token, one_collection, resume_after, splits)?;
        Ok(token)
    };
    usable().map_err(|r: Refused| CommandError::new(r.code, r.name, r.message))
}

/// Run the user's stages over `events`. mongod allows "only transformations
/// that retain the unmodified `_id`", so an event whose resume token a stage
/// changed or dropped ends the stream (libmongoc drives both: `{$project:
/// {_id: 0}}` and `{_id: {$literal: 1}}`); one a stage filtered out is fine.
fn apply_event_pipeline(
    events: Vec<Document>,
    pipeline: &[Bson],
) -> Result<Vec<Document>, CommandError> {
    let tokens: Vec<Option<Bson>> = events.iter().map(|d| d.get("_id").cloned()).collect();
    let vars = secantus_core::vars::Vars::new();
    // The engine names a `$redact`'s failure from the documents it was given.
    let redacts = pipeline
        .iter()
        .any(|s| s.as_document().is_some_and(|s| s.contains_key("$redact")));
    let given = redacts.then(|| events.clone());
    let out = secantus_core::aggregate::with_whole_input_documents(|| {
        secantus_core::aggregate::apply_pipeline(events, pipeline, &vars, None)
    })
    .map_err(|f| {
        let redact = given.filter(|_| f.as_mongo().is_none()).and_then(|docs| {
            secantus_core::aggregate::redact_runtime_error(&docs, pipeline, &vars, None)
        });
        match redact {
            Some((code, cause)) => during_get_more(code, &cause),
            None => match f.as_mongo() {
                Some((code, message)) => during_get_more(code, message),
                None => during_get_more(2, "the pipeline failed on a change event"),
            },
        }
    })?;
    // The stages allowed keep the events in order, so each is looked for after
    // the last one found.
    let mut left = tokens.iter();
    for (at, doc) in out.iter().enumerate() {
        let found = doc.get("_id");
        if found.is_none() || !left.any(|t| t.as_ref() == found) {
            return Err(token_changed(
                tokens.get(at).cloned().flatten(),
                found.cloned(),
            ));
        }
    }
    Ok(out)
}

/// mongod's words for an event that lost its resume token (the explanation
/// libmongoc's `_test_resume_token_error` asserts on), then the token it
/// expected and what the pipeline left behind.
fn token_changed(expected: Option<Bson>, found: Option<Bson>) -> CommandError {
    let found = match found {
        None => "{}".to_string(),
        Some(tok) => render_stage_value(&Bson::Document(doc! { "_id": tok })),
    };
    // mongod prints the first 128 characters of the token.
    let expected = match expected {
        Some(Bson::Document(mut tok)) => {
            if let Ok(data) = tok.get_str("_data") {
                if data.len() > 128 {
                    let cut = format!("{}...", &data[..128]);
                    tok.insert("_data", cut);
                }
            }
            render_stage_value(&Bson::Document(doc! { "_id": tok }))
        }
        other => render_stage_value(&Bson::Document(doc! { "_id": other.unwrap_or(Bson::Null) })),
    };
    // Tagged so that drivers don't resume.
    during_get_more(
        280,
        &format!(
            "Encountered an event whose _id field, which contains the resume token, was modified \
             by the pipeline. Modifying the _id field of an event makes it impossible to resume \
             the stream from that point. Only transformations that retain the unmodified _id \
             field are allowed. Expected: {expected} but found: {found}"
        ),
    )
    .with_extra(doc! { "errorLabels": ["NonResumableChangeStreamError"] })
}

/// Extract + validate the user pipeline stages after `$changeStream`. Each must
/// be in the change-stream allow-list ([`CHANGE_STREAM_PIPELINE_STAGES`]); a
/// disallowed stage or a second `$changeStream` errors. A stage that strips the
/// event `_id` (the resume token) is NOT rejected here — mongod accepts the
/// pipeline at open and only fails (code 280) at getMore when a delivered event
/// loses its `_id`, so that's detected during projection (see
/// [`apply_event_pipeline`]). The `$changeStreamSplitLargeEvent` marker is
/// dropped (handled at projection).
fn extract_change_stream_pipeline(doc: &Document) -> Result<Vec<Bson>, CommandError> {
    let Some(Bson::Array(stages)) = doc.get("pipeline") else {
        return Ok(Vec::new());
    };
    let mut out: Vec<Bson> = Vec::new();
    for stage in stages.iter().skip(1) {
        let Some(s) = stage.as_document() else {
            // TypeMismatch (14), not BadValue: the stage is the wrong BSON
            // *type*, which is what mongod reports and what libmongoc's
            // `test_change_stream_accepts_array` asserts on.
            return Err(CommandError::new(
                14,
                "TypeMismatch",
                // mongod's exact wording, which libmongoc asserts on.
                crate::aggregate::PIPELINE_ELEMENT_MSG,
            ));
        };
        if s.len() != 1 {
            // A document of the wrong arity is Location40323, distinct from the
            // TypeMismatch above. Without this, `{}` fell through to the
            // unrecognised-stage branch below as the empty name `''`, and a
            // multi-key stage was accepted outright.
            return Err(CommandError::new(
                40323,
                "Location40323",
                crate::aggregate::STAGE_ARITY_MSG,
            ));
        }
        let name = s.keys().next().map(String::as_str).unwrap_or("");
        if name == "$changeStream" {
            return Err(CommandError::new(
                40602,
                "Location40602",
                "$changeStream is only allowed as the first stage in a pipeline",
            ));
        }
        if !CHANGE_STREAM_PIPELINE_STAGES.contains(&name) {
            // A stage mongod knows is "not permitted"; one it does not know is
            // unrecognised (the drivers' "invalid aggregation stage" test).
            if let Some(problem) = stage_not_permitted(name) {
                return Err(problem);
            }
            return Err(CommandError::new(
                40324,
                "Location40324",
                format!("Unrecognized pipeline stage name: '{name}'"),
            ));
        }
        // Validate `$match` filter syntax up-front. A change-stream pipeline
        // doesn't execute until the first getMore, so an unknown query operator
        // (e.g. `{$foo: -1}`) would otherwise only surface there — mongo-cxx-driver's
        // "invalid pipeline / Error on .begin()" requires the error at aggregate
        // (`.begin()`) time.
        if name == "$match" {
            if let Some(Bson::Document(filter)) = s.get("$match") {
                if let Some((code, why)) = secantus_core::query::parse_refusal(filter) {
                    let name = crate::util::error_code_name(code);
                    return Err(CommandError::new(code, name, why));
                }
            }
        }
        if name == "$changeStreamSplitLargeEvent" {
            continue;
        }
        out.push(stage.clone());
    }
    // A `$score`, as the stages that run it.
    if crate::hybrid::mentions_hybrid(&out) {
        return crate::hybrid::prepare(out, None, None);
    }
    Ok(out)
}

/// The refusal of a stage mongod knows and runs in no change stream.
fn stage_not_permitted(name: &str) -> Option<CommandError> {
    let known = crate::api_v1_agg_stage(name)
        || KNOWN_STAGES.contains(&name)
        || name == crate::vector_pipeline::LIST_STAGE;
    (known && !CHANGE_STREAM_PIPELINE_STAGES.contains(&name)).then(|| {
        CommandError::new(
            20,
            "IllegalOperation",
            format!(
                "{} is not permitted in a $changeStream pipeline",
                crate::stage_parse::runs_as(name)
            ),
        )
    })
}

/// The stage that splits a large event, in a pipeline of no change stream.
const SPLIT: &str = "$changeStreamSplitLargeEvent";

/// The first stage behind the `$changeStream` that `pipeline`, whose stages
/// have all parsed, begins with that may not be there; or its [`SPLIT`] if it
/// begins with none. mongod looks for one before it looks at where any stage
/// stands (measured 8.2.11, 2026-12-29 and 2027-01-02).
pub(crate) fn not_permitted(pipeline: &[Bson]) -> Option<CommandError> {
    let mut names = pipeline
        .iter()
        .filter_map(|s| s.as_document()?.keys().next());
    let first = names.next()?;
    if first != "$changeStream" {
        let split = first == SPLIT || names.any(|name| name == SPLIT);
        return split.then(|| {
            CommandError::new(
                20,
                "IllegalOperation",
                format!("{SPLIT} can only be used in a $changeStream pipeline"),
            )
        });
    }
    names
        .filter(|name| *name != "$changeStream")
        .find_map(|name| stage_not_permitted(name))
}

/// Whether the pipeline contains a `$changeStreamSplitLargeEvent` stage (opts
/// every event into a `splitEvent` envelope).
fn pipeline_has_split_stage(doc: &Document) -> bool {
    doc.get("pipeline")
        .and_then(Bson::as_array)
        .map(|stages| {
            stages.iter().any(|s| {
                s.as_document()
                    .and_then(|d| d.keys().next())
                    .map(|k| k == "$changeStreamSplitLargeEvent")
                    .unwrap_or(false)
            })
        })
        .unwrap_or(false)
}

/// `cursor.batchSize`, defaulting to the wire default. Unused by R3b-a's
/// empty-firstBatch open but parsed for symmetry with `aggregate`.
#[allow(dead_code)]
fn cursor_batch_size(doc: &Document) -> i64 {
    doc.get("cursor")
        .and_then(Bson::as_document)
        .and_then(|c| c.get("batchSize"))
        .and_then(as_i64)
        .unwrap_or(DEFAULT_BATCH_SIZE as i64)
}

#[cfg(test)]
mod namespace_regex_tests {
    /// RM-222: mongod 8.2.11 refuses a change stream on a namespace that is
    /// not UTF-8 with PCRE2's verdict on its namespace regex.
    #[test]
    fn a_namespace_that_is_not_utf8_is_refused_as_mongod_refuses_it() {
        let msg = |db: &str, coll: Option<&str>| {
            super::namespace_regex_problem(db, coll).map(|e| (e.code, e.errmsg))
        };
        let want = |fault: &str| {
            Some((
                51091,
                format!("Regular expression is invalid: UTF-8 error: {fault}"),
            ))
        };
        assert_eq!(
            msg("rm222n", Some("r\u{0}fd")),
            want("4 bytes missing at end")
        );
        assert_eq!(
            msg("rm222n", Some("q\u{0}c3")),
            want("byte 2 top bits not 0x80")
        );
        assert_eq!(msg("d\u{0}fe", None), want("illegal byte (0xfe or 0xff)"));
        assert_eq!(msg("rm222n", Some("plain")), None);
    }
}

#[cfg(test)]
mod malformed_cs_pipeline_tests {
    use super::*;
    use bson::doc;

    fn err_for(stage: Bson) -> CommandError {
        let d = doc! {"pipeline": [Bson::Document(doc! {"$changeStream": {}}), stage]};
        extract_change_stream_pipeline(&d).expect_err("malformed stage should be rejected")
    }

    #[test]
    fn non_document_stage_is_type_mismatch() {
        for bad in [
            Bson::Int32(42),
            Bson::String("stage".into()),
            Bson::Array(vec![Bson::Int32(1)]),
            Bson::Null,
        ] {
            let err = err_for(bad.clone());
            assert_eq!(err.code, 14, "{bad:?}");
            assert_eq!(
                err.errmsg,
                crate::aggregate::PIPELINE_ELEMENT_MSG,
                "{bad:?}"
            );
        }
    }

    /// `{}` previously fell through to the unrecognised-stage branch as the
    /// empty name `''` (40324); a multi-key stage was accepted outright.
    #[test]
    fn wrong_arity_stage_is_location_40323() {
        for bad in [doc! {}, doc! {"$match": {}, "$project": {"x": 1}}] {
            let err = err_for(Bson::Document(bad.clone()));
            assert_eq!(err.code, 40323, "{bad:?}");
            assert_eq!(err.errmsg, crate::aggregate::STAGE_ARITY_MSG, "{bad:?}");
        }
    }

    #[test]
    fn well_formed_stage_still_accepted() {
        let d = doc! {"pipeline": [
            Bson::Document(doc! {"$changeStream": {}}),
            Bson::Document(doc! {"$match": {"operationType": "insert"}}),
        ]};
        let out = extract_change_stream_pipeline(&d).expect("valid stage must pass");
        assert_eq!(out.len(), 1);
    }
}
